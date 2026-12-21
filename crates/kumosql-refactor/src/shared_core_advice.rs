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
    find_shared_cores, PassThroughCte, SharedCoreCluster, SharedCoreOptions,
};
use kumosql_analysis::stand_in_discovery::{discover_stand_ins, DiscoveryOptions};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::{Pipeline, SchemaFile};
use serde::Serialize;

use crate::test_advice::Budget;

/// The confidence a discovered stand-in needs before two tables are read as one.
const STAND_IN_HINT_CONFIDENCE: f64 = 0.8;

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
    /// A limit for each proof.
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
    /// Most logic removed first.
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
