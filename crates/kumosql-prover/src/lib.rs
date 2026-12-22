//! Sound equivalence proving for BigQuery SQL.
//!
//! Unknown is always preferred to wrong: [`EquivalenceStatus::Proven`] is returned only when
//! every step is sound under BigQuery's bag semantics and three-valued logic, and every fact or
//! modeling assumption a proof rests on is listed with it. A
//! [`EquivalenceStatus::NotEquivalent`] answer comes with a counterexample database checked by
//! evaluation (or a difference in the output columns).
//!
//! * [`canonical`]: the canonicalizer (CTE inlining, alpha-renaming, predicate and join
//!   normalization, derived-table merging, `DISTINCT`/`GROUP BY`/set-operation algebra);
//! * [`equivalence`]: [`prove_equivalent`], [`prove_statements`] (scripts, SQLX) and
//!   [`build_bag_verifier_sql`];
//! * [`reconcile`]: read-only reconciliation SQL ([`build_reconcile_sql`]): a shared snapshot pin, a
//!   keyed per-column comparison and a numeric tolerance, on top of [`build_bag_verifier_sql`];
//! * [`logic`]: a three-valued predicate decision procedure (difference constraints, NULLs,
//!   `IN` lists, opaque atoms) for equivalence, implication and unsatisfiability;
//! * [`row_conditions`]: scoped row conditions (ranges, enums, guarded nullability) read by
//!   predicate and expression proofs, with exact premises and `SAFE_DIVIDE` only when exact;
//! * [`smt`]: the query-level prover with conditional proofs (NOT NULL, unique and foreign-key
//!   conditions with `check_sql`) and checked counterexamples;
//! * [`admission`]: what a proof establishes ([`ProofAssessment`], [`ProofOutcome`]) kept apart from
//!   the one decision whether a change may be applied automatically ([`decide`], [`Admission`]);
//! * [`difference_surface`]: verified "equivalent except when P" predicates;
//! * [`tie_determinism`]: results that depend on how ties are broken (closing dependencies over
//!   partition and order keys so ROW_NUMBER and ANY_VALUE over determined columns are judged);
//! * [`fd`], [`fd_rewrite`]: functional dependencies (Armstrong closure, SQL-derived rules, scoped
//!   and `NULL`-aware premises) and the `GROUP BY` / `PARTITION BY` / `DISTINCT` simplification
//!   they license;
//! * [`lift_subqueries`]: inline `FROM` subqueries lifted into CTEs;
//! * closed queries (no tables, parameters or functions) are compared by evaluating both, and
//!   [`ProveOptions::extended_syntax`] reads Spark/Calcite constructs (`LEFT SEMI/ANTI JOIN`,
//!   `VALUES` tables) as the BigQuery SQL they desugar to;
//! * [`congruence`]: prove an edit by its changed subtrees plus an identical context, with the
//!   shared-choice assumption and data-quality findings for unchanged unstable clauses;
//! * [`containment`]: query containment (bags and sets);
//! * [`sqlsolver`]: the optional external SQLSolver stage (standalone Java/JAR, bounded timeout, safe
//!   refusal of what it cannot translate), run only by `kumosql prove-backend --backend sqlsolver` or `auto`;
//! * [`z3`]: the optional external `z3` executable (SMT-LIB, bounded timeout, narrow single-`SELECT`
//!   fragment, never required), run only by `kumosql prove-backend --backend z3`;
//! * [`synthetic`]: seeded synthetic datasets and a pluggable [`QueryRunner`] so an executing
//!   evaluator (`kumosql-eval`) can confirm or refute results;
//! * [`eval`], [`search`]: the bounded evaluator and the counterexample search they rest on.
//!
//! ## Cargo features
//!
//! * `types` (off by default): [`prove_statements`] infers the output column types of
//!   `CREATE TABLE ... AS`, `CREATE VIEW ... AS` and `INSERT ... SELECT` queries with
//!   `kumosql-types` over the declared column types, to show that the written columns agree when
//!   the queries differ. Without it, only the structural rules apply (identical queries, the same
//!   item over the same sources, the same base column), and a pair whose written column types they
//!   do not establish is Unknown, never Proven.
//!
//! ## Dataform SQLX
//!
//! Pass a complete SQLX model to the SQL entrypoints. KumoSQL reads the SQL body without
//! executing JavaScript or pre/post operations. Pairwise proofs require matching blocks.
//! A literal `${ref("source")}` can use the caller's exact `source` schema or in-memory table.
//! Symbolic analyses keep distinct references separate and treat `${self()}` as opaque.
//! They assume each reference resolves consistently in the same Dataform environment.
//!
//! Dynamic fragments such as `${when(...)}` can introduce arbitrary SQL. An expression spelled identically in a scalar position on both sides can be read as a shared opaque value with [`prove_equivalent_shared`], which lists it as an assumption (see [`shared_templates`]); anything file dependent is never shared. Only identical
//! templates passing input checks qualify for an identity proof, with an explicit assumption.
//! Execution and external solvers require concrete SQL. For other templates compile the model
//! before requesting those operations. SQL-producing rewrites preserve the original blocks,
//! while returned SQL ASTs use content-derived names for uncompiled references.

pub mod admission;
pub mod assumption_sql;
pub mod assumptions;
pub mod cache;
pub mod canonical;
mod closed;
mod closed_kernel;
mod closed_lower;
pub mod comparison;
pub mod congruence;
pub mod containment;
pub mod deadline;
pub mod difference_surface;
pub mod equivalence;
pub mod error_preservation;
pub mod eval;
pub mod exact;
pub mod fd;
pub mod fd_rewrite;
// Kernel Rust is translated with --kernel, which refuses array literals, so it joins lists
// with `vec![..].concat()`.
#[allow(clippy::useless_vec)]
mod gate_kernel;
mod gate_lower;
mod input_checks;
pub mod lift_subqueries;
pub mod logic;
#[allow(dead_code)] // Shadow lowering has no production consumers yet.
mod plan;
pub mod reconcile;
pub mod record;
pub mod row_conditions;
pub mod schema;
pub mod search;
pub mod shared_templates;
pub mod smt;
pub mod sqlsolver;
mod sqlx;
pub mod star_columns;
mod statement_premises;
pub mod synthetic;
pub mod tie_determinism;
pub mod util;
pub mod value;
pub mod verdict_reason;
pub mod volatile;
pub mod wildcard;
pub mod work;
pub mod z3;

pub use admission::{
    assess, decide, grant_same_tie_breaking, same_tie_sites, Admission, AdmissionCode,
    AdmissionPolicy, AdmissionReason, Discharge, Observation, Premise, PremiseKind,
    ProofAssessment, ProofOutcome, UnresolvedCause,
};
pub use assumption_sql::{
    assumption_checks, using_type_check, AssumptionCheck, CheckExpectation, CheckTarget,
    ContractFactCheck,
};
pub use assumptions::{
    assess_assumptions, classify_text, Assumption, AssumptionCategory, AssumptionPolicy,
    AssumptionReport, AssumptionStatus, CategorySet, DataRule, PolicyDecision,
};
pub use cache::{CacheStats, ProofCache};
pub use canonical::{
    canonicalize_expr, canonicalize_query, canonicalize_sql, CanonError, CanonOptions, Canonical,
};
#[doc(hidden)]
pub use closed::closed_kernel_decides;
pub use congruence::{
    prove_by_congruence, ChangedSubtree, CongruenceOptions, CongruenceResult, SharedNondeterminism,
    SubtreeKind, CONGRUENCE_METHOD, SHARED_CHOICE_ASSUMPTION,
};
pub use containment::{
    assess_containment, check_containment, check_containment_with, decide_containment,
    ContainmentAssessment, ContainmentDecision, ContainmentDirection, ContainmentObservation,
    ContainmentPolicy, ContainmentResult, ContainmentSemantics, ContainmentStatus,
};
pub use difference_surface::{find_difference_surface, DifferenceKind, DifferenceSurface};
pub use equivalence::{
    build_bag_verifier_sql, prove_equivalent, prove_statements, EquivalenceResult,
    EquivalenceStatus, ProveOptions, IDENTICAL_SOURCE_PREMISE, LAYOUT_ONLY_SOURCE_PREMISE,
};
pub use error_preservation::ErrorPreservation;
pub use eval::{evaluate_query, evaluate_sql, Database, EvalError, Relation, Table};
pub use exact::{EXACT_ARITHMETIC_ASSUMPTION, OPERAND_ASSUMPTION, ORDER_ASSUMPTION};
pub use fd::{DeterminantMatching, FunctionalDependency};
pub use lift_subqueries::{count_inline_subqueries, lift_subqueries, LiftDiagnostic, LiftResult};
pub use logic::{Decision, PredicateFacts, RowAxiom, Witness};
pub use plan::certificate;
pub use reconcile::{
    build_reconcile_sql, AsOf, NumericTolerance, PinnedQuery, ReconcileOptions, ReconcileSql,
    ReconcileSqlError, SnapshotPin, ToleranceMode,
};
pub use record::{
    fd_rule_ids, kumosql_commit, output_record, rule_id, rule_ids, FactSource, ProofRecord,
    RecordFact, RecordInputs, RecordStatus, KUMOSQL_VERSION, OUTPUT_RECORD_SCHEMA,
    PROOF_RECORD_SCHEMA,
};
pub use row_conditions::{RowCondition, RowConditionError};
pub use schema::{
    key_comparison, ForeignKey, KeyComparison, ProverSchema, RelationKind, ScopedUniqueKey,
    TableFactsSpec, TableSchema, BINARY_COLLATION_PREMISE, DECLARED_FACTS_NOTE,
    EXACT_VALUE_PREMISE,
};
pub use search::{ColType, Comparison, SearchConfig};
pub use shared_templates::prove_equivalent_shared;
pub use smt::{
    prove_equivalent_smt, prove_equivalent_smt_extended, Condition, ConditionKind, Counterexample,
    SmtEquivalenceResult, SmtOptions, SmtStatus,
};
pub use star_columns::{
    check_star_columns, star_columns_subject, star_columns_text, StarColumns, StarRefusal,
};
pub use synthetic::{
    check_result_equivalence, check_result_equivalence_with_runner, generate_synthetic_dataset,
    generate_synthetic_dataset_with, BuiltinRunner, QueryOutput, QueryRunner, ResultEquivalence,
    ResultEquivalenceStatus, RunnerError, SyntheticDataset, SyntheticError, SyntheticOptions,
    SyntheticSchema, SyntheticTable,
};
pub use tie_determinism::{
    check_query_ties, check_query_ties_with, check_tie_determinism, check_tie_determinism_with,
    tie_check_sql, TieFacts, TieFinding, TieKind, TieReport,
};
pub use value::Value;
pub use verdict_reason::{
    blocked_shape, ReasonLocation, Resolution, ResolutionKind, UnknownReasonCode, VerdictReason,
    UNCLASSIFIED_FAMILY,
};
