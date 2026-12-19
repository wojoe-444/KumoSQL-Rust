//! Soundness tests: pairs that must be proven, pairs that must never be proven, and a
//! cross-check of every proof against the bounded evaluator.

use kumosql_prover::search::{find_counterexample, Comparison, SearchConfig};
use kumosql_prover::{
    lift_subqueries, prove_equivalent, prove_statements, EquivalenceStatus, ProveOptions,
    ProverSchema, TableSchema,
};

fn opts() -> ProveOptions {
    ProveOptions::default()
}

fn assert_proven(a: &str, b: &str) {
    let r = prove_equivalent(a, b, &opts());
    assert_eq!(
        r.status,
        EquivalenceStatus::Proven,
        "expected a proof\n  {a}\n  {b}\n{r:#?}"
    );
    // proofs list what they rest on
    assert!(!r.assumptions.is_empty(), "{r:?}");
    let back = prove_equivalent(b, a, &opts());
    assert_eq!(
        back.status,
        EquivalenceStatus::Proven,
        "symmetric\n  {b}\n  {a}\n{back:#?}"
    );
}

fn assert_not_equivalent(a: &str, b: &str) {
    let r = prove_equivalent(a, b, &opts());
    assert_eq!(
        r.status,
        EquivalenceStatus::NotEquivalent,
        "expected a refutation\n  {a}\n  {b}\n{r:#?}"
    );
    let back = prove_equivalent(b, a, &opts());
    assert_ne!(
        back.status,
        EquivalenceStatus::Proven,
        "\n  {b}\n  {a}\n{back:#?}"
    );
}

fn assert_never_proven(a: &str, b: &str) {
    // identical text is proven by the identity rule; this exercises the prover proper
    let respelled = format!("{b} ");
    let b = if a == b { respelled.as_str() } else { b };
    for (x, y) in [(a, b), (b, a)] {
        let r = prove_equivalent(x, y, &opts());
        assert_ne!(
            r.status,
            EquivalenceStatus::Proven,
            "must not be proven\n  {x}\n  {y}\n{r:#?}"
        );
    }
}

// ------------------------------------------------------------------ proofs

#[test]
fn commutativity() {
    assert_proven(
        "SELECT a FROM t WHERE a = 1 AND b = 2",
        "SELECT a FROM t WHERE b = 2 AND a = 1",
    );
    assert_proven(
        "SELECT a FROM t WHERE a = 1 OR b = 2",
        "SELECT a FROM t WHERE (b = 2) OR (a = 1)",
    );
    assert_proven(
        "SELECT x.a, y.b FROM x JOIN y ON x.k = y.k",
        "SELECT x.a, y.b FROM y JOIN x ON y.k = x.k",
    );
    assert_proven(
        "SELECT x.a, y.b, z.c FROM x JOIN y ON x.k = y.k JOIN z ON y.j = z.j",
        "SELECT x.a, y.b, z.c FROM z JOIN (y JOIN x ON x.k = y.k) ON z.j = y.j",
    );
    assert_proven("SELECT a FROM t WHERE 5 < a", "SELECT a FROM t WHERE a > 5");
}

#[test]
fn de_morgan_and_negation() {
    assert_proven(
        "SELECT a FROM t WHERE NOT (a = 1 OR b = 2)",
        "SELECT a FROM t WHERE a <> 1 AND b != 2",
    );
    assert_proven(
        "SELECT a FROM t WHERE NOT (a = 1 AND b = 2)",
        "SELECT a FROM t WHERE a != 1 OR b <> 2",
    );
    assert_proven(
        "SELECT a FROM t WHERE NOT NOT a = 1",
        "SELECT a FROM t WHERE a = 1",
    );
    assert_proven(
        "SELECT a FROM t WHERE NOT (a IS NULL)",
        "SELECT a FROM t WHERE a IS NOT NULL",
    );
    assert_proven(
        "SELECT a FROM t WHERE NOT (a IN (1, 2))",
        "SELECT a FROM t WHERE a NOT IN (2, 1)",
    );
}

#[test]
fn sugar_rewrites() {
    assert_proven(
        "SELECT IF(a > 1, 'big', 'small') AS size FROM t",
        "SELECT CASE WHEN a > 1 THEN 'big' ELSE 'small' END AS size FROM t",
    );
    assert_proven(
        "SELECT a FROM t WHERE a BETWEEN 1 AND 10",
        "SELECT a FROM t WHERE a >= 1 AND a <= 10",
    );
    assert_proven(
        "SELECT IFNULL(a, 0) AS a FROM t",
        "SELECT COALESCE(a, 0) AS a FROM t",
    );
    assert_proven(
        "SELECT CASE status WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS code FROM t",
        "SELECT CASE WHEN status = 'a' THEN 1 WHEN status = 'b' THEN 2 ELSE NULL END AS code FROM t",
    );
    assert_proven(
        "SELECT a FROM t WHERE a IN (7)",
        "SELECT a FROM t WHERE a = 7",
    );
    assert_proven(
        "SELECT a FROM t WHERE a IN (3, 1, 2, 1)",
        "SELECT a FROM t WHERE a IN (1, 2, 3)",
    );
    assert_proven("SELECT COUNT(1) AS n FROM t", "SELECT COUNT(*) AS n FROM t");
    assert_proven("SELECT COALESCE(a, a) AS a FROM t", "SELECT a FROM t");
    assert_proven("SELECT a FROM t WHERE TRUE", "SELECT a FROM t");
    assert_proven(
        "SELECT a FROM t WHERE a = 1 AND TRUE",
        "SELECT a FROM t WHERE a = 1 OR FALSE",
    );
    assert_proven("SELECT a * (2 + 3) AS v FROM t", "SELECT a * 5 AS v FROM t");
    assert_proven(
        "SELECT upper(name) AS n FROM t",
        "SELECT UPPER(name) AS n FROM t",
    );
    assert_proven(
        "SELECT ((a)) FROM t WHERE ((a > 1))",
        "SELECT a FROM t WHERE a > 1",
    );
    assert_proven("SELECT a FROM t ORDER BY a", "SELECT a FROM t");
}

#[test]
fn ctes_subqueries_and_lifting() {
    assert_proven(
        "WITH c AS (SELECT a, b FROM t WHERE b > 1) SELECT a FROM c WHERE a < 5",
        "SELECT a FROM t WHERE a < 5 AND b > 1",
    );
    assert_proven(
        "WITH c AS (SELECT a FROM t), unused AS (SELECT 1 AS z) SELECT a FROM c",
        "SELECT a FROM t",
    );
    assert_proven(
        "SELECT s.a FROM (SELECT a FROM t WHERE a > 0) AS s JOIN u ON u.a = s.a",
        "WITH s AS (SELECT a FROM t WHERE a > 0) SELECT s.a FROM s JOIN u ON u.a = s.a",
    );
    let original = "SELECT o.id, c.name FROM (SELECT id, customer_id FROM orders WHERE amount > 10) AS o JOIN (SELECT id, name FROM customers) AS c ON o.customer_id = c.id";
    let lifted = lift_subqueries(original);
    assert!(lifted.success(), "{lifted:?}");
    assert!(lifted.sql.contains("WITH"));
    assert_proven(original, &lifted.sql);
}

#[test]
fn joins() {
    assert_proven(
        "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE b.y = 1",
        "SELECT a.x FROM a INNER JOIN b ON a.k = b.k WHERE b.y = 1",
    );
    assert_proven(
        "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE b.y > 0 AND a.x < 3",
        "SELECT a.x FROM b JOIN a ON b.k = a.k WHERE a.x < 3 AND b.y > 0",
    );
    assert_proven(
        "SELECT a.x FROM a JOIN b USING (k)",
        "SELECT a.x FROM a JOIN b ON a.k = b.k",
    );
    assert_proven(
        "SELECT a.x FROM a JOIN b ON a.k = b.k WHERE b.y = 2",
        "SELECT a.x FROM a JOIN b ON a.k = b.k AND b.y = 2",
    );
    assert_proven("SELECT a.x FROM a CROSS JOIN b", "SELECT a.x FROM a, b");
}

#[test]
fn grouping_distinct_and_sets() {
    assert_proven(
        "SELECT DISTINCT a, b FROM t",
        "SELECT a, b FROM t GROUP BY a, b",
    );
    assert_proven(
        "SELECT a, COUNT(*) AS n FROM t GROUP BY 1",
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a",
    );
    assert_proven(
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a HAVING n > 1",
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a HAVING COUNT(*) > 1",
    );
    assert_proven(
        "SELECT a FROM t UNION ALL SELECT a FROM u",
        "SELECT a FROM u UNION ALL SELECT a FROM t",
    );
    assert_proven(
        "(SELECT a FROM t UNION ALL SELECT a FROM u) UNION ALL SELECT a FROM v",
        "SELECT a FROM v UNION ALL (SELECT a FROM u UNION ALL SELECT a FROM t)",
    );
    assert_proven(
        "SELECT a FROM t UNION DISTINCT SELECT a FROM u",
        "SELECT a FROM u UNION DISTINCT SELECT a FROM t",
    );
    assert_proven(
        "SELECT a FROM t INTERSECT DISTINCT SELECT a FROM u",
        "SELECT a FROM u INTERSECT DISTINCT SELECT a FROM t",
    );
    assert_proven(
        "SELECT a FROM t UNION DISTINCT SELECT a FROM t",
        "SELECT DISTINCT a FROM t",
    );
    assert_proven(
        "SELECT DISTINCT a, SUM(b) AS s FROM t GROUP BY a",
        "SELECT a, SUM(b) AS s FROM t GROUP BY a",
    );
}

#[test]
fn predicate_solver_proofs() {
    assert_proven(
        "SELECT a FROM t WHERE a > 1 AND a > 2",
        "SELECT a FROM t WHERE a > 2",
    );
    assert_proven(
        "SELECT a FROM t WHERE a IS NOT NULL AND a = 1",
        "SELECT a FROM t WHERE a = 1",
    );
    assert_proven(
        "SELECT a FROM t WHERE a = 1 OR a = 2",
        "SELECT a FROM t WHERE a IN (1, 2)",
    );
    assert_proven(
        "SELECT a FROM t WHERE (a > 1 AND b = 1) OR (a > 1 AND b = 2)",
        "SELECT a FROM t WHERE a > 1 AND (b = 1 OR b = 2)",
    );
    assert_proven(
        "SELECT a FROM t WHERE a < 5 AND a > 10",
        "SELECT a FROM t WHERE FALSE",
    );
    assert_proven(
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a HAVING COUNT(*) > 1 AND COUNT(*) > 0",
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a HAVING COUNT(*) > 1",
    );
}

#[test]
fn declared_facts() {
    let schema = ProverSchema::new()
        .with_table(
            "shop.orders",
            TableSchema::new(["id", "customer_id", "amount"])
                .with_types([
                    ("id", "INT64"),
                    ("customer_id", "INT64"),
                    ("amount", "FLOAT64"),
                ])
                .with_not_null(["id", "customer_id"])
                .with_unique_key(["id"])
                .with_foreign_key(["customer_id"], "shop.customers", ["id"]),
        )
        .with_table(
            "shop.customers",
            TableSchema::new(["id", "name"])
                .with_types([("id", "INT64")])
                .with_not_null(["id"])
                .with_unique_key(["id"]),
        );
    let o = ProveOptions::default().with_schema(schema);
    let check = |a: &str, b: &str| {
        let r = prove_equivalent(a, b, &o);
        assert_eq!(
            r.status,
            EquivalenceStatus::Proven,
            "\n  {a}\n  {b}\n{r:#?}"
        );
        assert!(
            r.assumptions.iter().any(|x| x.contains("declared")),
            "{:?}",
            r.assumptions
        );
        assert!(
            r.assumptions
                .iter()
                .any(|x| x.contains("BigQuery does not enforce")),
            "{:?}",
            r.assumptions
        );
    };
    check(
        "SELECT COUNT(customer_id) AS n FROM shop.orders",
        "SELECT COUNT(*) AS n FROM shop.orders",
    );
    check(
        "SELECT o.id FROM shop.orders o JOIN shop.customers c ON o.customer_id = c.id",
        "SELECT id FROM shop.orders",
    );
    check(
        "SELECT o.id, o.amount FROM shop.orders o LEFT JOIN shop.customers c ON c.id = o.customer_id",
        "SELECT id, amount FROM shop.orders",
    );
    check(
        "SELECT DISTINCT id, amount FROM shop.orders",
        "SELECT id, amount FROM shop.orders",
    );
    check(
        "SELECT id FROM shop.orders WHERE customer_id IS NOT NULL",
        "SELECT id FROM shop.orders",
    );
    check(
        "SELECT id FROM shop.orders WHERE id > 5",
        "SELECT id FROM shop.orders WHERE id >= 6",
    );
    check(
        "SELECT o.id, c.name FROM shop.orders o LEFT JOIN shop.customers c ON o.customer_id = c.id",
        "SELECT o.id, c.name FROM shop.orders o JOIN shop.customers c ON o.customer_id = c.id",
    );
}

#[test]
fn routine_names_keep_their_case_in_queries_and_scripts() {
    for (a, b) in [
        ("SELECT d.f(1) AS x", "SELECT d.F(1) AS x"),
        ("SELECT f(1) AS x", "SELECT F(1) AS x"),
        ("SELECT `d.f`(1)", "SELECT `d.F`(1)"),
    ] {
        for prove in [prove_equivalent, prove_statements] {
            assert!(!prove(a, b, &opts()).proven(), "{a} -> {b}");
        }
    }
    for (definitions, a, b) in [
        (
            "CREATE TEMP FUNCTION f(x INT64) AS (x); CREATE TEMP FUNCTION F(x INT64) AS (x+1);",
            "SELECT f(1)",
            "SELECT F(1)",
        ),
        (
            "CREATE TEMP FUNCTION abs(x INT64) AS (x);",
            "SELECT abs(-1)",
            "SELECT ABS(-1)",
        ),
    ] {
        let left = format!("{definitions} {a}");
        let right = format!("{definitions} {b}");
        for (a, b) in [(&left, &right), (&right, &left)] {
            let result = prove_statements(a, b, &opts());
            assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
        }
        assert!(prove_statements(&left, &left, &opts()).proven());
    }
    assert!(prove_statements("SELECT abs(-1)", "SELECT ABS(-1)", &opts()).proven());
    // A definition nested in a block or a branch shadows the built-in all the same.
    for definition in [
        "BEGIN CREATE TEMP FUNCTION abs(x INT64) AS (x); END;",
        "IF TRUE THEN CREATE TEMP FUNCTION abs(x INT64) AS (x); END IF;",
    ] {
        let left = format!("{definition} SELECT abs(-1)");
        let right = format!("{definition} SELECT ABS(-1)");
        let result = prove_statements(&left, &right, &opts());
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
    }
}

#[test]
fn statements_and_scripts() {
    let r = prove_statements(
        "CREATE OR REPLACE VIEW d.v AS SELECT a FROM t WHERE NOT (a = 1 OR a = 2)",
        "CREATE OR REPLACE VIEW d.v AS SELECT a FROM t WHERE a NOT IN (1, 2)",
        &opts(),
    );
    assert!(r.proven(), "{r:#?}");
    let r = prove_statements(
        "INSERT INTO d.x (a) SELECT a FROM t WHERE a > 1 AND a > 0",
        "INSERT INTO d.x (a) SELECT a FROM t WHERE a > 1",
        &opts(),
    );
    assert!(r.proven(), "{r:#?}");
    let r = prove_statements(
        "INSERT INTO d.x (a) SELECT a FROM t",
        "INSERT INTO d.y (a) SELECT a FROM t",
        &opts(),
    );
    assert!(!r.proven());
}

#[test]
fn dynamic_sqlx_can_comment_out_a_filter() {
    let filtered = "SELECT 7 AS n FROM ${'(SELECT 1) --'}\n WHERE FALSE";
    let unfiltered = "SELECT 7 AS n FROM ${'(SELECT 1) --'} WHERE FALSE";
    let render = |sql: &str| sql.replace("${'(SELECT 1) --'}", "(SELECT 1) --");
    for prove in [prove_equivalent, prove_statements] {
        for (left, right) in [(filtered, unfiltered), (unfiltered, filtered)] {
            let rendered = prove(&render(left), &render(right), &opts());
            assert_eq!(
                rendered.status,
                EquivalenceStatus::NotEquivalent,
                "{rendered:#?}"
            );

            let same = prove(left, left, &opts());
            assert!(same.proven(), "{same:#?}");
            assert!(same.assumptions.iter().any(|a| a.contains("Dataform")));

            let changed = prove(left, right, &opts());
            assert_eq!(changed.status, EquivalenceStatus::Unknown, "{changed:#?}");
        }
    }
}

#[test]
fn dynamic_sqlx_non_query_statements_also_require_source_identity() {
    // DELETE is checked by statement equality without descending into a query.
    let left = "config { type: \"operations\" }\nDELETE FROM t WHERE ${'TRUE --'}\n AND FALSE";
    let right = "config { type: \"operations\" }\nDELETE FROM t WHERE ${'TRUE --'} AND FALSE";
    let same = prove_statements(left, left, &opts());
    assert!(same.proven(), "{same:#?}");
    let changed = prove_statements(left, right, &opts());
    assert_eq!(changed.status, EquivalenceStatus::Unknown, "{changed:#?}");
}

#[test]
fn sqlx_block_changes_inside_quoted_literals_are_never_proven() {
    let cases = [
        (
            "pre_operations { DELETE FROM logs WHERE tag = 'a  b' }\nSELECT 1 AS x",
            "pre_operations { DELETE FROM logs WHERE tag = 'a b' }\nSELECT 1 AS x",
        ),
        (
            "post_operations { DELETE FROM logs WHERE tag = 'a  b' }\nSELECT 1 AS x",
            "post_operations { DELETE FROM logs WHERE tag = 'a b' }\nSELECT 1 AS x",
        ),
        (
            "config { type: \"table\", description: \"a  b\" }\nSELECT 1 AS x",
            "config { type: \"table\", description: \"a b\" }\nSELECT 1 AS x",
        ),
        (
            "js { const tag = 'a  b'; }\nSELECT 1 AS x",
            "js { const tag = 'a b'; }\nSELECT 1 AS x",
        ),
    ];
    for (left, right) in cases {
        for (a, b) in [(left, right), (right, left)] {
            let r = prove_statements(a, b, &opts());
            assert_ne!(
                r.status,
                EquivalenceStatus::Proven,
                "SQLX block literal whitespace change must not be proven\n  {a}\n  {b}\n{r:#?}"
            );
        }
    }
    let same_block = prove_statements(
        "pre_operations { DELETE FROM logs WHERE tag = 'a  b' }\nSELECT a FROM t WHERE b = 1 AND c = 2",
        "pre_operations { DELETE FROM logs WHERE tag = 'a  b' }\nSELECT a FROM t WHERE c = 2 AND b = 1",
        &opts(),
    );
    assert!(same_block.proven(), "{same_block:#?}");
}

// ------------------------------------------------------------- refutations

#[test]
fn not_in_null_trap() {
    assert_not_equivalent(
        "SELECT a FROM t WHERE a NOT IN (SELECT b FROM u)",
        "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.b = t.a)",
    );
    assert_not_equivalent(
        "SELECT a FROM t WHERE a NOT IN (1, NULL)",
        "SELECT a FROM t WHERE a <> 1",
    );
    assert_not_equivalent(
        "SELECT a FROM t WHERE a = NULL",
        "SELECT a FROM t WHERE a IS NULL",
    );
}

#[test]
fn outer_join_traps() {
    assert_not_equivalent(
        "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k",
        "SELECT a.x FROM a JOIN b ON a.k = b.k",
    );
    assert_not_equivalent(
        "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE b.y IS NULL",
        "SELECT a.x FROM a JOIN b ON a.k = b.k WHERE b.y IS NULL",
    );
    assert_not_equivalent(
        "SELECT a.x, b.y FROM a LEFT JOIN b ON a.k = b.k AND b.y = 1",
        "SELECT a.x, b.y FROM a LEFT JOIN b ON a.k = b.k WHERE b.y = 1",
    );
    assert_never_proven(
        "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE COALESCE(b.y, 0) = 0",
        "SELECT a.x FROM a JOIN b ON a.k = b.k WHERE COALESCE(b.y, 0) = 0",
    );
    // An INTERVAL literal wraps an expression and is NULL when that is NULL,
    // so it does not make the predicate reject the null-extended row.
    for filter in [
        "(INTERVAL b.d DAY) IS NULL",
        "INTERVAL b.d DAY IS NULL",
        "NOT (INTERVAL b.d DAY) IS NOT NULL",
    ] {
        assert_never_proven(
            &format!("SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE {filter}"),
            &format!("SELECT a.x FROM a JOIN b ON a.k = b.k WHERE {filter}"),
        );
    }
}

#[test]
fn bag_semantics_traps() {
    assert_not_equivalent(
        "SELECT a FROM t UNION ALL SELECT a FROM u",
        "SELECT a FROM t UNION DISTINCT SELECT a FROM u",
    );
    assert_not_equivalent("SELECT a FROM t", "SELECT DISTINCT a FROM t");
    assert_not_equivalent(
        "SELECT a FROM t EXCEPT DISTINCT SELECT a FROM u",
        "SELECT a FROM u EXCEPT DISTINCT SELECT a FROM t",
    );
    assert_not_equivalent(
        "SELECT COUNT(DISTINCT a) AS n FROM t",
        "SELECT COUNT(a) AS n FROM t",
    );
}

#[test]
fn aggregate_traps() {
    assert_not_equivalent(
        "SELECT SUM(a + b) AS s FROM t",
        "SELECT SUM(a) + SUM(b) AS s FROM t",
    );
    assert_not_equivalent("SELECT COUNT(*) AS n FROM t", "SELECT COUNT(c) AS n FROM t");
    assert_not_equivalent(
        "SELECT k, SUM(v) AS s FROM t GROUP BY k HAVING SUM(v) > 1",
        "SELECT k, SUM(v) AS s FROM t WHERE v > 1 GROUP BY k",
    );
    assert_not_equivalent("SELECT MAX(a) AS m FROM t", "SELECT MIN(a) AS m FROM t");
    assert_not_equivalent(
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a, b",
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a",
    );
}

#[test]
fn three_valued_values() {
    assert_not_equivalent(
        "SELECT a FROM t WHERE NOT (a > 1)",
        "SELECT a FROM t WHERE a <= 1 OR a IS NULL",
    );
    assert_not_equivalent(
        "SELECT COALESCE(a, 0) > 0 AS p FROM t",
        "SELECT a > 0 AS p FROM t",
    );
    assert_not_equivalent(
        "SELECT a FROM t WHERE a > 5",
        "SELECT a FROM t WHERE a >= 5",
    );
}

#[test]
fn row_selection_and_volatility() {
    assert_never_proven(
        "SELECT a FROM t ORDER BY a LIMIT 5",
        "SELECT a FROM t ORDER BY a LIMIT 10",
    );
    assert_never_proven(
        "SELECT a FROM t ORDER BY a LIMIT 1",
        "SELECT a FROM t ORDER BY a DESC LIMIT 1",
    );
    assert_never_proven("SELECT a FROM t LIMIT 5", "SELECT a FROM t LIMIT 5");
    assert_never_proven("SELECT a FROM t", "SELECT a FROM t LIMIT 10");
    assert_never_proven("SELECT RAND() AS r FROM t", "SELECT RAND() AS r FROM t");
    assert_never_proven(
        "SELECT a, RAND() AS r FROM t WHERE a = 1 AND b = 2",
        "SELECT a, RAND() AS r FROM t WHERE b = 2 AND a = 1",
    );
    assert_never_proven(
        "SELECT GENERATE_UUID() AS id FROM t",
        "SELECT GENERATE_UUID() AS id FROM t",
    );
    assert_never_proven(
        "SELECT CURRENT_DATE() AS d FROM t",
        "SELECT CURRENT_TIMESTAMP() AS d FROM t",
    );
    assert_never_proven(
        "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a",
        "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a",
    );
    assert_never_proven(
        "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS rn FROM t",
        "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS rn FROM t",
    );
    assert_never_proven(
        "SELECT a FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
        "SELECT a FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
    );
    // the same CURRENT_DATE on both sides is a shared parameter, and says so
    let r = prove_equivalent(
        "SELECT a FROM t WHERE d = CURRENT_DATE() AND a = 1",
        "SELECT a FROM t WHERE a = 1 AND d = CURRENT_DATE",
        &opts(),
    );
    assert!(r.proven(), "{r:#?}");
    assert!(r.assumptions.iter().any(|a| a.contains("CURRENT_DATE")));
    // the same tie-free ORDER BY ... LIMIT is fine
    let r = prove_equivalent(
        "SELECT a, b FROM t WHERE b = 1 AND a > 0 ORDER BY a LIMIT 3",
        "SELECT a, b FROM t WHERE a > 0 AND b = 1 ORDER BY a LIMIT 3",
        &opts(),
    );
    assert!(r.proven(), "{r:#?}");
}

#[test]
fn floating_point_regrouping_is_not_proven() {
    assert_never_proven(
        "SELECT a + 0.1 + 0.2 AS v FROM t",
        "SELECT a + 0.3 AS v FROM t",
    );
    assert_never_proven(
        "SELECT (a + b) + c AS v FROM t",
        "SELECT a + (b + c) AS v FROM t",
    );
    assert_never_proven("SELECT a * 2 / 2 AS v FROM t", "SELECT a AS v FROM t");
}

#[test]
fn stars_and_schemas() {
    assert_never_proven("SELECT * FROM t", "SELECT a, b FROM t");
    let schema = ProverSchema::new().with_table("t", TableSchema::new(["a", "b", "c"]));
    let r = prove_equivalent(
        "SELECT * FROM t",
        "SELECT a, b FROM t",
        &ProveOptions::default().with_schema(schema),
    );
    assert_eq!(r.status, EquivalenceStatus::NotEquivalent, "{r:#?}");
}

#[test]
fn output_names_matter() {
    assert_not_equivalent("SELECT a AS x FROM t", "SELECT a AS y FROM t");
    let r = prove_equivalent(
        "SELECT a AS x FROM t",
        "SELECT a AS y FROM t",
        &ProveOptions {
            compare_names: false,
            ..ProveOptions::default()
        },
    );
    assert!(r.proven(), "{r:#?}");
}

// --------------------------------------------------------- cross-check

/// Every proof the prover makes among these variants must survive a long search for a
/// counterexample, and every refutation must come with a database that really separates them.
#[test]
fn proofs_survive_independent_search() {
    let variants = [
        "SELECT a FROM t WHERE a > 1 AND b = 2",
        "SELECT a FROM t WHERE b = 2 AND a > 1",
        "SELECT a FROM t WHERE b = 2 AND a >= 2",
        "SELECT a FROM t WHERE NOT (a <= 1 OR b <> 2)",
        // These forms preserve the negation even when a is NaN.
        "SELECT a FROM t WHERE NOT (a <= 1) AND b = 2",
        "SELECT a FROM t WHERE b = 2 AND NOT (a <= 1)",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a IS NOT NULL AND a > 1",
        "SELECT a FROM t WHERE COALESCE(a, 0) > 1",
        "SELECT a FROM t WHERE a > 1 OR a IS NULL",
        "SELECT DISTINCT a FROM t",
        "SELECT a FROM t GROUP BY a",
        "SELECT a FROM t",
        "SELECT a FROM t WHERE a IN (1, 2)",
        "SELECT a FROM t WHERE a = 1 OR a = 2",
        "SELECT a FROM t WHERE a NOT IN (1, 2)",
        "SELECT a FROM t WHERE a <> 1 AND a <> 2",
        "SELECT a FROM t WHERE a BETWEEN 1 AND 2",
        "SELECT a FROM t WHERE NOT (a BETWEEN 1 AND 2)",
        "SELECT a FROM t WHERE a < 1 OR a > 2",
        "SELECT a FROM (SELECT a, b FROM t WHERE b = 2) AS s WHERE a > 1",
        "WITH s AS (SELECT a FROM t WHERE a > 1) SELECT a FROM s WHERE a > 1",
        "SELECT t.a FROM t LEFT JOIN u ON t.a = u.a",
        "SELECT t.a FROM t JOIN u ON t.a = u.a",
        "SELECT t.a FROM t LEFT JOIN u ON t.a = u.a WHERE u.a IS NOT NULL",
        "SELECT t.a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)",
        "SELECT t.a FROM t WHERE t.a IN (SELECT a FROM u)",
        "SELECT a FROM t WHERE a NOT IN (SELECT a FROM u)",
        "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.a = t.a)",
        "SELECT a FROM t UNION ALL SELECT a FROM u",
        "SELECT a FROM u UNION ALL SELECT a FROM t",
        "SELECT a FROM t UNION DISTINCT SELECT a FROM u",
        "SELECT COUNT(*) AS a FROM t",
        "SELECT COUNT(a) AS a FROM t",
        "SELECT COUNT(1) AS a FROM t",
        "SELECT SUM(a) AS a FROM t",
        "SELECT SUM(a) AS a FROM t WHERE a IS NOT NULL",
        "SELECT CASE WHEN a > 1 THEN 1 ELSE 0 END AS a FROM t",
        "SELECT IF(a > 1, 1, 0) AS a FROM t",
        "SELECT IF(a <= 1, 0, 1) AS a FROM t",
    ];
    let cfg = SearchConfig {
        trials: 800,
        seed: 99,
        ..SearchConfig::default()
    };
    let mut proven = 0;
    let mut refuted = 0;
    for (i, a) in variants.iter().enumerate() {
        for b in &variants[i + 1..] {
            let r = prove_equivalent(a, b, &opts());
            let qa = kumosql_sql::parse_query(a).unwrap();
            let qb = kumosql_sql::parse_query(b).unwrap();
            match r.status {
                EquivalenceStatus::Proven => {
                    proven += 1;
                    let found = find_counterexample(&qa, &qb, None, &cfg, Comparison::Equal);
                    assert!(
                        found.is_none(),
                        "PROVEN BUT SEPARATED:\n  {a}\n  {b}\n{found:#?}"
                    );
                }
                EquivalenceStatus::NotEquivalent => {
                    refuted += 1;
                    if let Some(cx) = &r.counterexample {
                        // re-run both queries on the reported database
                        let mut db = kumosql_prover::Database::new();
                        for (name, rows) in &cx.tables {
                            let columns = cx.columns[name].clone();
                            db.insert(
                                name,
                                kumosql_prover::Table {
                                    rows: rows
                                        .iter()
                                        .map(|r| columns.iter().map(|c| r[c].clone()).collect())
                                        .collect(),
                                    columns,
                                },
                            );
                        }
                        let la = kumosql_prover::evaluate_query(&qa, &db);
                        let lb = kumosql_prover::evaluate_query(&qb, &db);
                        if let (Ok(x), Ok(y)) = (la, lb) {
                            assert!(
                                !kumosql_prover::eval::same_bag(&x, &y),
                                "REFUTED BUT EQUAL ON ITS COUNTEREXAMPLE:\n  {a}\n  {b}\n{cx:#?}"
                            );
                        }
                    }
                }
                EquivalenceStatus::Unknown => {}
            }
        }
    }
    assert!(proven >= 15, "only {proven} proofs");
    assert!(refuted >= 100, "only {refuted} refutations");
}
