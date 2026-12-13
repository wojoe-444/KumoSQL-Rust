//! Fixed observations for the development-only Lean closed comparison check.
use kumosql_prover::{
    eval::{bag, row_key, same_bag},
    evaluate_sql, prove_equivalent_smt, Database, Relation, SmtOptions, SmtStatus, Value,
};
use serde_json::{json, Value as Json};

fn observation(r: &Relation, types: &[&str]) -> Json {
    let counts = bag(&r.rows);
    let rows: Vec<_> = r
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<_> = row
                .iter()
                .map(|cell| match cell {
                    Value::Null => json!(["null"]),
                    Value::Bool(b) => json!(["bool", b]),
                    Value::Int(i) => json!(["int", i, i.to_string()]),
                    Value::Str(s) => json!(["str", s, format!("{s:?}")]),
                    _ => panic!("unexpected closed value"),
                })
                .collect();
            let key = row_key(row);
            json!([cells, key, counts[&key]])
        })
        .collect();
    json!([types, r.columns, rows])
}

fn cases() -> Vec<Json> {
    let int = &["int"][..];
    let null = &["null"][..];
    let flag = &["bool"][..];
    let text = &["str"][..];
    let pair = &["str", "str"][..];
    let left = "SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 1";
    let renamed = "SELECT 1 AS y";
    let one = "SELECT 1 AS x";
    let empty = "SELECT 1 AS x WHERE FALSE";
    // Inferred types are fixture annotations. Columns, values, keys, counts
    // and the public result of the closed route come from production Rust.
    [
        (one, int, "SELECT 3 - 2 AS x", int, true, true),
        (one, int, renamed, int, true, false),
        (one, int, renamed, int, false, true),
        (
            left,
            int,
            "SELECT 1 AS x UNION ALL SELECT 1 UNION ALL SELECT 2",
            int,
            true,
            true,
        ),
        (
            left,
            int,
            "SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 2",
            int,
            true,
            false,
        ),
        (
            left,
            int,
            "SELECT 2 AS x UNION ALL SELECT 1",
            int,
            true,
            false,
        ),
        (
            one,
            int,
            "SELECT * FROM (SELECT 1 AS x UNION ALL SELECT 2) WHERE x < 2",
            int,
            true,
            true,
        ),
        (empty, int, "SELECT 42 AS x WHERE FALSE", int, true, true),
        (
            empty,
            int,
            "SELECT FALSE AS x WHERE FALSE",
            flag,
            true,
            false,
        ),
        (empty, int, "SELECT NULL AS x WHERE FALSE", null, true, true),
        (
            "SELECT NULL AS x",
            null,
            "SELECT NULL AS x UNION ALL SELECT 1 WHERE FALSE",
            int,
            true,
            true,
        ),
        (
            "SELECT NULL AS x",
            null,
            "SELECT NULL AS x UNION ALL SELECT TRUE WHERE FALSE",
            flag,
            true,
            false,
        ),
        (
            "SELECT FALSE AS x",
            flag,
            "SELECT 1 > 2 AS x",
            flag,
            true,
            true,
        ),
        (
            "SELECT -9223372036854775807 AS x",
            int,
            "SELECT -1 AS x",
            int,
            true,
            false,
        ),
        ("SELECT '1' AS x", text, one, int, false, false),
        (
            "SELECT 'a\u{1f}Sb' AS x, '' AS y",
            pair,
            "SELECT 'a' AS x, 'b\u{1f}S' AS y",
            pair,
            true,
            false,
        ),
        (
            "SELECT '雪\"\\n\u{1f}' AS x",
            text,
            "SELECT * FROM (SELECT '雪\"\\n\u{1f}' AS x)",
            text,
            true,
            true,
        ),
        (
            one,
            int,
            "SELECT 1 AS x, TRUE AS y",
            &["int", "bool"],
            false,
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (l, lt, r, rt, names, expected))| {
        let a = evaluate_sql(l, &Database::new()).unwrap();
        let b = evaluate_sql(r, &Database::new()).unwrap();
        let opts = SmtOptions {
            compare_names: names,
            conditional: false,
            counterexamples: false,
            ..Default::default()
        };
        let result = prove_equivalent_smt(l, r, &opts);
        let closed = result.status == SmtStatus::Proven
            && result.method.as_deref() == Some("closed query evaluation");
        assert_eq!(closed, expected, "case {index}: {result:?}");
        if closed {
            assert_eq!(
                result.reason,
                format!(
                    "both queries read no data and return the same {} row(s)",
                    a.rows.len()
                )
            );
        }
        json!([
            index,
            names,
            observation(&a, lt),
            observation(&b, rt),
            same_bag(&a, &b),
            closed
        ])
    })
    .collect()
}

#[test]
fn closed_route() {
    assert_eq!(cases().len(), 18);
}

#[test]
#[ignore = "emits synthetic observations for experiments/check_lean.py"]
fn closed_observations() {
    for case in cases() {
        println!("CLOSED {case}");
    }
}
