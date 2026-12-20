//! Markdown for a pull request comment, and SARIF.

use kumosql_core::ci_output::{
    self, cell as code, json_link_sentence, SarifLocation, SarifResult, SarifRule,
};
use serde_json::{json, Value};

use super::{
    AckState, ClusterStatus, ConsistencyCluster, Divergence, GateReport, MetricConsistencyReport,
    MetricId, PairStatus, Severity, SourceLocation, METRIC_CONSISTENCY_SCHEMA,
};

/// The most characters of a Markdown report. GitHub rejects a comment above 65,536 characters;
/// this leaves room for text a workflow adds around it.
pub const MARKDOWN_LIMIT: usize = ci_output::DEFAULT_MAX_CHARS;

/// The most differences listed per cluster, and gate entries listed in the header.
const MAX_DIFFERENCES: usize = 8;
const MAX_GATE_ENTRIES: usize = 20;
const MAX_MEMBER_ROWS: usize = 30;

/// How the Markdown is written.
#[derive(Debug, Clone)]
pub struct MarkdownOptions {
    /// A link to the full JSON report. Without one, the text names the JSON document.
    pub json_link: Option<String>,
    /// The most characters written (a smaller limit than [`MARKDOWN_LIMIT`] for a test or a
    /// tighter target).
    pub limit: usize,
}

impl Default for MarkdownOptions {
    fn default() -> Self {
        MarkdownOptions {
            json_link: None,
            limit: MARKDOWN_LIMIT,
        }
    }
}

/// A short, readable name for a metric: the model's name and the column, or the BI field.
fn short(id: &MetricId) -> String {
    match id {
        MetricId::Column { model, column } => {
            format!("{}.{column}", model.rsplit('.').next().unwrap_or(model))
        }
        MetricId::External {
            asset,
            container,
            field,
        } => format!("{asset} / {container} / {field}"),
    }
}

fn tick(id: &MetricId) -> String {
    format!("`{}`", code(&short(id), 90))
}

fn status_label(status: PairStatus) -> &'static str {
    match status {
        PairStatus::Identical => "identical",
        PairStatus::Divergent => "divergent",
        PairStatus::Unresolved => "unresolved",
        PairStatus::Acknowledged => "acknowledged",
        PairStatus::StaleAcknowledgement => "stale acknowledgement",
        PairStatus::ProvenEquivalent => "proven equivalent",
    }
}

fn cluster_status(status: ClusterStatus) -> &'static str {
    match status {
        ClusterStatus::Divergent => "divergent",
        ClusterStatus::Acknowledged => "acknowledged",
        ClusterStatus::Unresolved => "unresolved",
        ClusterStatus::Consistent => "consistent",
    }
}

fn divergence_line(d: &Divergence) -> String {
    format!(
        "- {} vs {}: **{}** ({}) - {}",
        tick(&d.a),
        tick(&d.b),
        d.difference.name(),
        d.severity.name(),
        code(&d.explanation, 200)
    )
}

fn cluster_section(c: &ConsistencyCluster) -> String {
    let r = &c.ranking;
    let mut out = format!(
        "### {}. {} (`{}`, {})\n\n",
        c.rank,
        tick(&c.canonical.id),
        c.id,
        cluster_status(c.status)
    );
    out.push_str(&format!(
        "Rank score **{}** = reach {} ({} model reader(s) + {} external consumer(s) + 1) x severity {} (weight {}; {} high, {} medium, {} low open) x confidence {} ({}).\n\n",
        r.score,
        r.reach.value,
        r.reach.model_readers,
        r.reach.external_consumers,
        r.severity.level.map_or("none", Severity::name),
        r.severity.weight,
        r.severity.high,
        r.severity.medium,
        r.severity.low,
        r.confidence.score,
        match r.confidence.label {
            super::CandidateLabel::MeaningBacked => "meaning-backed",
            super::CandidateLabel::NameOnly => "name only",
        },
    ));
    out.push_str(&format!(
        "Suggested canonical: {} - {}.\n\n",
        tick(&c.canonical.id),
        code(&c.canonical.reason, 200)
    ));
    out.push_str("| Member | Readers | Assertions | Against canonical |\n|---|---|---|---|\n");
    for m in c.members.iter().take(MAX_MEMBER_ROWS) {
        let status = if m.canonical {
            "canonical".to_string()
        } else {
            c.pairs
                .iter()
                .find(|p| p.member == m.id)
                .map_or("-".to_string(), |p| status_label(p.status).to_string())
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            tick(&m.id),
            m.model_readers.len() + m.external_consumers.len(),
            if m.has_assertions { "yes" } else { "no" },
            status
        ));
    }
    if c.members.len() > MAX_MEMBER_ROWS {
        out.push_str(&format!(
            "\n{} more member(s) are in the JSON report.\n",
            c.members.len() - MAX_MEMBER_ROWS
        ));
    }
    out.push('\n');
    let mut lines = Vec::new();
    for p in &c.pairs {
        for d in &p.divergences {
            let mut line = format!(
                "- {} ({}): **{}** ({})",
                tick(&p.member),
                status_label(p.status),
                d.difference.name(),
                d.severity.name()
            );
            if let Some(first) = p.diff.differences.iter().find(|x| x.kind == d.difference) {
                line.push_str(&format!(" - {}", code(&first.explanation, 200)));
            }
            if let Some(a) = &p.acknowledgement {
                let rule = a.explanation.as_deref().unwrap_or("no rule named");
                match a.state {
                    AckState::Fresh => {
                        line.push_str(&format!(" Acknowledged: {}.", code(rule, 80)));
                    }
                    AckState::Stale => line.push_str(&format!(
                        " Stale acknowledgement ({}; verified {}).",
                        a.stale_reason.unwrap_or("older_than_max_age"),
                        a.verified_at.as_deref().unwrap_or("never")
                    )),
                }
            }
            lines.push(line);
        }
    }
    if lines.is_empty() {
        out.push_str("No difference between the members' definitions.\n");
    } else {
        for line in lines.iter().take(MAX_DIFFERENCES) {
            out.push_str(line);
            out.push('\n');
        }
        if lines.len() > MAX_DIFFERENCES {
            out.push_str(&format!(
                "- ... and {} more difference(s) in the JSON report.\n",
                lines.len() - MAX_DIFFERENCES
            ));
        }
    }
    out.push('\n');
    out
}

fn header(report: &MetricConsistencyReport, gate: Option<&GateReport>) -> String {
    let s = &report.summary;
    let mut out = String::from("## Metric consistency\n\n");
    out.push_str(&format!(
        "{} cluster(s) of probably-equal metrics; {} divergent, {} open difference(s), {} acknowledged, {} stale acknowledgement(s).\n\n",
        s.clusters_total,
        s.divergent_clusters,
        s.open_divergences,
        s.acknowledged_divergences,
        s.stale_acknowledgements
    ));
    if let Some(g) = gate {
        if g.tripped {
            let verdict = if g.enforced {
                format!("**Gate `{}` failed**", g.fail_on.join(", "))
            } else {
                "**New divergences**".to_string()
            };
            out.push_str(&format!(
                "{verdict}: {} new divergence(s) against the baseline.\n\n",
                g.new_divergences.len()
            ));
            for d in g.new_divergences.iter().take(MAX_GATE_ENTRIES) {
                out.push_str(&divergence_line(d));
                out.push('\n');
            }
            if g.new_divergences.len() > MAX_GATE_ENTRIES {
                out.push_str(&format!(
                    "- ... and {} more in the JSON report.\n",
                    g.new_divergences.len() - MAX_GATE_ENTRIES
                ));
            }
            out.push('\n');
        } else {
            out.push_str(&format!(
                "Gate `{}` passed: no new divergence against the baseline.\n\n",
                g.fail_on.join(", ")
            ));
        }
    }
    if !report.acknowledgements.orphaned.is_empty() {
        out.push_str(&format!(
            "{} acknowledgement(s) name a column that no longer exists.\n\n",
            report.acknowledgements.orphaned.len()
        ));
    }
    if let Some(skipped) = s.proofs_skipped.filter(|&n| n > 0) {
        let attempted = s.proofs_attempted.unwrap_or(0);
        out.push_str(&format!(
            "Proof budget reached: {attempted} pair(s) attempted ({} proven equivalent), {skipped} pair(s) skipped (raise `--max-proofs` or pass `0` for unlimited).\n\n",
            s.proven_equivalent_pairs
        ));
    }
    out
}

/// The report as Markdown for a pull request comment, never longer than `options.limit`
/// characters. Clusters come best first; a cluster that does not fit is left out whole and the
/// closing lines say how many. Each cluster lists its ranking inputs, its canonical member, its
/// members and the top differences; the full report is the JSON document (linked when
/// `json_link` is given).
pub fn render_consistency_markdown(
    report: &MetricConsistencyReport,
    gate: Option<&GateReport>,
    options: &MarkdownOptions,
) -> String {
    let limit = options.limit.max(ci_output::MIN_MAX_CHARS);
    let sections: Vec<String> = report.clusters.iter().map(cluster_section).collect();
    let fitted = ci_output::fit_sections(
        header(report, gate),
        &sections,
        limit,
        ci_output::reserve_for(limit),
    );
    let mut out = fitted.text;
    let left_out = report.clusters.len() - fitted.shown;
    let hidden = report.summary.omitted_by_top + report.summary.omitted_by_min_score;
    if left_out > 0 {
        out.push_str(&ci_output::truncation_note(left_out, "cluster"));
    }
    if hidden > 0 {
        out.push_str(&format!(
            "_{hidden} further cluster(s) are below the --top or --min-score cut._\n\n"
        ));
    }
    out.push_str(&json_link_sentence(
        METRIC_CONSISTENCY_SCHEMA,
        "kumosql metrics consistency",
        options.json_link.as_deref(),
    ));
    ci_output::hard_limit(out, limit)
}

fn sarif_level(severity: Severity) -> &'static str {
    match severity {
        Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "note",
    }
}

fn sarif_location(location: &SourceLocation) -> SarifLocation {
    SarifLocation::new(&location.file, Some(location.line.max(1)))
}

/// The unacknowledged divergences as SARIF 2.1.0: one result per (pair, kind of difference),
/// located at the member that is not the canonical one (its `SELECT` item, or the BI field's
/// line), with the canonical member as a related location. A divergence with no known location
/// is still a result, without `locations`. `tool_version` is the KumoSQL version.
pub fn render_consistency_sarif(report: &MetricConsistencyReport, tool_version: &str) -> Value {
    let results: Vec<SarifResult> = report
        .divergences
        .iter()
        .filter(|d| d.status.is_open())
        .map(|d| {
            let (member_location, canonical_location, canonical) = if d.member == d.a {
                (&d.a_location, &d.b_location, &d.b)
            } else {
                (&d.b_location, &d.a_location, &d.a)
            };
            SarifResult {
                rule_id: "metric-divergence".into(),
                level: sarif_level(d.severity).into(),
                message: format!(
                    "{} differs from {} ({}): {}",
                    short(&d.member),
                    short(canonical),
                    d.difference.name(),
                    d.explanation
                ),
                fingerprint: Some((
                    "kumosqlDivergence/v1".into(),
                    format!("{}|{}|{}", d.a.key(), d.b.key(), d.difference.name()),
                )),
                properties: Some(json!({
                    "cluster": d.cluster,
                    "difference": d.difference.name(),
                    "severity": d.severity.name(),
                    "status": d.status.name(),
                })),
                locations: member_location.iter().map(sarif_location).collect(),
                related: canonical_location
                    .iter()
                    .map(|l| {
                        (
                            sarif_location(l),
                            format!("canonical: {}", short(canonical)),
                        )
                    })
                    .collect(),
            }
        })
        .collect();
    let rule = SarifRule {
        id: "metric-divergence".into(),
        name: "MetricDivergence".into(),
        short: "Two metrics that are probably the same metric are defined differently".into(),
        full: Some("A member of a metric cluster differs from the cluster's suggested canonical member in a part of its definition. Record an intended difference as a crosswalk `differs` entry.".into()),
        level: "warning".into(),
    };
    ci_output::sarif_document(tool_version, &[rule], &results)
}
