//! Verified SQL rewriting for KumoSQL-Rust.
//!
//! * [`engine`]: the [`RewriteRule`] trait, the driver every rule shares (SQLX masking, scripts,
//!   per-statement isolation, token-level source splicing, self-checks) and the deterministic
//!   [`RuleRegistry`].
//! * [`cleanup`], [`prune_ctes`], [`inline_ctes`], [`lift`], [`format`]: the built-in rules
//!   (`remove_trivial_predicates`, `remove_redundant_parentheses`, `deduplicate_ctes`,
//!   `remove_unused_ctes`, `prune_unused_cte_columns`, `remove_redundant_distinct`,
//!   `inline_single_use_ctes`, `lift_subqueries`, `format_sql`).
//! * [`rewrite`]: [`apply_rule`], [`apply_rules`], [`verify_rewrite`], [`check_idempotence`],
//!   [`canonical_rule_order`] and the opt-in [`attach_planner_check`] (BigQuery dry runs through a
//!   caller-supplied transport). Every step is verified by `kumosql-prover`; only `unchanged` and
//!   `proven` results are trusted.
//! * [`incremental`]: [`apply_rules_incremental`], the same rules verified one at a time against the
//!   last proven text: a rule that cannot be proven is skipped with its reason and the rest continue.
//! * [`synthetic_check`]: opt-in synthetic-data evidence executed by `kumosql-eval`.
//! * [`evidence_summary`]: anonymized evidence counts.
//! * [`query_optimizer`]: relational rewrite rules whose output is returned only when proven.
//! * [`sql_simplify`]: simpler candidate forms of one query, and [`sql_simplify::tidy`].
//! * [`filter_pushdown`]: refusal-first, advice-only proposals to move a filter every consumer of a
//!   model applies into the model itself.
//!
//! ```
//! use kumosql_rewrite::{apply_rule, apply_rules, canonical_rule_order, VerificationStatus};
//!
//! // only the tokens the rule changed are replaced; the comment and layout stay
//! let sql = "SELECT id\nFROM `p.d.t` -- orders\nWHERE 1 = 1 AND id > 2";
//! let result = apply_rule("remove_trivial_predicates", sql).unwrap();
//! assert_eq!(result.sql, "SELECT id\nFROM `p.d.t` -- orders\nWHERE id > 2");
//! assert_eq!(result.verification.status, VerificationStatus::Proven);
//! assert!(result.success());
//!
//! // a whole pipeline is verified step by step and end to end
//! let pipeline = apply_rules(&canonical_rule_order(), sql).unwrap();
//! assert!(pipeline.verification.trusted());
//! ```

mod ast_util;
pub mod cleanup;
pub mod engine;
pub mod evidence_summary;
pub mod filter_pushdown;
pub mod fix;
pub use fix::{fix_sql, FixError, FixOutput, UniqueKeys, FIX_RULES};
pub mod format;
pub mod incremental;
pub mod inline_ctes;
pub mod lift;
pub mod prune_ctes;
pub mod query_optimizer;
pub mod rewrite;
pub mod sql_simplify;
mod sqlx;
pub mod synthetic_check;

pub use cleanup::{
    cost_rule_catalog, distinct_is_redundant, simplify_predicate, CostRuleSpec,
    DeduplicateCtesRule, RemoveRedundantDistinctRule, RemoveRedundantParenthesesRule,
    RemoveTrivialPredicatesRule, RemoveUnusedCtesRule,
};
pub use engine::{
    apply_statement_rule, available_rules, default_registry, get_rule, has_template_tags,
    RegistryError, RewriteRule, RuleDiagnostic, RuleOutput, RuleRegistry, StatementRewrite,
    FATAL_DIAGNOSTIC_CODES,
};
pub use evidence_summary::{
    summarize_evidence, EvidenceGateError, EvidenceSummary, DEFAULT_MIN_CHANGED, SYNTHETIC_KIND,
};
pub use filter_pushdown::{
    find_upstream_filter_proposals, find_upstream_filter_proposals_script,
    find_upstream_filter_proposals_sql, FilterProposal, FilterPushdownResult, Refusal,
};
pub use format::{layout_only_change, FormatSqlRule};
pub use incremental::{
    apply_rules_incremental, apply_rules_incremental_in, unadmitted_rewrite, IncrementalOptions,
    IncrementalResult, MissingPremise, SkipStatus, SkippedRule, UnadmittedRewrite,
    UnadmittedStatus, MAX_PASSES,
};
pub use inline_ctes::InlineSingleUseCtesRule;
pub use kumosql_prover::admission::{Admission, AdmissionCode, AdmissionPolicy, AdmissionReason};
pub use kumosql_prover::volatile::value_variation;
pub use lift::LiftSubqueriesRule;
pub use prune_ctes::PruneUnusedCteColumnsRule;
pub use query_optimizer::{
    optimize, rewrite_candidates, Candidate, Catalog, OptimizeOptions, Outcome,
};
pub use rewrite::{
    apply_rule, apply_rule_in, apply_rule_instance, apply_rule_instance_with, apply_rules,
    apply_rules_in, attach_planner_check, canonical_rule_order, canonical_rule_order_in,
    check_idempotence, check_idempotence_in, combine_steps, result_from_output,
    result_from_output_admitting, verify_rewrite, verify_rewrite_admitting, verify_rewrite_with,
    AttachEvidence, EvidenceSource, IdempotenceCheck, PipelineResult, PlannerOptions,
    RewriteResult, Verification, VerificationCheck, VerificationStatus, INDEPENDENT_CHECK,
    INDEPENDENT_CHECK_RULES,
};
pub use sql_simplify::{simpler_forms, tidy};
pub use synthetic_check::{
    attach_synthetic_check, EvalRunner, SyntheticCheckOptions, DEFAULT_SEEDS,
};
