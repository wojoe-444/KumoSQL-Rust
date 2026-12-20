//! `metric_consistency`: is this column one of several definitions of the same metric, and how
//! do the other definitions differ from the suggested canonical one?
//!
//! The cluster of the column, as `kumosql metrics consistency` reports it: the members with their
//! readers, the suggested canonical member and the rule that chose it, the ranking inputs, and
//! the diff of every other member against the canonical one. Acknowledged differences (crosswalk
//! `differs` entries in the data folder) are shown with their explanation and evidence; a stale
//! acknowledgement is flagged and does not suppress. Reads the loaded project and the saved
//! crosswalk only; runs no query. The size bound is the usual `max_bytes`: lists are cut with a
//! `*_shown` count and `more` says what was left out.

use std::sync::Arc;

use kumosql_analysis::equivalences;
use kumosql_analysis::metrics::{
    metric_consistency, ConsistencyCluster, MetricCandidateOptions, MetricConsistencyOptions,
    MetricConsistencyReport, MetricId,
};
use serde_json::{json, Value};

use crate::answer::{Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{string, Args, Tool};
use crate::tools::{PAGE, TABLE_ARG};

pub fn tool() -> Tool {
    Tool {
        name: "metric_consistency",
        title: "Check a metric against its look-alikes",
        description: "Is this output column one of several definitions of the same metric? Returns its cluster: the members with their \
readers, the suggested canonical member (most read, then has assertions, then id), the ranking inputs (consumer reach, difference \
severity, candidate confidence) and, for every other member, how its definition differs from the canonical one (scale, filters, \
distinct vs rows, ...). A difference a crosswalk `differs` entry acknowledges is shown as acknowledged with its explanation; a stale \
acknowledgement is flagged and does not suppress. A cluster is a candidate group, not a claim that the values are equal. Reads the \
project and the saved crosswalk only.",
        properties: vec![
            ("table", string(TABLE_ARG)),
            (
                "column",
                string("An output column of the table, whichever of its look-alikes you are checking."),
            ),
        ],
        required: &["table", "column"],
        open_world: false,
        run,
        assets: None,
    }
}

/// The report of the whole project, computed once per loaded project.
fn report(p: &Project) -> Arc<MetricConsistencyReport> {
    p.memo("metric_consistency", || {
        let options = MetricConsistencyOptions {
            candidates: MetricCandidateOptions {
                definitions: kumosql_analysis::metrics::MetricDefinitionOptions {
                    declared_grains: p.declared_grain().clone(),
                },
                ..MetricCandidateOptions::default()
            },
            acknowledgements: if p.load_saved_profiles_and_equivalences {
                equivalences::load_all(&p.inputs.data_dir())
            } else {
                Vec::new()
            },
            ..MetricConsistencyOptions::default()
        };
        metric_consistency(&p.pipeline, &options)
    })
}

fn label(id: &MetricId) -> String {
    match id {
        MetricId::Column { model, column } => format!("{model}.{column}"),
        MetricId::External {
            asset,
            container,
            field,
        } => format!("{asset}/{container}/{field}"),
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let key = p.need_table(args.str("table").unwrap_or_default())?;
    let (column, _) = p.need_column(&key, args.str("column").unwrap_or_default())?;
    let report = report(p);
    let found: Option<&ConsistencyCluster> = report.clusters.iter().find(|c| {
        c.members.iter().any(|m| {
            matches!(&m.id, MetricId::Column { model, column: name }
                if *model == key && name.eq_ignore_ascii_case(&column))
        })
    });
    let me = format!("{key}.{column}");
    let Some(cluster) = found else {
        let mut answer = Answer::new(format!(
            "{me} is not in a cluster of look-alike metrics: no other output column has a similar name, description or definition."
        ));
        answer.field("column", me);
        answer.count("clusters_in_project", report.summary.clusters_total);
        answer.next(
            "Run metric-candidates with a lower --candidate-threshold to see weaker look-alikes.",
        );
        return Ok(answer);
    };

    let offset = args.offset();
    let mut answer = Answer::new(format!(
        "{me} is in cluster {} of {} members ({}, rank {}, score {}); the suggested canonical member is {}.",
        cluster.id,
        cluster.members.len(),
        cluster.status.name(),
        cluster.rank,
        cluster.ranking.score,
        label(&cluster.canonical.id),
    ));
    answer.field("column", me);
    answer.field("cluster", cluster.id.clone());
    answer.field("status", cluster.status.name());
    answer.field("rank", cluster.rank);
    answer.field(
        "canonical",
        json!({
            "id": label(&cluster.canonical.id),
            "rule": serde_json::to_value(cluster.canonical.rule).unwrap_or(Value::Null),
            "reason": cluster.canonical.reason,
        }),
    );
    answer.field(
        "ranking",
        serde_json::to_value(&cluster.ranking).unwrap_or(Value::Null),
    );
    answer.count("members", cluster.members.len());
    answer.count(
        "open_divergences",
        report
            .divergences
            .iter()
            .filter(|d| d.cluster == cluster.id && d.status.is_open())
            .count(),
    );
    answer.count(
        "acknowledged_divergences",
        report
            .divergences
            .iter()
            .filter(|d| d.cluster == cluster.id && d.status.name() == "acknowledged")
            .count(),
    );
    answer.count(
        "stale_acknowledgements",
        report.acknowledgements.stale.len(),
    );

    let pairs: Vec<J> = cluster
        .pairs
        .iter()
        .map(|pair| {
            let differences: Vec<Value> = pair
                .diff
                .differences
                .iter()
                .map(|d| {
                    json!({
                        "kind": serde_json::to_value(d.kind).unwrap_or(Value::Null),
                        "severity": serde_json::to_value(d.severity).unwrap_or(Value::Null),
                        "explanation": d.explanation,
                    })
                })
                .collect();
            J::from(json!({
                "member": label(&pair.member),
                "status": pair.status.name(),
                "candidate_score": pair.candidate_score,
                "differences": differences,
                "acknowledgement": serde_json::to_value(&pair.acknowledgement).unwrap_or(Value::Null),
                "proof": serde_json::to_value(&pair.proof).unwrap_or(Value::Null),
            }))
        })
        .collect();
    answer.list("pairs", Listing::page(&pairs, offset, PAGE).primary());
    let members: Vec<J> = cluster
        .members
        .iter()
        .map(|m| {
            J::from(json!({
                "id": label(&m.id),
                "canonical": m.canonical,
                "readers": m.model_readers,
                "external_consumers": m.external_consumers,
                "has_assertions": m.has_assertions,
                "file": m.location.as_ref().map(|l| l.file.clone()),
                "line": m.location.as_ref().map(|l| l.line),
            }))
        })
        .collect();
    answer.list("members", Listing::page(&members, 0, PAGE).cut_first());
    if cluster.oversized {
        answer.unknown(
            "some pairs of the cluster",
            "the cluster was too large to compare every member with the canonical one",
        );
    }
    answer.next(
        "Run kumosql metrics consistency for the ranked report of the whole project, and metric-proof for one pair; kumosql metrics acknowledge records an intended difference.",
    );
    Ok(answer)
}
