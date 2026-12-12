//! Synthetic counterexamples and direct checks of BigQuery table operators.
use kumosql_prover::eval::same_bag;
use kumosql_prover::smt::{prove_equivalent_smt, SmtOptions, SmtStatus};
use kumosql_prover::Value::{Bool, Int, Null, Str};
use kumosql_prover::{evaluate_sql, Database, EvalError, ProverSchema, Relation, TableSchema};

fn run(sql: &str) -> Relation {
    evaluate_sql(sql, &Database::new()).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

#[test]
fn scalar_arrays_preserve_order_duplicates_and_nulls() {
    let r = run("SELECT * FROM UNNEST(ARRAY<INT64>[4,NULL,4]) AS x WITH OFFSET");
    assert_eq!(r.columns, ["x", "offset"]);
    assert_eq!(
        r.rows,
        [
            vec![Int(4), Int(0)],
            vec![Null, Int(1)],
            vec![Int(4), Int(2)]
        ]
    );
    assert!(run("SELECT * FROM UNNEST([])").rows.is_empty());
    assert_eq!(
        run(
            "SELECT 1 IN UNNEST([1,NULL]), 2 NOT IN UNNEST([1,NULL]), NULL IN UNNEST([]),
                    1 NOT IN UNNEST(CAST(NULL AS ARRAY<INT64>))"
        )
        .rows,
        [vec![Bool(true), Null, Bool(false), Bool(true)]]
    );
}

#[test]
fn lateral_scope_resets_offsets_and_pads_unmatched_left_rows() {
    let r = run(
        "WITH t AS (SELECT 1 id, [2,3] a UNION ALL SELECT 2, [] UNION ALL SELECT 3, [1])
        SELECT id, x, pos FROM t LEFT JOIN UNNEST(t.a) x WITH OFFSET AS pos ON x > t.id",
    );
    assert_eq!(
        r.rows,
        [
            vec![Int(1), Int(2), Int(0)],
            vec![Int(1), Int(3), Int(1)],
            vec![Int(2), Null, Null],
            vec![Int(3), Null, Null],
        ]
    );
    let r = run("SELECT x, y, i FROM UNNEST([1,2]) x, UNNEST([x,x+1]) y WITH OFFSET i WHERE y > x");
    assert_eq!(
        r.rows,
        [vec![Int(1), Int(2), Int(1)], vec![Int(2), Int(3), Int(1)]]
    );
    assert_eq!(
        run("SELECT x FROM UNNEST([1,2]) x WHERE EXISTS
        (SELECT 1 FROM UNNEST([x,3]) y WHERE y = 2)")
        .rows,
        [vec![Int(2)]]
    );
}

#[test]
fn pivot_implicitly_groups_and_preserves_missing_buckets() {
    let r = run(
        "WITH t AS (SELECT 1 g, 'A' k, 4 v UNION ALL SELECT 1,'A',4
        UNION ALL SELECT 1,NULL,7 UNION ALL SELECT 2,'other',8)
        SELECT p.* FROM t PIVOT(SUM(v+1) AS s, COUNT(*) AS n FOR k IN ('A', NULL AS missing)) AS p",
    );
    assert_eq!(r.columns, ["g", "s_a", "n_a", "s_missing", "n_missing"]);
    assert_eq!(
        r.rows,
        [
            vec![Int(1), Int(10), Int(2), Int(8), Int(1)],
            vec![Int(2), Null, Int(0), Null, Int(0)],
        ]
    );
    let r = run("SELECT * FROM (SELECT 1 k WHERE FALSE) PIVOT(COUNT(*) FOR k IN (1,2))");
    assert_eq!(r.columns, ["_1", "_2"]);
    assert_eq!(r.rows, [vec![Int(0), Int(0)]]);
}

#[test]
fn unpivot_excludes_only_all_null_tuples_and_keeps_labels() {
    let r = run("SELECT * FROM (SELECT 3 g, 1 a, NULL b, NULL c, NULL d)
        UNPIVOT ((v,w) FOR k IN ((a,b),(c,d)))");
    assert_eq!(r.columns, ["g", "v", "w", "k"]);
    assert_eq!(r.rows, [vec![Int(3), Int(1), Null, Str("a_b".into())]]);
    let r = run("SELECT u.k, u.v FROM (SELECT NULL a, 2 b)
        UNPIVOT INCLUDE NULLS (v FOR k IN (a AS 'First', b AS 'Second')) AS u");
    assert_eq!(
        r.rows,
        [
            vec![Str("First".into()), Null],
            vec![Str("Second".into()), Int(2)]
        ]
    );
}

#[test]
fn repeated_fields_generate_storable_arrays() {
    let mut schema = ProverSchema::new();
    schema.add_bigquery_table(
        "t",
        &serde_json::json!({
            "schema": {"fields": [{"name": "tags", "type": "STRING", "mode": "REPEATED"}]}
        }),
    );
    let result = prove_equivalent_smt(
        "SELECT tag FROM t, UNNEST(t.tags) tag WHERE tag = 'abc'",
        "SELECT tag FROM t, UNNEST(t.tags) tag WHERE FALSE",
        &SmtOptions {
            schema: Some(&schema),
            ..Default::default()
        },
    );
    let witness = result
        .counterexample
        .as_ref()
        .unwrap_or_else(|| panic!("{result:?}"));
    assert!(witness.left_rows.contains(&vec![Str("abc".into())]));
    assert!(matches!(
        evaluate_sql("SELECT [1,NULL]", &Database::new()),
        Err(EvalError::Runtime(_))
    ));
}

#[test]
fn refuses_unmodeled_forms() {
    for sql in [
        "SELECT * FROM UNNEST(1)",
        "SELECT * FROM UNNEST([STRUCT(1 AS x)])",
        "SELECT * FROM UNNEST([1,2.0])",
        "SELECT * FROM (SELECT 1 k) PIVOT(COUNT(*) FOR k IN (k))",
        "SELECT * FROM (SELECT 1 k) PIVOT(COUNT(*) FOR k IN (1 AS a,2 AS a))",
    ] {
        assert!(
            matches!(
                evaluate_sql(sql, &Database::new()),
                Err(EvalError::Unsupported(_))
            ),
            "{sql}"
        );
    }
}

#[test]
fn prover_returns_replayable_witnesses() {
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["xs"]).with_types([("xs", "ARRAY<INT64>")]),
    );
    for (left, right, schema) in [
        (
            "SELECT x FROM UNNEST([1,1]) x",
            "SELECT x FROM UNNEST([1]) x",
            None,
        ),
        (
            "SELECT i FROM t, UNNEST(t.xs) x WITH OFFSET i",
            "SELECT i+1 AS i FROM t CROSS JOIN UNNEST(t.xs) x WITH OFFSET i",
            Some(&schema),
        ),
        (
            "SELECT 1 AS n FROM t WHERE 1 IN UNNEST(xs)",
            "SELECT 1 AS n FROM t WHERE 2 IN UNNEST(xs)",
            None,
        ),
        (
            "SELECT a FROM t PIVOT(SUM(v) FOR k IN ('a'))",
            "SELECT a FROM t PIVOT(SUM(v) FOR k IN ('b' AS a))",
            None,
        ),
        (
            "SELECT v FROM t UNPIVOT(v FOR k IN (a,b))",
            "SELECT v FROM t UNPIVOT INCLUDE NULLS (v FOR k IN (a,b))",
            None,
        ),
    ] {
        let result = prove_equivalent_smt(
            left,
            right,
            &SmtOptions {
                schema,
                ..Default::default()
            },
        );
        assert_eq!(
            result.status,
            SmtStatus::NotEquivalent,
            "{left}: {result:?}"
        );
        let witness = result.counterexample.expect("checked witness");
        let replay = |sql: &str| {
            if witness.tables.is_empty() {
                run(sql)
            } else {
                run(&format!("{} {sql}", witness.as_with_clause()))
            }
        };
        let l = replay(left);
        let r = replay(right);
        assert_eq!(l.rows, witness.left_rows);
        assert_eq!(r.rows, witness.right_rows);
        assert!(!same_bag(&l, &r));
    }
}
