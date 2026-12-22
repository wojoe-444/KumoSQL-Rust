//! `inline_single_use_ctes`, `lift_subqueries`, `format_sql` and the registry.

use std::sync::Arc;

use kumosql_rewrite::{
    apply_rule, apply_rule_in, apply_rule_instance, apply_rules, available_rules, default_registry,
    get_rule, layout_only_change, verify_rewrite, FormatSqlRule, RewriteRule, RuleRegistry,
    StatementRewrite, VerificationStatus,
};
use kumosql_sql::ast::*;
use kumosql_sql::formatting::{CommaPosition, FormatPreferences};

const RULE: &str = "inline_single_use_ctes";

fn inline(sql: &str) -> kumosql_rewrite::RewriteResult {
    apply_rule(RULE, sql).unwrap()
}

#[test]
fn inlines_single_use_cte_and_keeps_reference_alias() {
    let result = inline(
        "WITH o AS (SELECT customer_id FROM `p.d.orders`)\nSELECT x.customer_id FROM o AS x",
    );
    assert_eq!(result.changes, 1);
    assert!(!result.sql.contains("WITH"), "{}", result.sql);
    assert!(result.sql.contains(") AS x"), "{}", result.sql);
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn unaliased_reference_gets_the_cte_name_as_alias() {
    let result = inline("WITH o AS (SELECT id FROM `p.d.orders`) SELECT o.id FROM o");
    assert!(result.sql.contains(") AS o"), "{}", result.sql);
    assert!(result.sql.contains("o.id"));
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn multi_use_cte_is_kept_and_single_use_neighbour_is_inlined() {
    let source = "WITH shared AS (SELECT id FROM `p.d.a`),\nonce AS (SELECT id FROM `p.d.b`)\n\
                  SELECT s1.id FROM shared AS s1 JOIN shared AS s2 ON s1.id = s2.id JOIN once ON once.id = s1.id";
    let result = inline(source);
    assert_eq!(result.changes, 1);
    assert!(result.sql.contains("shared AS ("));
    assert!(!result.sql.contains("once AS ("));
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn a_rewrite_the_prover_cannot_read_is_reported_but_never_trusted() {
    // the prover does not normalize SELECT * over a USING join: unknown, never wrong
    let source = "WITH shared AS (SELECT id FROM `p.d.a`),\nonce AS (SELECT id FROM `p.d.b`)\n\
                  SELECT * FROM shared AS s1 JOIN shared AS s2 USING (id) JOIN once USING (id)";
    let result = inline(source);
    assert_eq!(result.changes, 1);
    assert!(result.rule_success);
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    assert!(!result.verification.trusted());
    assert!(!result.success());
    assert!(result.verification.details[0].contains("USING"));
}

#[test]
fn chained_single_use_ctes_inline_in_dependency_order() {
    let source = "WITH a AS (SELECT id FROM `p.d.t`),\nb AS (SELECT id FROM a WHERE id > 1)\nSELECT * FROM b";
    let result = inline(source);
    assert_eq!(result.changes, 2);
    assert!(!result.sql.contains("WITH"));
    let (t, a, cond) = (
        result.sql.find("p.d.t").unwrap(),
        result.sql.find(") AS a").unwrap(),
        result.sql.find("id > 1").unwrap(),
    );
    assert!(t < a && a < cond, "{}", result.sql);
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn cte_used_from_another_cte_is_inlined_there() {
    let source = "WITH a AS (SELECT id FROM `p.d.t`),\nb AS (SELECT id FROM a),\nc AS (SELECT id FROM `p.d.u`)\n\
                  SELECT b1.id FROM b AS b1 JOIN b AS b2 ON b1.id = b2.id JOIN c ON c.id = b1.id";
    let result = inline(source);
    assert_eq!(result.changes, 2);
    assert!(result.sql.contains("b AS ("));
    assert!(!result.sql.contains("a AS ("));
    assert!(!result.sql.contains("c AS ("));
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn create_table_as_is_inlined_and_verified() {
    let result = inline(
        "CREATE OR REPLACE TABLE `p.d.out` AS\nWITH a AS (SELECT id FROM `p.d.t`) SELECT id FROM a",
    );
    assert_eq!(result.changes, 1);
    assert!(
        result.sql.contains("CREATE OR REPLACE TABLE `p.d.out` AS"),
        "{}",
        result.sql
    );
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn sqlx_interpolations_are_preserved_and_verified() {
    let source =
        "config { type: \"table\" }\n\nWITH o AS (SELECT customer_id FROM ${ref(\"orders\")})\n\
                  SELECT c.id\nFROM ${ref(\"customers\")} AS c\nJOIN o ON o.customer_id = c.id";
    let result = inline(source);
    assert_eq!(result.changes, 1, "{:?}", result.diagnostics);
    assert!(result.sql.starts_with("config { type: \"table\" }\n\n"));
    assert!(result.sql.contains("${ref(\"orders\")}"));
    assert!(result.sql.contains("${ref(\"customers\")}"));
    assert_eq!(
        result.verification.status,
        VerificationStatus::Proven,
        "{:?}",
        result.verification
    );
}

#[test]
fn nondeterministic_body_inlined_once_is_never_trusted_unless_proven() {
    let result = inline("WITH a AS (SELECT RAND() AS r) SELECT r FROM a");
    assert_eq!(result.changes, 1);
    assert!(result.rule_success);
    // the prover cannot show RAND() stable: unknown over wrong
    assert_ne!(result.verification.status, VerificationStatus::Unchanged);
    if result.verification.status != VerificationStatus::Proven {
        assert!(!result.success());
    }
}

#[test]
fn conservative_skips_leave_sql_byte_for_byte() {
    for sql in [
        // referenced twice
        "WITH a AS (SELECT 1 AS x) SELECT * FROM a JOIN a AS b ON TRUE",
        "WITH a AS (SELECT 1 AS id) SELECT * FROM a JOIN a AS a2 USING (id)",
        // unused
        "WITH a AS (SELECT 1 AS x) SELECT 2",
        // reference differs in case from the CTE name
        "WITH a AS (SELECT 1 AS x) SELECT * FROM A",
        // recursive WITH
        "WITH RECURSIVE a AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM a WHERE x < 3) SELECT * FROM a",
        // a nested WITH scope could shadow the name
        "WITH a AS (SELECT 1 AS x) SELECT * FROM (WITH a AS (SELECT 2 AS x) SELECT * FROM a)",
        // time travel on the reference
        "WITH a AS (SELECT 1 AS x) SELECT * FROM a FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01'",
        // a qualified table that merely shares the CTE name
        "WITH t AS (SELECT 1 AS x) SELECT * FROM `p.d.t` JOIN t ON TRUE JOIN t AS t2 ON TRUE",
    ] {
        let result = inline(sql);
        assert_eq!(result.changes, 0, "{sql}");
        assert_eq!(result.sql, sql);
        assert_eq!(result.verification.status, VerificationStatus::Unchanged, "{sql}");
    }
}

#[test]
fn qualified_table_with_same_name_is_not_counted_as_a_reference() {
    let result = inline("WITH t AS (SELECT 1 AS x) SELECT * FROM `p.d.t` JOIN t ON TRUE");
    assert_eq!(result.changes, 1);
    assert!(result.sql.contains("`p.d.t`"));
    assert_eq!(result.verification.status, VerificationStatus::Proven);
}

#[test]
fn inline_rule_is_idempotent() {
    let rule = get_rule(RULE).unwrap();
    let once = rule
        .apply("WITH a AS (SELECT id FROM `p.d.t`) SELECT * FROM a")
        .sql;
    let twice = rule.apply(&once);
    assert_eq!(twice.changes, 0);
    assert_eq!(twice.sql, once);
}

// --- registry ---------------------------------------------------------------

#[test]
fn built_in_rules_are_registered_in_a_fixed_order() {
    assert_eq!(
        available_rules(),
        [
            "lift_subqueries",
            "remove_trivial_predicates",
            "remove_redundant_parentheses",
            "deduplicate_ctes",
            "remove_unused_ctes",
            "prune_unused_cte_columns",
            "remove_redundant_distinct",
            "inline_single_use_ctes",
            "format_sql",
        ]
    );
    for (_, rule) in default_registry().rules() {
        assert!(!rule.summary().is_empty());
    }
}

#[test]
fn unknown_rule_names_the_known_rules() {
    let error = match get_rule("no_such_rule") {
        Err(e) => e.to_string(),
        Ok(_) => panic!("unknown rule found"),
    };
    assert!(
        error.contains("no_such_rule") && error.contains("lift_subqueries"),
        "{error}"
    );
}

#[test]
fn duplicate_rule_name_is_rejected() {
    let mut registry = RuleRegistry::builtin();
    let clash = Arc::new(kumosql_rewrite::LiftSubqueriesRule);
    let error = registry.register(clash).unwrap_err();
    assert!(error.to_string().contains("already registered"));
}

#[test]
fn lift_rule_matches_public_function_and_is_verified() {
    let source = "SELECT c.id FROM (SELECT id FROM `p.d.customers`) AS c";
    let result = apply_rule("lift_subqueries", source).unwrap();
    assert_eq!(result.sql, kumosql_prover::lift_subqueries(source).sql);
    assert_eq!(result.changes, 1);
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    assert!(result.success());

    let deep = "SELECT s.id FROM (SELECT s.id FROM (SELECT s.id FROM (SELECT id FROM `p.d.customers`) AS s) AS s) AS s";
    let deep_result = apply_rule("lift_subqueries", deep).unwrap();
    assert_eq!(deep_result.changes, 3);
    assert_eq!(kumosql_prover::count_inline_subqueries(&deep_result.sql), 0);
    assert_eq!(deep_result.verification.status, VerificationStatus::Proven);
    assert!(deep_result.success());
}

#[test]
fn unchanged_output_is_reported_as_unchanged() {
    let source = "SELECT id FROM `p.d.customers`";
    let result = apply_rule("lift_subqueries", source).unwrap();
    assert_eq!(result.sql, source);
    assert_eq!(result.verification.status, VerificationStatus::Unchanged);
    assert!(result.success());
}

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

#[test]
fn wrong_rule_output_is_flagged_and_never_trusted() {
    let mut registry = RuleRegistry::builtin();
    registry.register(Arc::new(DropWhereRule)).unwrap();
    let result = apply_rule_in(
        &registry,
        "test_drop_where",
        "SELECT id FROM `p.d.t` WHERE id > 1",
    )
    .unwrap();
    assert_eq!(result.changes, 1);
    assert!(result.rule_success);
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    assert!(!result.verification.details.is_empty());
    assert!(!result.success());
}

/// A rule that panics: the statement keeps its source.
struct PanickingRule;

impl RewriteRule for PanickingRule {
    fn name(&self) -> &str {
        "test_panics"
    }
    fn summary(&self) -> &str {
        "Panics"
    }
    fn rewrite_statement(
        &self,
        _statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        panic!("boom")
    }
}

#[test]
fn a_panicking_rule_fails_without_changing_the_text() {
    let result = apply_rule_instance(&PanickingRule, "SELECT 1 AS x");
    assert_eq!(result.sql, "SELECT 1 AS x");
    assert!(!result.rule_success);
    assert!(result
        .diagnostics
        .iter()
        .any(|d| d.code == "transform_error"));
    assert_eq!(result.verification.status, VerificationStatus::Failed);
}

#[test]
fn pipeline_verifies_each_step_and_overall_result() {
    let source = "WITH o AS (SELECT customer_id FROM `p.d.orders`)\n\
                  SELECT c.id FROM `p.d.customers` AS c JOIN o ON o.customer_id = c.id";
    let result = apply_rules(&["inline_single_use_ctes", "lift_subqueries"], source).unwrap();
    let rules: Vec<&str> = result.steps.iter().map(|s| s.rule.as_str()).collect();
    assert_eq!(rules, ["inline_single_use_ctes", "lift_subqueries"]);
    for step in &result.steps {
        assert_eq!(
            step.verification.status,
            VerificationStatus::Proven,
            "{}",
            step.rule
        );
    }
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    // the inliner made `o` a derived table; the lifter made it a CTE again
    assert!(result.sql.contains("WITH o AS"), "{}", result.sql);
    assert!(result.success());
}

#[test]
fn failed_rule_overrides_unchanged_text() {
    let result = apply_rule("lift_subqueries", "SELECT * FROM").unwrap();
    assert_eq!(result.sql, "SELECT * FROM");
    assert!(!result.rule_success);
    assert_eq!(result.verification.status, VerificationStatus::Failed);
    assert!(!result.success());
    let kinds: Vec<(&str, &str)> = result
        .verification
        .checks
        .iter()
        .map(|c| (c.kind.as_str(), c.outcome.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [("change_detection", "passed"), ("rewrite", "failed")]
    );
}

// --- format_sql ---------------------------------------------------------------

fn assert_layout_refused(left: &str, right: &str) {
    for (a, b) in [(left, right), (right, left)] {
        assert!(!layout_only_change(a, b), "{a} -> {b}");
        let result = verify_rewrite(a, b, None);
        assert_eq!(
            result.status,
            VerificationStatus::Unproven,
            "{a} -> {b}: {result:?}"
        );
        assert!(!result.trusted());
    }
}

#[test]
fn layout_preserves_case_sensitive_routines() {
    assert_layout_refused("SELECT d.f(1) AS x", "SELECT d.F(1) AS x");
    assert_layout_refused("SELECT d.abs(1)", "SELECT d.ABS(1)");
    assert_layout_refused("SELECT f(1)", "SELECT F(1)");
    let script = "CREATE TEMP FUNCTION f(x INT64) AS (x); CREATE TEMP FUNCTION F(x INT64) AS (x+1); SELECT f(1)";
    assert_layout_refused(script, &script.replace("SELECT f", "SELECT F"));
    let shadow = "CREATE TEMP FUNCTION abs(x INT64) AS (x); SELECT abs(-1)";
    assert_layout_refused(shadow, &shadow.replace("SELECT abs", "SELECT ABS"));
    assert_layout_refused(shadow, &shadow.replace("FUNCTION abs", "FUNCTION ABS"));
    assert!(layout_only_change(
        script,
        &script.replace("SELECT f", "select  f")
    ));
    let sqlx = "config { type: 'view' }\nselect d.f(x) from ${ref('src')}";
    assert_layout_refused(sqlx, &sqlx.replace("d.f", "d.F"));
}

#[test]
fn layout_preserves_dashed_paths_and_allows_arithmetic_spacing() {
    // Both parse, but the gap turns the suffix of the table name into an alias.
    let joined = "SELECT * FROM a-1x";
    let split = "SELECT * FROM a-1 x";
    assert_ne!(
        kumosql_sql::parse_statements(joined).unwrap(),
        kumosql_sql::parse_statements(split).unwrap()
    );
    assert!(!layout_only_change(joined, split));
    assert!(!layout_only_change(split, joined));

    let valid = "SELECT * FROM a-b.d.t";
    assert!(kumosql_sql::parse_statements(valid).is_ok());
    for invalid in [
        "SELECT * FROM a - b.d.t",
        "SELECT * FROM a- b.d.t",
        "SELECT * FROM a -b.d.t",
    ] {
        assert!(kumosql_sql::parse_statements(invalid).is_err());
        assert_layout_refused(valid, invalid);
    }
    for (a, b) in [
        (valid, "select *\nfrom a-b.d.t"),
        ("SELECT * FROM `a-b.d.t`", "select *  from `a-b.d.t`"),
        ("SELECT a-b FROM t", "SELECT a - b FROM t"),
        ("SELECT abs(-1)", "SELECT ABS(-1)"),
    ] {
        assert!(layout_only_change(a, b), "{a} -> {b}");
        assert_eq!(
            verify_rewrite(a, b, None).status,
            VerificationStatus::Proven
        );
    }
}

#[test]
fn format_sql_is_proven_by_the_layout_check() {
    let result = apply_rule("format_sql", "select id from `p.d.t` where id > 1").unwrap();
    assert_ne!(result.sql, "select id from `p.d.t` where id > 1");
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    assert!(result
        .verification
        .checks
        .iter()
        .any(|c| c.kind == "independent_check" && c.outcome == "passed"));
}

#[test]
fn format_sql_verifies_sqlx_layout() {
    let source = "config { type: \"table\" }\nselect id from ${ref('items')}";
    let result = apply_rule("format_sql", source).unwrap();
    assert_ne!(result.sql, source);
    assert!(result.sql.starts_with("config { type: \"table\" }\nSELECT"));
    assert!(result.sql.ends_with("${ref('items')}"));
    assert!(result.diagnostics.is_empty());
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    assert!(result
        .verification
        .checks
        .iter()
        .any(|c| c.kind == "independent_check" && c.outcome == "passed"));
}

#[test]
fn sqlx_layout_check_refuses_changes_to_the_template_or_sql() {
    let source = concat!(
        "config { type: 'view' }\njs { const n = 1; }\n",
        "select a, ${value} as v /* keep */ from ${ref('src')} ${when(ok, 'WHERE a > 0')}\n",
        "input \"x\" { select 1 }",
    );
    let result = apply_rule("format_sql", source).unwrap();
    assert_ne!(source, result.sql, "{:?}", result.diagnostics);
    assert!(layout_only_change(source, &result.sql));
    assert!(result
        .verification
        .checks
        .iter()
        .any(|c| c.kind == "independent_check" && c.outcome == "passed"));
    // Passing a source layout check cannot certify the expansion of arbitrary JS.
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    for (old, new) in [
        ("'view'", "'table'"),
        ("n = 1", "n =  1"),
        ("\"x\"", "\"y\""),
        ("select a", "select b"),
        ("keep", "changed"),
        ("${value}", "${ value }"),
        ("${value}", "${value}, ${value}"),
        ("${value}", "__sqlx_token_000__"),
        ("${ref('src')}", "${ref('other')}"),
        ("${when", "WHERE ${when"),
        ("${when", "${ when"),
        ("${when(ok, 'WHERE a > 0')}", ""),
    ] {
        assert!(
            !layout_only_change(source, &source.replace(old, new)),
            "{old} -> {new}"
        );
    }
    assert!(!layout_only_change("select ${a},${b}", "SELECT ${b},${a}"));
    assert!(!layout_only_change("select ${a}", "SELECT ${a"));
}

#[test]
fn sqlx_keeps_jinja_guards_outside_of_javascript() {
    let sql = "select ${{value: 1}.value} as n from ${self()}";
    let result = apply_rule("format_sql", sql).unwrap();
    assert!(result.sql.starts_with("SELECT"), "{result:?}");
    assert!(result.diagnostics.is_empty());
    let again = apply_rule("format_sql", &result.sql).unwrap();
    assert_eq!(again.sql, result.sql);
    assert_eq!(again.changes, 0);
    let jinja = "config {}\nselect {{ value }} from ${self()}";
    let result = apply_rule("format_sql", jinja).unwrap();
    assert_eq!(result.sql, jinja);
    assert_eq!(result.diagnostics[0].code, "templated_sql_kept");
}

#[test]
fn format_sql_with_preferences_is_idempotent() {
    let rule = FormatSqlRule::new(FormatPreferences {
        comma_position: CommaPosition::Leading,
        ..FormatPreferences::default()
    });
    let sql = "select a, b, c from `p.d.t` where a > 1";
    let once = apply_rule_instance(&rule, sql);
    let twice = apply_rule_instance(&rule, &once.sql);
    assert_eq!(twice.sql, once.sql);
    assert_eq!(twice.changes, 0);
    assert_eq!(twice.verification.status, VerificationStatus::Unchanged);
}
