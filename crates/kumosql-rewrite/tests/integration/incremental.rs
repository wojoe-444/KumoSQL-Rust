//! Incremental rewriting: each rule is verified against the last proven text, a rule that cannot be
//! proven is skipped with its reason, and the declared inputs (schema, keys) reach the prover.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kumosql_prover::admission::AdmissionPolicy;
use kumosql_prover::{ProveOptions, ProverSchema, TableSchema, UnknownReasonCode};
use kumosql_rewrite::{
    apply_rules_incremental, apply_rules_incremental_in, canonical_rule_order, verify_rewrite,
    IncrementalOptions, RewriteRule, RuleRegistry, SkipStatus, StatementRewrite,
    VerificationStatus, MAX_PASSES,
};
use kumosql_sql::ast::*;

/// A deliberately wrong rule: it drops every WHERE.
struct DropWhereRule;

impl RewriteRule for DropWhereRule {
    fn name(&self) -> &str {
        "test_drop_where"
    }
    fn summary(&self) -> &str {
        "Deliberately wrong rule used to check verification"
    }
    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        let mut changed = 0;
        if let Statement::Query(q) = statement {
            if let SetExpr::Select(s) = &mut q.body {
                if s.where_clause.take().is_some() {
                    changed += 1;
                }
            }
        }
        Ok(StatementRewrite::changed(changed))
    }
}

/// Replaces `SELECT *` by `SELECT x, y`: equal only for a table whose columns are exactly those.
struct ExpandStarRule;

impl RewriteRule for ExpandStarRule {
    fn name(&self) -> &str {
        "test_expand_star"
    }
    fn summary(&self) -> &str {
        "Expands a star into two named columns"
    }
    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        let mut changed = 0;
        if let Statement::Query(q) = statement {
            if let SetExpr::Select(s) = &mut q.body {
                let mut items = Vec::new();
                for item in std::mem::take(&mut s.projection) {
                    if matches!(item, SelectItem::Wildcard(_)) {
                        changed += 1;
                        for name in ["x", "y"] {
                            items.push(SelectItem::expr(Expr::Identifier(Ident::new(name)), None));
                        }
                    } else {
                        items.push(item);
                    }
                }
                s.projection = items;
            }
        }
        Ok(StatementRewrite::changed(changed))
    }
}

/// Counts how often it runs and never changes anything.
struct CountingRule(Arc<AtomicUsize>);

impl RewriteRule for CountingRule {
    fn name(&self) -> &str {
        "test_count"
    }
    fn summary(&self) -> &str {
        "Counts its applications"
    }
    fn rewrite_statement(
        &self,
        _statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(StatementRewrite::changed(0))
    }
}

fn registry() -> RuleRegistry {
    let mut registry = RuleRegistry::builtin();
    registry.register(Arc::new(DropWhereRule)).unwrap();
    registry.register(Arc::new(ExpandStarRule)).unwrap();
    registry
}

const MIXED: &str =
    "SELECT id FROM `p.d.t` WHERE 1 = 1 AND (id > 1) AND name <> 'hunter2-secret-literal'";
const MIXED_RULES: [&str; 3] = [
    "remove_trivial_predicates",
    "test_drop_where",
    "remove_redundant_parentheses",
];

#[test]
fn an_unprovable_rule_is_skipped_and_the_proven_ones_are_kept() {
    let result = apply_rules_incremental_in(
        &registry(),
        &MIXED_RULES,
        MIXED,
        &IncrementalOptions::default(),
    )
    .unwrap();
    // the proven steps compose; the wrong rule contributes nothing
    assert!(result.success(), "{result:#?}");
    assert_eq!(
        result.applied_rules(),
        ["remove_trivial_predicates", "remove_redundant_parentheses"]
    );
    assert!(
        result.sql().contains("WHERE id > 1 AND"),
        "{}",
        result.sql()
    );
    assert!(!result.sql().contains("1 = 1"), "{}", result.sql());
    assert_eq!(result.verification().status, VerificationStatus::Proven);
    assert_eq!(result.skipped.len(), 1);
    let skipped = &result.skipped[0];
    assert_eq!(skipped.rule, "test_drop_where");
    assert_eq!(skipped.pass, 1);
    assert!(
        matches!(skipped.status, SkipStatus::Unproven | SkipStatus::Refuted),
        "{skipped:?}"
    );
    // the chain is sound by transitivity: the composition is equivalent to the input
    let end_to_end = verify_rewrite(MIXED, result.sql(), None);
    assert!(end_to_end.trusted(), "{end_to_end:#?}");
}

#[test]
fn skip_reasons_never_quote_the_query() {
    let result = apply_rules_incremental_in(
        &registry(),
        &MIXED_RULES,
        MIXED,
        &IncrementalOptions::default(),
    )
    .unwrap();
    let json = serde_json::to_string(&result.skipped).unwrap();
    for needle in ["hunter2", "secret-literal", "SELECT", "p.d.t"] {
        assert!(!json.contains(needle), "{needle} in {json}");
    }
}

#[test]
fn the_same_input_gives_the_same_applied_and_skipped_lists() {
    let run = || {
        let result = apply_rules_incremental_in(
            &registry(),
            &MIXED_RULES,
            MIXED,
            &IncrementalOptions::default(),
        )
        .unwrap();
        (
            result.sql().to_string(),
            result.applied_rules(),
            serde_json::to_string(&result.skipped).unwrap(),
        )
    };
    assert_eq!(run(), run());
}

#[test]
fn when_every_rule_is_skipped_the_text_is_the_input_and_the_reason_is_typed() {
    let result = apply_rules_incremental_in(
        &registry(),
        &["test_drop_where"],
        "SELECT id FROM `p.d.t` WHERE id > 1",
        &IncrementalOptions::default(),
    )
    .unwrap();
    assert_eq!(result.sql(), "SELECT id FROM `p.d.t` WHERE id > 1");
    assert!(result.applied_rules().is_empty());
    assert!(!result.success());
    assert_eq!(result.verification().status, VerificationStatus::Unproven);
    assert_eq!(result.skipped.len(), 1);
}

#[test]
fn a_clean_run_has_nothing_skipped() {
    let result = apply_rules_incremental(
        &canonical_rule_order(),
        "SELECT id FROM `p.d.t` WHERE 1 = 1 AND id > 2",
        &IncrementalOptions::default(),
    )
    .unwrap();
    assert!(result.success(), "{result:#?}");
    assert!(result.skipped.is_empty());
    assert!(result
        .applied_rules()
        .contains(&"remove_trivial_predicates".to_string()));
    assert_eq!(result.verification().status, VerificationStatus::Proven);
}

#[test]
fn unknown_rules_are_an_error_not_a_skip() {
    assert!(apply_rules_incremental(
        &["no_such_rule"],
        "SELECT 1",
        &IncrementalOptions::default()
    )
    .is_err());
}

#[test]
fn a_sequence_runs_each_rule_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = RuleRegistry::builtin();
    registry
        .register(Arc::new(CountingRule(calls.clone())))
        .unwrap();
    apply_rules_incremental_in(
        &registry,
        &["test_count", "remove_trivial_predicates", "test_count"],
        "SELECT id FROM `p.d.t` WHERE 1 = 1",
        &IncrementalOptions::default(),
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(MAX_PASSES, 16);
}

// ------------------------------------------------------------------ declared inputs

const STAR: &str = "SELECT * FROM `p.d.t`";

fn with_schema(columns: &[&str]) -> IncrementalOptions {
    let table =
        TableSchema::new(columns.iter().copied()).with_types(columns.iter().map(|c| (*c, "INT64")));
    IncrementalOptions {
        prove: ProveOptions::default().with_schema(ProverSchema::new().with_table("p.d.t", table)),
        ..Default::default()
    }
}

#[test]
fn a_schema_turns_an_unprovable_star_expansion_into_a_proven_step() {
    let without = apply_rules_incremental_in(
        &registry(),
        &["test_expand_star"],
        STAR,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(without.sql(), STAR);
    assert_eq!(without.skipped.len(), 1);
    let reason = without.skipped[0]
        .unknown_reason
        .as_ref()
        .expect("a typed reason");
    assert!(!reason.resolution.detail.is_empty(), "{reason:#?}");

    let with = apply_rules_incremental_in(
        &registry(),
        &["test_expand_star"],
        STAR,
        &with_schema(&["x", "y"]),
    )
    .unwrap();
    assert!(with.success(), "{with:#?}");
    assert!(with.skipped.is_empty());
    assert_eq!(with.applied_rules(), ["test_expand_star"]);
    assert!(
        with.sql().contains("x, y") || with.sql().contains("x,"),
        "{}",
        with.sql()
    );

    // a schema listing other columns does not prove it
    let other = apply_rules_incremental_in(
        &registry(),
        &["test_expand_star"],
        STAR,
        &with_schema(&["x", "y", "z"]),
    )
    .unwrap();
    assert_eq!(other.sql(), STAR);
    assert_eq!(other.skipped.len(), 1);
}

const LIMITED: &str = "WITH a AS (SELECT id, x FROM `p.d.t` ORDER BY x LIMIT 5) SELECT a.id FROM a";

fn keyed(authorized: bool) -> IncrementalOptions {
    let table = TableSchema::new(["id", "x"]).with_types([("id", "INT64"), ("x", "INT64")]);
    IncrementalOptions {
        prove: ProveOptions::default()
            .with_schema(ProverSchema::new().with_table("p.d.t", table))
            .with_unique_key("p.d.t", ["x"]),
        policy: AdmissionPolicy {
            authorized_facts: authorized,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn a_declared_key_enables_the_rule_only_when_authorized() {
    // without a key the LIMIT picks among ties: the inlining is skipped
    let none =
        apply_rules_incremental(&["inline_single_use_ctes"], LIMITED, &Default::default()).unwrap();
    assert_eq!(none.sql(), LIMITED);
    assert_eq!(none.skipped.len(), 1);
    assert_eq!(
        none.skipped[0].unknown_reason.as_ref().unwrap().code,
        UnknownReasonCode::Nondeterministic
    );

    // a declaration alone authorizes nothing
    let declared =
        apply_rules_incremental(&["inline_single_use_ctes"], LIMITED, &keyed(false)).unwrap();
    assert_eq!(declared.sql(), LIMITED);
    assert_eq!(declared.skipped.len(), 1);
    assert_eq!(declared.verification().status, VerificationStatus::Unproven);

    // authorized: the key decides the ties and the step is kept
    let authorized =
        apply_rules_incremental(&["inline_single_use_ctes"], LIMITED, &keyed(true)).unwrap();
    assert!(authorized.success(), "{authorized:#?}");
    assert!(authorized.skipped.is_empty());
    assert_eq!(authorized.applied_rules(), ["inline_single_use_ctes"]);
    assert!(!authorized.sql().contains("WITH"), "{}", authorized.sql());
    // the premise the step rests on is recorded
    assert!(
        authorized.pipeline.steps[0]
            .verification
            .checks
            .iter()
            .any(|c| serde_json::to_string(&c.evidence)
                .unwrap()
                .contains("(x) is unique in")),
        "{authorized:#?}"
    );
}

#[test]
fn the_canonical_order_keeps_proven_steps_when_one_rule_is_skipped() {
    // the key-dependent rule is skipped without the key; the others still apply
    let sql =
        "WITH a AS (SELECT id, x FROM `p.d.t` WHERE 1 = 1 ORDER BY x LIMIT 5) SELECT a.id FROM a";
    let without =
        apply_rules_incremental(&canonical_rule_order(), sql, &Default::default()).unwrap();
    assert!(without.applied_rules().iter().all(|r| r == "format_sql"));
    assert!(
        without
            .skipped
            .iter()
            .any(|s| s.rule == "inline_single_use_ctes"),
        "{:?}",
        without.skipped
    );
    // each skipped rule is listed once, even though the canonical order makes several passes
    let mut names: Vec<_> = without.skipped.iter().map(|s| s.rule.clone()).collect();
    let total = names.len();
    names.dedup();
    assert_eq!(names.len(), total, "{:?}", without.skipped);

    let with = apply_rules_incremental(&canonical_rule_order(), sql, &keyed(true)).unwrap();
    assert!(with.success(), "{with:#?}");
    assert!(with.skipped.is_empty(), "{:?}", with.skipped);
    assert!(with
        .applied_rules()
        .contains(&"remove_trivial_predicates".to_string()));
    assert!(with
        .applied_rules()
        .contains(&"inline_single_use_ctes".to_string()));
}
