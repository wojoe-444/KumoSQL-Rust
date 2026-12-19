//! Proof-only checks. In particular, a failure to find a witness is never a proof.

use kumosql_prover::{prove_equivalent, ProveOptions, ProverSchema, TableSchema};

fn check(left: &str, right: &str, schema: Option<ProverSchema>, expected: bool) {
    // identical text is proven by the identity rule; these checks exercise the prover proper
    let respelled = format!("{right} ");
    let right = if left == right {
        respelled.as_str()
    } else {
        right
    };
    let opts = ProveOptions {
        schema,
        counterexamples: false,
        compare_names: true,
        ..Default::default()
    };
    for (a, b) in [(left, right), (right, left)] {
        let result = prove_equivalent(a, b, &opts);
        assert_eq!(result.proven(), expected, "{a}\n{b}\n{result:#?}");
    }
}

fn schema(columns: &[&str]) -> ProverSchema {
    let mut schema = ProverSchema::new();
    schema.add_table("sales", TableSchema::new(columns));
    schema
}

#[test]
fn structural_pivot_keeps_the_private_input_and_rewrites_filters() {
    check(
        "WITH x AS (SELECT * FROM sales) SELECT * FROM x PIVOT(SUM(units) FOR kind IN ('a'))",
        "SELECT * FROM sales PIVOT(SUM(units) FOR kind IN ('a'))",
        None,
        true,
    );
    check(
        "WITH x AS (SELECT * FROM sales s WHERE s.units > 5 AND s.units > 0)
         SELECT p.a FROM x PIVOT(SUM(units) FOR kind IN ('a','b')) p WHERE p.a > 0",
        "SELECT a FROM (SELECT * FROM sales WHERE units > 5)
         PIVOT(sum(units) FOR kind IN ('a','b')) WHERE 0 < a",
        None,
        true,
    );
    let left = "SELECT * FROM sales s PIVOT(SUM(s.units) FOR s.kind IN ('a','b'))";
    check(
        left,
        "SELECT * FROM sales PIVOT(SUM(units) FOR kind IN ('a','b'))",
        None,
        true,
    );
    for other in [
        "SELECT * FROM sales PIVOT(SUM(units) FOR kind IN ('b','a'))",
        "SELECT * FROM sales PIVOT(MAX(units) FOR kind IN ('a','b'))",
        "SELECT * FROM sales PIVOT(SUM(units) FOR kind IN ('A' AS a,'b'))",
        "SELECT * FROM Sales PIVOT(SUM(units) FOR kind IN ('a','b'))",
    ] {
        check(left, other, None, false);
    }
}

#[test]
fn implicit_keys_survive_expression_folding() {
    // The first query consumes flag. The second groups by it.
    check(
        "SELECT a FROM sales PIVOT(COUNTIF(FALSE AND flag) FOR kind IN ('a'))",
        "SELECT a FROM sales PIVOT(COUNTIF(FALSE) FOR kind IN ('a'))",
        None,
        false,
    );
    check(
        "SELECT * FROM sales PIVOT(SUM(units * RAND()) FOR kind IN ('a'))",
        "SELECT * FROM sales PIVOT(SUM(units * RAND()) FOR kind IN ('a'))",
        None,
        false,
    );
}

#[test]
fn pivot_groups_by_every_unused_column_even_when_hidden() {
    let left = "SELECT region, a FROM sales PIVOT(SUM(units) FOR kind IN ('a'))";
    let right = "SELECT region, SUM(IF(kind = 'a', units, NULL)) AS a FROM sales GROUP BY region";
    check(
        left,
        right,
        Some(schema(&["region", "kind", "units"])),
        true,
    );
    check(left, right, None, false);
    check(
        left,
        right,
        Some(schema(&["region", "kind", "units", "batch"])),
        false,
    );
    check(
        left,
        &format!("{right}, batch"),
        Some(schema(&["region", "kind", "units", "batch"])),
        true,
    );
    check(
        left,
        &right.replace("NULL", "0"),
        Some(schema(&["region", "kind", "units"])),
        false,
    );
    check(
        left,
        &right.replace("GROUP BY", "WHERE kind = 'a' GROUP BY"),
        Some(schema(&["region", "kind", "units"])),
        false,
    );
}

#[test]
fn literal_buckets_preserve_nulls_multiplicity_and_output_order() {
    let left = "WITH x AS (SELECT region, kind, units FROM sales)
        SELECT * FROM x PIVOT(SUM(units) AS total, COUNT(*) AS n, COUNT(units) AS present
                              FOR kind IN ('a', NULL AS missing))";
    let right = "SELECT region, SUM(CASE WHEN kind = 'a' THEN units END) AS total_a,
        COUNTIF(kind = 'a') AS n_a, COUNT(IF(kind = 'a', units, NULL)) AS present_a,
        SUM(IF(kind IS NULL, units, NULL)) AS total_missing, COUNTIF(kind IS NULL) AS n_missing,
        COUNT(CASE WHEN kind IS NULL THEN units END) AS present_missing
        FROM sales GROUP BY region";
    check(left, right, None, true);
    // Cross-check against the in-repo evaluator with a duplicate, a NULL
    // measure, a NULL key and a group with no matching bucket.
    use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
    use Value::{Int64 as I, Null as N, String as S};
    let mut db = Database::new();
    db.add(
        "sales",
        Table::new(
            vec![
                ("region".into(), EvalType::Int64),
                ("kind".into(), EvalType::String),
                ("units".into(), EvalType::Int64),
            ],
            vec![
                vec![I(1), S("a".into()), I(3)],
                vec![I(1), S("a".into()), I(3)],
                vec![I(1), S("a".into()), N],
                vec![I(1), N, I(5)],
                vec![N, S("b".into()), I(4)],
            ],
        ),
    );
    for sql in [left, right] {
        let rows = evaluate(sql, &db, &EvalOptions::default()).unwrap().rows;
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&vec![I(1), I(6), I(3), I(2), I(5), I(1), I(1)]));
        assert!(rows.contains(&vec![N, N, I(0), I(0), N, I(0), I(0)]));
    }
    for other in [
        right.replace("IS NULL", "= NULL"),
        right.replace("COUNTIF(kind = 'a')", "COUNT(units)"),
        right.replace("SUM(CASE", "SUM(DISTINCT CASE"),
        right.replace("n_a", "n_other"),
    ] {
        check(left, &other, None, false);
    }
}

#[test]
fn global_pivot_retains_an_empty_group_and_duplicate_buckets() {
    let left = "SELECT * FROM (SELECT kind FROM sales WHERE FALSE)
                PIVOT(COUNT(*) FOR kind IN (1, 1 AS again))";
    let right = "SELECT COUNTIF(kind = 1) AS _1, COUNTIF(kind = 1) AS again FROM sales WHERE FALSE";
    check(left, right, None, true);
    check(
        left,
        "SELECT COUNTIF(kind = 1) AS _1 FROM sales WHERE FALSE",
        None,
        false,
    );
}

#[test]
fn unpivot_preserves_null_policy_labels_and_tuple_positions() {
    let left = "WITH x AS (SELECT id, a, b, c, d FROM wide WHERE id > 2 AND id > 0)
        SELECT u.id, u.v, u.w, u.label FROM x
        UNPIVOT ((v,w) FOR label IN ((a,b) AS 'A', (c,d) AS 'B')) AS u WHERE u.id > 3";
    let right = "SELECT id, v, w, label FROM (SELECT id, a, b, c, d FROM wide WHERE id > 2)
        UNPIVOT EXCLUDE NULLS ((v,w) FOR label IN ((a,b) AS 'A', (c,d) AS 'B')) WHERE 3 < id";
    check(left, right, None, true);
    for other in [
        right.replace("EXCLUDE", "INCLUDE"),
        right.replace("'A'", "'a'"),
        right.replace("(a,b)", "(b,a)"),
        right.replace("(c,d)", "(a,b)"),
    ] {
        check(left, &other, None, false);
    }
    check(
        "SELECT v FROM wide UNPIVOT(v FOR label IN (a,b))",
        "SELECT DISTINCT v FROM wide UNPIVOT(v FOR label IN (a,b))",
        None,
        false,
    );
}
