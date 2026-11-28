//! The cleanup rules: what each removes, what each must keep, and that every change is proven.

use kumosql_prover::{prove_equivalent, ProveOptions};
use kumosql_rewrite::{
    apply_rule, apply_rules, available_rules, simplify_predicate, VerificationStatus,
};
use kumosql_sql::ast::*;

const PROVEN: VerificationStatus = VerificationStatus::Proven;
const UNCHANGED: VerificationStatus = VerificationStatus::Unchanged;

/// Whitespace-insensitive text for assertions.
fn body(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn run(rule: &str, sql: &str) -> kumosql_rewrite::RewriteResult {
    apply_rule(rule, sql).expect("registered rule")
}

#[test]
fn cleanup_rules_are_registered() {
    let rules = available_rules();
    for name in [
        "remove_trivial_predicates",
        "remove_redundant_parentheses",
        "deduplicate_ctes",
        "remove_unused_ctes",
        "remove_redundant_distinct",
    ] {
        assert!(rules.iter().any(|r| r == name), "{name}");
    }
}

// --- remove_trivial_predicates -------------------------------------------

#[test]
fn trivial_predicates_are_removed_and_proven() {
    let cases = [
        (
            "SELECT id FROM `p.d.t` WHERE 1 = 1",
            "SELECT id FROM `p.d.t`",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE TRUE",
            "SELECT id FROM `p.d.t`",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE 1 = 1 AND id > 3",
            "SELECT id FROM `p.d.t` WHERE id > 3",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE id > 3 AND TRUE",
            "SELECT id FROM `p.d.t` WHERE id > 3",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE id > 3 OR FALSE",
            "SELECT id FROM `p.d.t` WHERE id > 3",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE 'a' = 'a' AND x",
            "SELECT id FROM `p.d.t` WHERE x",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE NOT (2 < 1) AND x",
            "SELECT id FROM `p.d.t` WHERE x",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE (TRUE) AND (x OR FALSE) AND 1.5 = 1.5",
            "SELECT id FROM `p.d.t` WHERE x",
        ),
        (
            "SELECT id, COUNT(*) AS c FROM `p.d.t` GROUP BY id HAVING 1 = 1",
            "SELECT id, COUNT(*) AS c FROM `p.d.t` GROUP BY id",
        ),
        (
            "SELECT a.id FROM `p.d.t` AS a JOIN `p.d.u` AS b ON a.id = b.id AND 1 = 1",
            "SELECT a.id FROM `p.d.t` AS a JOIN `p.d.u` AS b ON a.id = b.id",
        ),
    ];
    for (source, expected) in cases {
        let result = run("remove_trivial_predicates", source);
        assert_eq!(body(&result.sql), expected, "{source}");
        assert_eq!(
            result.verification.status, PROVEN,
            "{source}: {:?}",
            result.verification
        );
        assert!(result.success(), "{source}");
    }
}

#[test]
fn trivial_predicates_in_subqueries_and_ctes_are_removed() {
    let source = "WITH a AS (SELECT id FROM `p.d.t` WHERE 1 = 1)\n\
                  SELECT id FROM (SELECT id FROM a WHERE TRUE AND id > 0) AS s WHERE 1 = 1";
    let result = run("remove_trivial_predicates", source);
    assert!(!result.sql.contains("1 = 1"), "{}", result.sql);
    assert!(!result.sql.contains("TRUE"), "{}", result.sql);
    assert!(result.sql.contains("id > 0"));
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn non_trivial_or_unsafe_predicates_are_kept() {
    for source in [
        // annihilators would drop a predicate (and any error it raises)
        "SELECT id FROM `p.d.t` WHERE x AND FALSE",
        "SELECT id FROM `p.d.t` WHERE x OR TRUE",
        // x = x is NULL when x is NULL
        "SELECT id FROM `p.d.t` WHERE x = x",
        // NULL filters every row; it is not TRUE
        "SELECT id FROM `p.d.t` WHERE NULL",
        "SELECT id FROM `p.d.t` WHERE 1 = NULL",
        // HAVING without GROUP BY can make the query an aggregate
        "SELECT COUNT(*) AS c FROM `p.d.t` HAVING TRUE",
        // an inner join needs a condition
        "SELECT * FROM `p.d.t` AS a JOIN `p.d.u` AS b ON TRUE",
        // INT64 and FLOAT64 literals may be coerced; only exact cases fold
        "SELECT id FROM `p.d.t` WHERE x OR 9007199254740993 = 9007199254740992.0",
        "SELECT id FROM `p.d.t` WHERE x OR 1 = 1.0",
        // not a predicate position: rewriting could rename the output column
        "SELECT x AND TRUE FROM `p.d.t`",
    ] {
        let result = run("remove_trivial_predicates", source);
        assert_eq!(result.sql, source);
        assert_eq!(result.verification.status, UNCHANGED, "{source}");
    }
}

#[test]
fn false_literal_comparison_is_folded_but_kept() {
    let result = run(
        "remove_trivial_predicates",
        "SELECT id FROM `p.d.t` WHERE 1 = 2 OR x",
    );
    assert_eq!(body(&result.sql), "SELECT id FROM `p.d.t` WHERE x");
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn dml_predicates_are_left_unchanged() {
    for source in [
        "DELETE FROM `p.d.t` WHERE 1 = 1",
        "UPDATE target_table SET value = 2 WHERE TRUE",
        "UPDATE target_table SET value = 2 WHERE TRUE AND active",
        "DELETE FROM target_table WHERE TRUE",
        "DELETE FROM target_table WHERE active AND TRUE",
        "MERGE INTO target_table AS target USING source_table AS source \
         ON target.id = source.id AND TRUE \
         WHEN MATCHED AND source.active AND TRUE \
         THEN UPDATE SET value = source.value",
    ] {
        let result = run("remove_trivial_predicates", source);
        assert_eq!(result.sql, source);
        assert_eq!(result.changes, 0);
        assert_eq!(result.verification.status, UNCHANGED, "{source}");
        assert!(result.success());
    }
}

#[test]
fn comments_survive_rewrites() {
    for (source, comment) in [
        (
            "SELECT id FROM `p.d.t` /* explains source */ WHERE 1 = 1",
            "/* explains source */",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE 1 = 1 -- explains filter",
            "-- explains filter",
        ),
        (
            "SELECT id\nFROM `p.d.t`\n-- why\nWHERE 1 = 1 AND id > 2",
            "-- why",
        ),
    ] {
        let result = run("remove_trivial_predicates", source);
        assert!(result.sql.contains(comment), "{source} -> {}", result.sql);
        assert_eq!(result.verification.status, PROVEN, "{source}");
        assert!(result.changes > 0);
    }
}

#[test]
fn layout_outside_the_change_is_kept_byte_for_byte() {
    let source = "SELECT\n    id,\n    name\nFROM `p.d.t`\nWHERE 1 = 1 AND id > 2\nORDER BY id\n";
    let result = run("remove_trivial_predicates", source);
    assert_eq!(
        result.sql,
        "SELECT\n    id,\n    name\nFROM `p.d.t`\nWHERE id > 2\nORDER BY id\n"
    );
}

#[test]
fn comment_markers_inside_literals_are_not_restored_as_comments() {
    let source = "SELECT '-- not a comment /* still text */' AS note FROM `p.d.t` WHERE 1 = 1";
    let result = run("remove_trivial_predicates", source);
    assert!(result.sql.contains("-- not a comment /* still text */"));
    assert_eq!(result.sql.matches("/* still text */").count(), 1);
}

// --- remove_redundant_parentheses ---------------------------------------

#[test]
fn redundant_parentheses_are_removed_and_proven() {
    let cases = [
        (
            "SELECT id FROM `p.d.t` WHERE ((a = 1)) AND (b = 2) AND (e AND f)",
            "SELECT id FROM `p.d.t` WHERE a = 1 AND b = 2 AND e AND f",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE (a OR b)",
            "SELECT id FROM `p.d.t` WHERE a OR b",
        ),
        (
            "SELECT (a + 1) AS x, (COALESCE(a, 1)) AS y FROM `p.d.t` WHERE (NOT a) OR (b IS NULL)",
            "SELECT a + 1 AS x, COALESCE(a, 1) AS y FROM `p.d.t` WHERE NOT a OR b IS NULL",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE (a) > ((1))",
            "SELECT id FROM `p.d.t` WHERE a > 1",
        ),
        (
            "SELECT id FROM `p.d.t` WHERE a AND (b AND (c AND d))",
            "SELECT id FROM `p.d.t` WHERE a AND b AND c AND d",
        ),
    ];
    for (source, expected) in cases {
        let result = run("remove_redundant_parentheses", source);
        assert_eq!(
            body(&result.sql),
            expected,
            "{source}: {:?}",
            result.diagnostics
        );
        assert_eq!(result.verification.status, PROVEN, "{source}");
    }
}

#[test]
fn meaningful_parentheses_are_kept() {
    for source in [
        "SELECT id FROM `p.d.t` WHERE (a OR b) AND c",
        "SELECT (1 + 2) * 3 AS x FROM `p.d.t`",
        "SELECT a - (b - c) AS x FROM `p.d.t`",
        // BigQuery names an unaliased projection after its expression
        "SELECT (a) FROM `p.d.t`",
        "SELECT (a).b AS c FROM `p.d.t`",
        "SELECT (x IN UNNEST(arr)) = y AS z FROM `p.d.t`",
        // kept for readability even though AND binds tighter
        "SELECT id FROM `p.d.t` WHERE (a AND b) OR c",
    ] {
        let result = run("remove_redundant_parentheses", source);
        assert_eq!(result.sql, source);
        assert!(result.success(), "{source}: {:?}", result.diagnostics);
    }
}

// --- deduplicate_ctes ----------------------------------------------------

#[test]
fn duplicate_ctes_are_merged_and_proven() {
    let source = "WITH a AS (SELECT id FROM `p.d.t`),\n\
                  b AS (SELECT id FROM `p.d.t`),\n\
                  c AS (SELECT id FROM a),\n\
                  d AS (SELECT id FROM b)\n\
                  SELECT c.id FROM c JOIN d ON c.id = d.id";
    let result = run("deduplicate_ctes", source);
    assert_eq!(result.changes, 1, "{}", result.sql);
    assert!(!result.sql.contains("b AS ("));
    assert!(result.sql.contains("FROM a AS b"), "{}", result.sql);
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn merging_cascades_to_ctes_that_become_identical() {
    let source = "WITH a AS (SELECT id FROM `p.d.t`),\n\
                  b AS (SELECT id FROM `p.d.t`),\n\
                  c AS (SELECT x.id FROM a AS x),\n\
                  d AS (SELECT x.id FROM b AS x)\n\
                  SELECT c1.id FROM c AS c1 JOIN d ON c1.id = d.id";
    let result = run("deduplicate_ctes", source);
    assert_eq!(result.changes, 2, "{}", result.sql);
    assert!(!result.sql.contains("b AS ("));
    assert!(!result.sql.contains("d AS ("));
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn ctes_that_must_not_be_merged_are_kept() {
    for source in [
        "WITH a AS (SELECT RAND() AS r), b AS (SELECT RAND() AS r) SELECT * FROM a CROSS JOIN b",
        "WITH a AS (SELECT id FROM `p.d.t` LIMIT 1), b AS (SELECT id FROM `p.d.t` LIMIT 1) \
         SELECT * FROM a CROSS JOIN b",
        "WITH a AS (SELECT id FROM `p.d.t`), b AS (SELECT id FROM `p.d.u`) SELECT * FROM a AS x CROSS JOIN b",
        // `FROM a CROSS JOIN a AS b` could read as a correlated path
        "WITH a AS (SELECT id FROM `p.d.t`), b AS (SELECT id FROM `p.d.t`) SELECT * FROM a CROSS JOIN b",
        // a reference that differs only in case makes resolution unclear
        "WITH a AS (SELECT id FROM `p.d.t`), b AS (SELECT id FROM `p.d.t`) SELECT * FROM A AS x CROSS JOIN b",
    ] {
        assert_eq!(run("deduplicate_ctes", source).sql, source);
    }
}

// --- remove_unused_ctes --------------------------------------------------

#[test]
fn unused_ctes_are_removed_transitively_and_proven() {
    let source = "WITH a AS (SELECT 1 AS x),\nb AS (SELECT x FROM a),\nc AS (SELECT 2 AS y)\nSELECT y FROM c";
    let result = run("remove_unused_ctes", source);
    assert_eq!(result.changes, 2);
    assert_eq!(
        body(&result.sql),
        "WITH c AS (SELECT 2 AS y) SELECT y FROM c"
    );
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn with_clause_is_dropped_when_every_cte_is_unused() {
    let result = run(
        "remove_unused_ctes",
        "WITH a AS (SELECT 1 AS x) SELECT 1 AS z",
    );
    assert_eq!(body(&result.sql), "SELECT 1 AS z");
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn used_ctes_and_case_mismatches_are_kept() {
    for source in [
        "WITH a AS (SELECT 1 AS x) SELECT x FROM a",
        "WITH a AS (SELECT 1 AS x) SELECT (SELECT MAX(x) FROM a) AS m",
        "WITH a AS (SELECT 1 AS x) SELECT x FROM A",
        // a table passed to a function by bare name
        "WITH cte AS (SELECT 1 AS l) SELECT * FROM HISTOGRAM_VALUES(cte, l)",
    ] {
        assert_eq!(run("remove_unused_ctes", source).sql, source);
    }
}

// --- remove_redundant_distinct --------------------------------------------

#[test]
fn redundant_distinct_is_removed_and_proven() {
    let result = run(
        "remove_redundant_distinct",
        "SELECT DISTINCT a, b, COUNT(*) AS n FROM `p.d.t` GROUP BY a, b",
    );
    assert_eq!(
        body(&result.sql),
        "SELECT a, b, COUNT(*) AS n FROM `p.d.t` GROUP BY a, b"
    );
    assert_eq!(result.verification.status, PROVEN);
}

#[test]
fn needed_distinct_is_kept() {
    for source in [
        "SELECT DISTINCT a FROM `p.d.t` GROUP BY a, b",
        "SELECT DISTINCT a + 1 AS a FROM `p.d.t` GROUP BY a",
        "SELECT DISTINCT a, b FROM `p.d.t` GROUP BY ROLLUP (a, b)",
        "SELECT DISTINCT a FROM `p.d.t`",
        "SELECT DISTINCT b AS a, a AS b FROM `p.d.t` GROUP BY a, b",
    ] {
        let result = run("remove_redundant_distinct", source);
        assert_eq!(result.sql, source, "{source}");
    }
}

// --- rules together -------------------------------------------------------

#[test]
fn cleanup_pipeline_on_a_messy_query() {
    let source = "WITH unused AS (SELECT 1 AS z),\n\
a AS (SELECT id, amount FROM `p.d.orders` WHERE 1 = 1),\n\
b AS (SELECT id, amount FROM `p.d.orders` WHERE 1 = 1)\n\
SELECT a.id, b.amount\n\
FROM a JOIN (SELECT * FROM b WHERE (amount > 0) AND TRUE) AS bb ON ((a.id = bb.id))\n\
JOIN b ON a.id = b.id\n\
WHERE 1 = 1";
    let result = apply_rules(
        &[
            "lift_subqueries",
            "remove_trivial_predicates",
            "remove_redundant_parentheses",
            "deduplicate_ctes",
            "remove_unused_ctes",
        ],
        source,
    )
    .unwrap();
    assert!(!result.sql.contains("1 = 1"), "{}", result.sql);
    assert!(!result.sql.contains("TRUE"), "{}", result.sql);
    assert!(!result.sql.contains("unused"), "{}", result.sql);
    assert!(result.verification.trusted(), "{:?}", result.verification);
    for step in &result.steps {
        assert!(
            step.verification.trusted(),
            "{}: {:?}",
            step.rule,
            step.verification.details
        );
    }
}

// --- the prover must still refuse wrong rewrites ------------------------

#[test]
fn prover_rejects_unsound_cleanups() {
    for (left, right) in [
        (
            "SELECT id FROM t WHERE x AND FALSE",
            "SELECT id FROM t WHERE x",
        ),
        ("SELECT id FROM t WHERE NULL", "SELECT id FROM t"),
        ("SELECT id FROM t WHERE 1 = 2", "SELECT id FROM t"),
        ("SELECT id FROM t WHERE x = x", "SELECT id FROM t"),
        ("SELECT id FROM t WHERE 1 = 1 AND y", "SELECT id FROM t"),
        (
            "SELECT id FROM t WHERE (a OR b) AND c",
            "SELECT id FROM t WHERE a OR b AND c",
        ),
        (
            "SELECT id FROM t WHERE a OR (b AND c)",
            "SELECT id FROM t WHERE (a OR b) AND c",
        ),
        ("SELECT (1 + 2) * 3 AS x", "SELECT 1 + 2 * 3 AS x"),
        (
            "SELECT a - (b - c) AS x FROM t",
            "SELECT a - b - c AS x FROM t",
        ),
        (
            "SELECT id FROM t WHERE x OR 1 = 1.0",
            "SELECT id FROM t WHERE x",
        ),
        (
            "WITH a AS (SELECT 1 AS x), b AS (SELECT 2 AS x) SELECT * FROM a CROSS JOIN b",
            "WITH a AS (SELECT 1 AS x) SELECT * FROM a CROSS JOIN a AS b",
        ),
        (
            "WITH a AS (SELECT 1 AS x) SELECT x FROM a",
            "SELECT x FROM a",
        ),
    ] {
        assert!(
            !prove_equivalent(left, right, &ProveOptions::default()).proven(),
            "{left} vs {right}"
        );
    }
}

#[test]
fn prover_accepts_sound_cleanups() {
    for (left, right) in [
        ("SELECT id FROM t WHERE 1 = 1", "SELECT id FROM t"),
        (
            "SELECT id FROM t WHERE a AND (b AND c)",
            "SELECT id FROM t WHERE (a AND b) AND c",
        ),
        ("SELECT id FROM t WHERE ((a))", "SELECT id FROM t WHERE a"),
        ("SELECT (a) AS a FROM t", "SELECT a AS a FROM t"),
        (
            "WITH a AS (SELECT 1 AS x), b AS (SELECT 1 AS x) SELECT * FROM a AS a1 CROSS JOIN b",
            "WITH a AS (SELECT 1 AS x) SELECT * FROM a AS a1 CROSS JOIN a AS b",
        ),
        ("WITH a AS (SELECT 1 AS x) SELECT 2 AS y", "SELECT 2 AS y"),
    ] {
        let result = prove_equivalent(left, right, &ProveOptions::default());
        assert!(result.proven(), "{left} vs {right}: {}", result.reason);
    }
}

// --- three-valued logic ---------------------------------------------------

/// A predicate evaluated in SQL three-valued logic (`None` is NULL).
fn eval3(expr: &Expr, env: &[(char, Option<bool>)]) -> Option<bool> {
    match expr {
        Expr::Nested(inner) => eval3(inner, env),
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        Expr::Literal(Literal::Null) => None,
        Expr::Identifier(i) => {
            let c = i.value.chars().next().unwrap();
            env.iter().find(|(n, _)| *n == c).unwrap().1
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => eval3(expr, env).map(|v| !v),
        Expr::BinaryOp { left, op, right } => {
            let lit = |e: &Expr| match e {
                Expr::Literal(Literal::Int(t)) => t.parse::<i64>().unwrap(),
                _ => panic!("unexpected operand"),
            };
            match op {
                BinaryOperator::And => {
                    let (a, b) = (eval3(left, env), eval3(right, env));
                    if a == Some(false) || b == Some(false) {
                        Some(false)
                    } else if a.is_none() || b.is_none() {
                        None
                    } else {
                        Some(true)
                    }
                }
                BinaryOperator::Or => {
                    let (a, b) = (eval3(left, env), eval3(right, env));
                    if a == Some(true) || b == Some(true) {
                        Some(true)
                    } else if a.is_none() || b.is_none() {
                        None
                    } else {
                        Some(false)
                    }
                }
                BinaryOperator::Eq => Some(lit(left) == lit(right)),
                BinaryOperator::NotEq => Some(lit(left) != lit(right)),
                BinaryOperator::Lt => Some(lit(left) < lit(right)),
                BinaryOperator::Gt => Some(lit(left) > lit(right)),
                other => panic!("unexpected operator {other:?}"),
            }
        }
        other => panic!("unexpected node {other:?}"),
    }
}

/// A small deterministic generator (xorshift), so the test needs no random crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const LEAVES: [&str; 10] = [
    "p", "q", "r", "TRUE", "FALSE", "NULL", "1 = 1", "1 = 2", "2 > 1", "1 <> 1",
];

fn random_predicate(rng: &mut Rng, depth: u32) -> String {
    if depth == 0 || rng.below(4) == 0 {
        return LEAVES[rng.below(LEAVES.len() as u64) as usize].to_string();
    }
    match rng.below(4) {
        0 => format!("NOT ({})", random_predicate(rng, depth - 1)),
        1 => format!("({})", random_predicate(rng, depth - 1)),
        2 => format!(
            "({}) AND ({})",
            random_predicate(rng, depth - 1),
            random_predicate(rng, depth - 1)
        ),
        _ => format!(
            "({}) OR ({})",
            random_predicate(rng, depth - 1),
            random_predicate(rng, depth - 1)
        ),
    }
}

#[test]
fn predicate_simplification_preserves_three_valued_logic() {
    let mut rng = Rng(20_260_929);
    let values = [Some(true), Some(false), None];
    let mut envs = Vec::new();
    for p in values {
        for q in values {
            for r in values {
                envs.push([('p', p), ('q', q), ('r', r)]);
            }
        }
    }
    for _ in 0..400 {
        let text = random_predicate(&mut rng, 4);
        let original = kumosql_sql::parse_expr(&text).unwrap();
        let (simplified, _) = simplify_predicate(original.clone());
        for env in &envs {
            assert_eq!(
                eval3(&simplified, env),
                eval3(&original, env),
                "{text} -> {}",
                kumosql_sql::expr_to_sql(&simplified)
            );
        }
    }
}

// --- SQLX, templates and other inputs -------------------------------------

#[test]
fn sqlx_blocks_and_interpolations_are_kept() {
    let source =
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")} WHERE 1 = 1 AND (id > 0)";
    let result = apply_rules(
        &["remove_trivial_predicates", "remove_redundant_parentheses"],
        source,
    )
    .unwrap();
    assert!(
        result.sql.starts_with("config { type: \"table\" }"),
        "{}",
        result.sql
    );
    assert!(result.sql.contains("${ref(\"orders\")}"));
    assert!(!result.sql.contains("1 = 1"));
    assert_eq!(
        result.verification.status, PROVEN,
        "{:?}",
        result.verification
    );
}

#[test]
fn sqlx_statement_with_a_dynamic_expression_is_kept() {
    let source = "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")} WHERE 1 = 1 ${when(incremental(), \"AND x > 1\")}";
    let result = apply_rule("remove_trivial_predicates", source).unwrap();
    assert_eq!(result.sql, source);
    assert!(result
        .diagnostics
        .iter()
        .any(|d| d.code == "sqlx_expression_kept"));
}

#[test]
fn templated_sql_is_left_as_written() {
    let source = "WITH unused AS (SELECT 1) SELECT * FROM (SELECT id, {{ 'm' }} AS m FROM {{ ref('b') }}) AS b";
    for rule in [
        "remove_unused_ctes",
        "lift_subqueries",
        "inline_single_use_ctes",
    ] {
        let result = apply_rule(rule, source).unwrap();
        assert_eq!(result.sql, source, "{rule}");
        assert_eq!(result.verification.status, UNCHANGED, "{rule}");
        let codes: Vec<&str> = result.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(codes, ["templated_sql_kept"], "{rule}");
    }
    assert!(!kumosql_rewrite::has_template_tags(
        "SELECT '{{ x }}' FROM `{{ p }}.d.t` -- {{ y }}\n/* {% z %} */"
    ));
    assert!(kumosql_rewrite::has_template_tags("SELECT {# note #} 1"));
}

#[test]
fn pipe_syntax_is_left_as_written() {
    let source = "FROM `p.d.t` |> WHERE 1 = 1 AND x > 1 |> SELECT x";
    let result = apply_rule("remove_trivial_predicates", source).unwrap();
    assert_eq!(result.sql, source);
    assert!(result
        .diagnostics
        .iter()
        .any(|d| d.code == "pipe_syntax_kept"));
}

#[test]
fn statements_in_a_script_are_rewritten_in_place() {
    let source = "DECLARE n INT64 DEFAULT 1;\nIF n > 0 THEN\n  SELECT id FROM `p.d.t` WHERE 1 = 1 AND id > n;\nEND IF;\n";
    let result = apply_rule("remove_trivial_predicates", source).unwrap();
    assert!(
        result.sql.contains("DECLARE n INT64 DEFAULT 1;"),
        "{}",
        result.sql
    );
    assert!(result.sql.contains("IF n > 0 THEN"), "{}", result.sql);
    assert!(!result.sql.contains("1 = 1"), "{}", result.sql);
    assert!(result.changes > 0);
    assert_eq!(
        result.sql,
        "DECLARE n INT64 DEFAULT 1;\nIF n > 0 THEN\n  SELECT id FROM `p.d.t` WHERE id > n;\nEND IF;\n"
    );
    assert_eq!(
        result.verification.status, PROVEN,
        "{:?}",
        result.verification
    );
}

#[test]
fn unparseable_sql_fails_without_changing_the_text() {
    let result = apply_rule("remove_trivial_predicates", "SELECT FROM WHERE (").unwrap();
    assert_eq!(result.sql, "SELECT FROM WHERE (");
    assert!(!result.rule_success);
    assert_eq!(result.verification.status, VerificationStatus::Failed);
}
