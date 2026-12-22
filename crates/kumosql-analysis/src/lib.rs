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
//! * **Assertions as facts**: [`assertion_facts`] (Dataform inline claims and standalone assertion
//!   SQL as `kumosql-facts` facts with exact scope, `NULL` semantics, disabled status and place;
//!   what cannot be stated exactly is returned as unmined, with a reason), and [`assertion_audit`]
//!   (every declared assertion mined or given a reason code, documented table keys against the
//!   assertions that cover them, expected checks against declared ones).
//! * **Repeated logic**: [`duplicates`] (exact canonical duplicates and near-duplicate clusters
//!   with clause differences and shared-model suggestions), [`repeated_work`], [`shared_logic`]
//!   (extraction proposals, ready only when every consumer is proven unchanged),
//!   [`expression_search`] (a normalized index of every computation, CASE ladders as mappings).
//! * **Existing tables that already answer**: [`overlap`] (same meaning, contains, partial),
//!   [`rollups`] (finer-grain sources and whether the coarser result derives from them),
//!   [`cube_plan`] (shared intermediate cubes for a set of aggregate outputs, with roll-up proofs),
//!   [`model_reuse`] (a replacement query over a model, returned only when proven) and
//!   [`view_candidates`] (join shapes a workload shares).
//! * **Incremental models**: [`incremental`] (SQLX reading, an evaluator-backed simulator of
//!   Dataform's append and merge, contract-driven counterexample search and proof rules).
//! * **Join ordering**: [`joinorder`] (join graph, offline statistics with stored frequent-key
//!   rows and a validated gzip-JSON file shared with the Python implementation, binned
//!   estimates with lookup folding, DPccp/greedy planning and view-cost features).
//! * **Data**: [`data_profile`] (profile SQL under the read-only and byte-cap guards, local
//!   CSV/TSV/JSON profiling, saved profiles and key observations), [`fingerprint`] (cheap
//!   before/after output comparison SQL), [`reconcile`] and [`reconcile_rules`] (one keyed
//!   `FULL OUTER JOIN` reconciliation with tolerances, nested-value comparison and named
//!   known-difference rules, including rules emitted from the prover's difference surface),
//!   [`join_sql`] and [`key_check`] (is this a key, and how far does a proposed join fan out, in
//!   one grouped query), and [`audit_columns`] (load timestamps proposed from snapshots,
//!   fingerprint comparisons and reconcile counts; never applied).
//! * **Report mapping**: [`report_map`] (a SQL report's columns onto an existing Malloy model:
//!   ranked fields with evidence, proven only when the definitions are equal, and a draft
//!   `.malloy` file).
//! * **The crosswalk**: [`equivalences`] (saved `equal` declarations in `equivalences.json`,
//!   `differs` and `missing` records apart in `crosswalk.json`, and lookups) and [`crosswalk`]
//!   (pairs suggested from column meanings, never saved), read by reconcile as `--map saved`.
//! * **Stand-in hypotheses**: [`stand_in_discovery`] (root tables and verified thin wrappers that
//!   look like copies of each other: names, rare shared columns and readers that become twins once
//!   one table is swapped for the other; always unverified, never admitted into a proof) and
//!   [`model_overlap`] (in-repo models that may compute overlapping base tables across divergent
//!   wrappers or lookup joins; always unverified hypotheses).
//! * **Serving and conformance**: [`malloy_serving`] (an offline compiler for common Malloy
//!   `run:` statements, stacked and compared with a target table: columns, types, grain,
//!   additivity, layout and optional proof or synthetic comparison) and [`value_containment`]
//!   (whether every value of one profiled column appears in another, from saved profiles).
//!
//! Engineering rules, as everywhere in KumoSQL: unknown is preferred to wrong (every unknown
//! carries its reason), every generated warehouse query is one read-only SELECT checked by
//! [`kumosql_sql::validate_readonly_query`] and nothing talks to BigQuery unless the caller hands
//! in an executor with a byte cap, and outputs are deterministic.

#![allow(clippy::type_complexity)]

pub mod assertion_audit;
pub mod assertion_facts;
pub mod audit_columns;
pub mod baseline;
pub mod contract_tables;
pub mod cost;
pub mod crosswalk;
pub mod cube_existing;
pub mod cube_plan;
pub mod cube_semantic;
pub mod data_profile;
pub mod duckdb_executor;
pub mod duplicates;
pub mod equivalences;
pub mod expression_search;
pub mod fingerprint;
pub mod incremental;
pub mod join_sql;
pub mod joinorder;
pub mod key_check;
pub mod known_differences;
pub mod malloy_serving;
mod malloy_time_filter;
mod malloy_timeframe;
pub mod metrics;
pub mod model_overlap;
pub mod model_reuse;
pub mod overlap;
pub mod reconcile;
pub mod reconcile_rules;
pub mod repeated_work;
pub mod report_map;
pub mod rollups;
pub mod saved_results;
pub mod semantic_contracts;
pub mod semantic_coverage;
pub mod semantic_parity;
pub mod shared_core;
pub mod shared_logic;
pub mod source_grain;
pub mod stand_in_discovery;
pub mod table_roles;
pub mod untangle;
mod untangle_columns;
pub mod untangle_drift;
pub mod untangle_groups;
pub mod untangle_noise;
pub mod value_containment;
pub mod view_candidates;

// Keep the original module paths for callers of the shared table profiler.
pub use kumosql_pipeline::{sqlutil, table_profile};

pub use duplicates::{
    duplicate_selects, duplicate_selects_sql, find_duplicates, find_near_duplicates,
    near_duplicate_selects, near_duplicate_selects_sql, DuplicateGroup, NearDuplicateCluster,
};
pub use overlap::{find_overlaps, find_overlaps_sql, OverlapResult};
pub use rollups::{find_rollups, find_rollups_sql, RollupResult};
pub use table_profile::{
    profile_model, profile_pipeline, profile_query, profile_sql, AttributeMeaning, DeclaredGrain,
    DeclaredGrains, Grain, GrainStatus, RowScope, TableProfile,
};
pub use table_roles::{infer_role_of, infer_roles, infer_roles_sql, TableRole};
