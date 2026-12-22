//! Costs, change reports, scopes and catalogs, and verified refactors for KumoSQL-Rust.
//!
//! A pure-Rust rebuild of KumoSQL's cost, change-report, scope and refactor modules on the
//! `kumosql-pipeline` graph, the `kumosql-prover` prover, the `kumosql-rewrite` simplifier and the
//! `kumosql-analysis` duplicate finder:
//!
//! * **Scopes, tags, catalogs, data sources, repositories** ([`scopes`], [`scope_queries`],
//!   [`tags`], [`catalogs`], [`data_sources`], [`repositories`]): one rule engine (nested
//!   AND/OR/NOT, references to other saved scopes with cycles refused, read-only `in_query`
//!   conditions under a byte cap and the query cache lifetime, `applies_to` domains, unknown
//!   fields refused with the closest field suggested), persisted in `state.json` through a
//!   [`Workspace`].
//! * **Costs and the advisor** ([`costs`], [`cost_model`], [`savings`], [`observed_usage`],
//!   [`workload`], [`backtest`], [`materialization`], [`advisor`], [`recommendations`],
//!   [`opportunities`], [`proposal_readiness`], [`live_insights`]): measured cost attributed to graph
//!   nodes (measured and estimated figures never mixed, a missing measurement never read as zero),
//!   a calibrated cost model, view selection over proven candidates only, and a savings ledger.
//!   [`incremental_fit`] advises which full-refresh tables could become incremental (a pattern per
//!   parent, or named blockers), with cost figures in the savings ledger's terms.
//! * **Change reports** ([`change_report`], [`ci_check`], [`query_sources`]): two snapshots compared
//!   model by model with the rewrite verifier's evidence label, and a conservative CI conclusion.
//! * **Verified refactors** ([`pipeline_equivalence`], [`refactor`], [`consolidate`],
//!   [`shared_models`], [`table_minimizer`], [`minimizer_identity`], [`project_reduction`],
//!   [`reduction_app`]): every move is kept only when each observable output is *proved* equal;
//!   results are patches and previews. Nothing here edits project files unless a caller explicitly
//!   applies a patch ([`project_reduction::ProjectReduction::apply`]).
//! * **Which checks to run** ([`test_advice`]): the read-only warehouse checks that would make the
//!   most conditional refactors proved, ranked by what they unlock; never run, never admitted.
//!
//! Engineering rules, as everywhere in KumoSQL: unknown over wrong (`safe_to_delete` is never
//! claimed, an unproven step is never kept), no silent network or warehouse calls (every query goes
//! through a caller-supplied [`scope_queries::QueryExecutor`] under an explicit byte cap), and
//! deterministic output.

#![allow(clippy::type_complexity, clippy::too_many_arguments)]

pub mod util;
pub mod workspace;

pub(crate) mod store;

pub mod sqltools;

pub mod catalogs;
pub mod column_origins;
pub mod data_sources;
pub mod repositories;
pub mod scope_queries;
pub mod scopes;
pub mod tags;

pub mod assumed_facts;
pub mod consolidate;
pub mod cube_sqlx;
pub mod duplicate_drift;
pub mod metric_proof;
pub mod minimizer_identity;
pub mod pipeline_equivalence;
pub mod project_reduction;
pub mod proof_tiers;
pub mod reduction_app;
pub mod refactor;
pub mod report_mapping;
pub mod shared_core_advice;
pub mod shared_model_advice;
pub mod shared_models;
pub mod sqlx_project;
pub mod table_minimizer;
pub mod test_advice;

pub mod advisor;
mod advisor_inputs;
pub mod backtest;
pub mod change_report;
pub mod ci_check;
pub mod consumer_usage;
pub mod cost_model;
pub mod costs;
pub mod incremental_fit;
pub mod live_insights;
pub mod materialization;
pub mod observed_usage;
pub mod opportunities;
pub mod proposal_readiness;
pub mod query_sources;
pub mod recommendations;
pub mod savings;
pub mod static_advice;
pub mod workload;

pub use scopes::{
    parse_rule, parse_scope, Rule, Scope, ScopeError, ScopeLookup, ScopePlan, ValueSource,
};
pub use workspace::Workspace;
