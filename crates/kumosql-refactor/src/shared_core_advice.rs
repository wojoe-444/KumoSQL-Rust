//! `shared-core`: models that repeat one core of joins and derived columns, the base they could
//! share, and what each keeps.
//!
//! [`suggest_shared_cores`] runs [`kumosql_analysis::shared_core`] with the project's supplied and
//! discovered stand-ins as hints and ranks the clusters by the logic they would remove. Nothing
//! runs against a warehouse and nothing is written. A consumer is `proven` only when the prover
//! shows its own old query and its rewrite equal under the default admission; everything else
//! stays a hypothesis with its own check.

use std::collections::BTreeMap;
use std::time::Duration;

use kumosql_analysis::shared_core::{
    find_shared_cores, CoreConsumer, PassThroughCte, SharedCoreCluster, SharedCoreOptions,
};
use kumosql_analysis::stand_in_discovery::{discover_stand_ins, DiscoveryOptions};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_core::parallel::par_map_balanced;
use kumosql_pipeline::{Pipeline, SchemaFile};
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_prover::{prove_equivalent, ProveOptions};
use serde::Serialize;

use crate::pipeline_equivalence::{prover_schema, Authority};
use crate::shared_models::{check, inline, DIFFERS, PROVEN, PROVEN_WITH_ASSUMPTIONS};
use crate::test_advice::Budget;

/// The confidence a discovered stand-in needs before two tables are read as one.
const STAND_IN_HINT_CONFIDENCE: f64 = 0.8;
/// The limit of one proof, unless the caller sets one.
const PROOF_SECONDS: u64 = 2;
/// Rewrites tried with the prover, best cluster first.
const MAX_PROOFS: usize = 60;

/// Options of [`suggest_shared_cores`].
#[derive(Debug, Clone)]
pub struct SharedCoresOptions<'a> {
    /// How many clusters to keep (default 20).
    pub top: usize,
    /// The fewest models that make a cluster (default 2).
    pub min_models: usize,
    /// Supplied stand-in contracts: each pair is read as one table.
    pub stand_ins: &'a [StandInContract],
    /// Also use confident discovered stand-ins as hints (default true).
    pub discover_stand_ins: bool,
    /// A limit for each proof (default 2 seconds).
    pub timeout: Option<Duration>,
    pub budget: Budget,
    pub schema: Option<&'a SchemaFile>,
}

impl Default for SharedCoresOptions<'_> {
    fn default() -> Self {
        SharedCoresOptions {
            top: 20,
            min_models: 2,
            stand_ins: &[],
            discover_stand_ins: true,
            timeout: None,
            budget: Budget::unlimited(),
            schema: None,
        }
    }
}

/// The result of [`suggest_shared_cores`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedCores {
    /// Actionable clusters first, then most logic removed.
    pub clusters: Vec<SharedCoreCluster>,
    /// How many clusters are shown, and how many there were before `top`.
    pub shown: usize,
    pub total: usize,
    pub pass_through_ctes: Vec<PassThroughCte>,
    pub models_analyzed: usize,
    pub skipped: BTreeMap<String, usize>,
    /// The time budget ran out.
    pub partial: bool,
    pub notes: Vec<String>,
}

/// Rank the shared cores of a project. See the module documentation.
pub fn suggest_shared_cores(pipeline: &Pipeline, options: &SharedCoresOptions<'_>) -> SharedCores {
    let mut notes = Vec::new();
    let mut partial = false;
    let mut equivalences: Vec<(String, String)> = options
        .stand_ins
        .iter()
        .map(|c| (c.stand_in.clone(), c.canonical.clone()))
        .collect();
    if options.discover_stand_ins {
        let found = discover_stand_ins(
            pipeline,
            &DiscoveryOptions {
                min_confidence: STAND_IN_HINT_CONFIDENCE,
                deadline: options.budget.deadline(),
                schema: options.schema,
                ..DiscoveryOptions::default()
            },
        );
        partial |= found.timed_out;
        let hints = found
            .candidates
            .iter()
            .filter(|c| c.evidence.type_conflicts.is_empty())
            .map(|c| (c.stand_in.clone(), c.canonical.clone()));
        let before = equivalences.len();
        equivalences.extend(hints);
        if equivalences.len() > before {
            notes.push(format!(
                "{} discovered stand-in pair(s) were read as one table: unverified hints, see suggest-tests",
                equivalences.len() - before
            ));
        }
    }
    let report = find_shared_cores(
        pipeline,
        &SharedCoreOptions {
            min_models: options.min_models,
            deadline: options.budget.deadline(),
            schema: options.schema,
            stand_in_equivalences: &equivalences,
        },
    );
    partial |= report.timed_out;
    let total = report.clusters.len();
    let mut clusters = report.clusters;
    clusters.truncate(options.top);
    // proofs only change labels and notes, so the ranking still holds
    partial |= prove_rewrites(pipeline, &mut clusters, options);
    if partial {
        notes.push("the time budget ran out: the result is partial".into());
    }
    SharedCores {
        shown: clusters.len(),
        clusters,
        total,
        pass_through_ctes: report.pass_through_ctes,
        models_analyzed: report.models_analyzed,
        skipped: report.skipped,
        partial,
        notes,
    }
}

/// Whether a rewrite's notes state facts about the data it depends on.
fn takes_for_granted(consumer: &CoreConsumer) -> bool {
    consumer.notes.iter().any(|n| {
        n.starts_with("takes ")
            || n.starts_with("the base lacks rows")
            || n.contains("limits its rows")
    })
}

/// Say that the prover found data on which a rewrite differs from the old query. The rewrite and
/// its check stay for the owner to repair, never as more than a hypothesis.
fn note_difference(consumer: &mut CoreConsumer) {
    let note = if takes_for_granted(consumer) {
        "the prover found data on which the rewrite differs: it holds only if these notes do, so \
         run the check first"
    } else {
        "do not use this rewrite as it is: the prover found data on which it differs from the old \
         query, with nothing taken for granted"
    };
    consumer.notes.push(note.into());
}

/// Mark the consumers whose rewrite the prover shows equal to their own old query, with the
/// base's query read in place of the base. Returns whether time ran out first.
fn prove_rewrites(
    pipeline: &Pipeline,
    clusters: &mut [SharedCoreCluster],
    options: &SharedCoresOptions<'_>,
) -> bool {
    let mut jobs: Vec<(usize, usize, String)> = Vec::new();
    for (c, cluster) in clusters.iter().enumerate() {
        let Some(core) = &cluster.base.sql else {
            continue;
        };
        for (n, consumer) in cluster.consumers.iter().enumerate() {
            // parts of the old query or the base could not be read
            let unresolved = |key: &str| {
                let model = pipeline.models.get(key);
                model.is_some_and(|m| !m.masked_expressions.is_empty())
            };
            if unresolved(&consumer.model) || unresolved(&cluster.base.table) {
                continue;
            }
            if let (Some(sql), Some(_)) = (&consumer.rewrite_sql, &consumer.check_sql) {
                if let Ok(after) = inline(sql, &cluster.base.table, core) {
                    jobs.push((c, n, after));
                }
            }
        }
    }
    for (c, n, _) in jobs.iter().skip(MAX_PROOFS) {
        clusters[*c].consumers[*n].notes.push(format!(
            "not tried with the prover: a run tries {MAX_PROOFS} rewrites, best cluster first"
        ));
    }
    jobs.truncate(MAX_PROOFS);
    if jobs.is_empty() {
        return false;
    }
    let per_call = options
        .timeout
        .unwrap_or(Duration::from_secs(PROOF_SECONDS));
    let schema = prover_schema(pipeline);
    let proven = par_map_balanced(&jobs, 1, |(c, n, after)| {
        if options.budget.expired() {
            return None;
        }
        let _scope = options.budget.scope();
        let model = &clusters[*c].consumers[*n].model;
        let mut prove = ProveOptions::default().with_schema(schema.clone());
        prove.timeout = options.budget.prover_timeout(Some(per_call));
        let result = check(
            &|a, b| prove_equivalent(a, b, &prove),
            model,
            &pipeline.models[model].sql,
            after,
            Some(&prove),
            Authority::from(AdmissionPolicy::default()),
        );
        Some(result)
    });
    for ((c, n, _), ok) in jobs.iter().zip(&proven) {
        let (consumer, Some(result)) = (&mut clusters[*c].consumers[*n], ok) else {
            continue;
        };
        match result.label.as_str() {
            PROVEN => consumer.status = PROVEN,
            PROVEN_WITH_ASSUMPTIONS => {
                consumer.notes.push(format!(
                    "the prover shows the rewrite equal, but only assuming: {}",
                    result.assumptions.join("; ")
                ));
            }
            DIFFERS => note_difference(consumer),
            _ => {}
        }
    }
    proven.iter().any(Option::is_none)
}

#[cfg(test)]
mod tests {
    use kumosql_analysis::shared_core::ConsumerResidual;

    use super::*;

    #[test]
    fn a_refuted_rewrite_stays_a_hypothesis_with_a_warning() {
        for (told, warning) in [
            (None, "do not use this rewrite as it is"),
            (
                Some("takes orders to be unique on order_id"),
                "run the check first",
            ),
        ] {
            let mut consumer = CoreConsumer {
                model: "p.rpt.a".into(),
                status: "hypothesis",
                residual: ConsumerResidual::default(),
                rewrite_sql: Some("SELECT 1 AS x".into()),
                notes: told.into_iter().map(String::from).collect(),
                check_sql: Some("SELECT 0 AS violations".into()),
                expect: "violations = 0",
            };
            note_difference(&mut consumer);
            assert!(consumer.rewrite_sql.is_some() && consumer.check_sql.is_some());
            assert_eq!(consumer.status, "hypothesis");
            let last = consumer.notes.last().expect("a note");
            assert!(last.contains(warning), "{last}");
        }
    }
}
