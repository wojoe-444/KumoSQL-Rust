//! What tables are and how they relate, for KumoSQL-Rust.
//!
//! A pure-Rust rebuild of KumoSQL's analysis modules on the `kumosql-sql` syntax tree, the
//! `kumosql-pipeline` lineage, the `kumosql-prover` canonicalizer and prover and the
//! `kumosql-eval` evaluator:
//!
//! * **Tables**: [`table_profile`] (grain, attribute meaning, row scope of every model or a
//!   proposed query), [`source_grain`] (grains stated by configs, assertions, Malloy, docs or the
//!   caller, each with its origin), [`table_roles`] (dimension, fact, bridge or unknown, from
//!   evidence).
//! * **Repeated logic**: [`duplicates`] (exact canonical duplicates and near-duplicate clusters
//!   with clause differences and shared-model suggestions), [`repeated_work`], [`shared_logic`]
//!   (extraction proposals, ready only when every consumer is proven unchanged),
//!   [`expression_search`] (a normalized index of every computation, CASE ladders as mappings).
//! * **Existing tables that already answer**: [`overlap`] (same meaning, contains, partial),
//!   [`rollups`] (finer-grain sources and whether the coarser result derives from them),
//!   [`model_reuse`] (a replacement query over a model, returned only when proven) and
//!   [`view_candidates`] (join shapes a workload shares).
//! * **Incremental models**: [`incremental`] (SQLX reading, an evaluator-backed simulator of
//!   Dataform's append and merge, contract-driven counterexample search and proof rules).
//! * **Join ordering**: [`joinorder`] (join graph, offline statistics, binned estimates,
//!   DPccp/greedy planning and view-cost features).
//! * **Data**: [`data_profile`] (profile SQL under the read-only and byte-cap guards, local
//!   CSV/TSV/JSON profiling, saved profiles and key observations), [`fingerprint`] (cheap
//!   before/after output comparison SQL), [`reconcile`] and [`reconcile_rules`] (one keyed
//!   `FULL OUTER JOIN` reconciliation with tolerances, nested-value comparison and named
//!   known-difference rules, including rules emitted from the prover's difference surface).
//!
//! Engineering rules, as everywhere in KumoSQL: unknown is preferred to wrong (every unknown
//! carries its reason), every generated warehouse query is one read-only SELECT checked by
//! [`kumosql_sql::validate_readonly_query`] and nothing talks to BigQuery unless the caller hands
//! in an executor with a byte cap, and outputs are deterministic.

#![allow(clippy::type_complexity)]

pub mod data_profile;
pub mod duplicates;
pub mod expression_search;
pub mod fingerprint;
pub mod incremental;
pub mod joinorder;
pub mod model_reuse;
pub mod overlap;
pub mod reconcile;
pub mod reconcile_rules;
pub mod repeated_work;
pub mod rollups;
pub mod shared_logic;
pub mod source_grain;
pub mod sqlutil;
pub mod table_profile;
pub mod table_roles;
pub mod view_candidates;

pub use duplicates::{
    duplicate_selects, find_duplicates, find_near_duplicates, near_duplicate_selects,
    DuplicateGroup, NearDuplicateCluster,
};
pub use overlap::{find_overlaps, OverlapResult};
pub use rollups::{find_rollups, RollupResult};
pub use table_profile::{
    profile_pipeline, profile_query, AttributeMeaning, DeclaredGrain, DeclaredGrains, Grain,
    GrainStatus, RowScope, TableProfile,
};
pub use table_roles::{infer_roles, TableRole};
