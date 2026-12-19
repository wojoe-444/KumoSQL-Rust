//! Fixed observations for the development-only Lean closed comparison check.
use kumosql_prover::{
    closed_kernel_decides,
    eval::{bag, row_key, same_bag},
    evaluate_sql, prove_equivalent_smt, Database, Relation, SmtOptions, SmtStatus, Value,
};
use serde_json::{json, Value as Json};

fn cell_json(cell: &Value) -> Json {
    match cell {
        Value::Null => json!(["null"]),
        Value::Bool(b) => json!(["bool", b]),
        Value::Int(i) => json!(["int", i, i.to_string()]),
        Value::Str(s) => json!(["str", s, format!("{s:?}")]),
        _ => panic!("unexpected closed value"),
    }
}

fn observation(r: &Relation, types: &[&str]) -> Json {
    let counts = bag(&r.rows);
    let rows: Vec<_> = r
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<_> = row.iter().map(cell_json).collect();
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
    // The route also requires the closed kernel, which refuses what the
    // BigQuery specification (experiments/sql-foundations/bigquery) refuses:
    // cases 7, 9 and 10 use `WHERE` without `FROM`.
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
        (empty, int, "SELECT 42 AS x WHERE FALSE", int, true, false),
        (
            empty,
            int,
            "SELECT FALSE AS x WHERE FALSE",
            flag,
            true,
            false,
        ),
        (
            empty,
            int,
            "SELECT NULL AS x WHERE FALSE",
            null,
            true,
            false,
        ),
        (
            "SELECT NULL AS x",
            null,
            "SELECT NULL AS x UNION ALL SELECT 1 WHERE FALSE",
            int,
            true,
            false,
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
        let kernel = closed_kernel_decides(l, r, names);
        assert!(!closed || kernel == Some(a.rows.len()), "case {index}");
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
            kernel.is_some(),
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

fn projection(sql: &str) -> Json {
    use kumosql_sql::ast::{SelectItem, SetExpr};
    let query = kumosql_sql::parse_query(sql).unwrap();
    let SetExpr::Select(s) = query.body else {
        panic!("expected SELECT")
    };
    assert!(s.from.is_empty() && s.where_clause.is_none());
    let terms: Vec<_> = s
        .projection
        .iter()
        .map(|item| {
            let SelectItem::Expr {
                expr,
                alias: Some(name),
            } = item
            else {
                panic!("expected named expression")
            };
            json!([name.value, expr])
        })
        .collect();
    let row = evaluate_sql(sql, &Database::new()).ok().map(|r| {
        assert_eq!(r.rows.len(), 1);
        json!([
            r.columns,
            r.rows[0].iter().map(cell_json).collect::<Vec<_>>()
        ])
    });
    json!([terms, row])
}

fn projections() -> Vec<Json> {
    // No supplied schema. Lean receives serialized ASTs, with evaluator
    // results and public verdicts as separate comparison targets.
    [
        ("(1 + 2) * -3 AS x", "-9 AS x", true, true),
        ("1 - 2 AS x", "1 AS x", true, false),
        (
            "1 = 1 AS x, 1 != 2 AS y",
            "TRUE AS x, TRUE AS y",
            true,
            true,
        ),
        (
            "'a' < '雪' AS x, 3 <= 3 AS y",
            "TRUE AS x, TRUE AS y",
            true,
            true,
        ),
        (
            "5 > 4 AS x, 2 >= 3 AS y",
            "TRUE AS x, FALSE AS y",
            true,
            true,
        ),
        ("NOT FALSE AS x", "TRUE AS y", true, false),
        ("NOT FALSE AS x", "TRUE AS y", false, true),
        (
            "NULL IS NULL AS x, 1 IS NOT NULL AS y",
            "TRUE AS x, TRUE AS y",
            true,
            true,
        ),
        (
            "NULL AND FALSE AS x, TRUE OR NULL AS y",
            "FALSE AS x, TRUE AS y",
            true,
            true,
        ),
        (
            "NULL AND TRUE AS x, NULL OR FALSE AS y",
            "NOT NULL AS x, NULL = 1 AS y",
            true,
            true,
        ),
        ("NULL + 1 AS x", "NULL AS x", true, true),
        ("NOT NULL AS x", "NULL AS x", true, false),
        ("NULL = 'a' AS x", "FALSE AS x", true, false),
        ("'a' AS x", "'b' AS x", true, false),
        ("9223372036854775807 + 1 AS x", "0 AS x", true, false),
        ("-(-9223372036854775807 - 1) AS x", "0 AS x", true, false),
        ("3037000500 * 3037000500 AS x", "0 AS x", true, false),
        ("-9223372036854775807 - 2 AS x", "0 AS x", true, false),
        (
            "FALSE AND (9223372036854775807 + 1 = 0) AS x",
            "FALSE AS x",
            true,
            false,
        ),
        ("NULL * TRUE AS x", "NULL AS x", true, false),
        ("0x2A AS x", "42 AS x", true, true),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (left, right, names, expected))| {
        let l = format!("SELECT {left}");
        let r = format!("SELECT {right}");
        let result = prove_equivalent_smt(
            &l,
            &r,
            &SmtOptions {
                compare_names: names,
                counterexamples: false,
                conditional: false,
                ..Default::default()
            },
        );
        let success = result.status == SmtStatus::Proven
            && result.method.as_deref() == Some("closed query evaluation");
        assert_eq!(success, expected, "projection {i}: {result:?}");
        json!([i, names, projection(&l), projection(&r), success])
    })
    .collect()
}

#[test]
fn closed_projection_route() {
    assert_eq!(projections().len(), 21);
}

#[test]
#[ignore = "emits synthetic observations for experiments/check_lean.py"]
fn closed_projection_observations() {
    for case in projections() {
        println!("PROJECTION {case}");
    }
}

// A self-comparison observes whether the closed route (and the kernel
// alone) accepted each individual tree. The public pair result and actual
// rows are separate.
fn tree_observation(sql: &str, options: &SmtOptions) -> Json {
    let query = kumosql_sql::parse_query(sql).unwrap();
    let result = prove_equivalent_smt(sql, sql, options);
    let closed = result.status == SmtStatus::Proven
        && result.method.as_deref() == Some("closed query evaluation");
    let kernel = closed_kernel_decides(sql, sql, options.compare_names).is_some();
    assert!(!closed || kernel, "{sql}");
    let rows = evaluate_sql(sql, &Database::new()).ok().map(|r| {
        let data: Vec<_> = r
            .rows
            .iter()
            .map(|row| row.iter().map(cell_json).collect::<Vec<_>>())
            .collect();
        json!([r.columns, data])
    });
    assert!(!closed || rows.is_some());
    json!([query, kernel, closed, rows])
}

fn union_cases() -> Vec<Json> {
    let one = "SELECT 1 AS n";
    let empty = "SELECT 1 AS n WHERE FALSE";
    let twice = "SELECT 1 AS n UNION ALL SELECT 1 AS x";
    let both = "SELECT 1 AS n UNION ALL SELECT 2 AS x";
    // The kernel refuses `WHERE` without `FROM`, as the BigQuery specification
    // (experiments/sql-foundations/bigquery) does, so trees 0, 2, 4, 8, 9, 15,
    // 16, 17 and 20 are refused.
    tree_cases([
        (one, "SELECT 1 AS N WHERE TRUE", true, false),
        (one, "SELECT 1 AS n WHERE NULL", true, false),
        (empty, "SELECT NULL AS n WHERE NULL", true, false),
        (empty, "SELECT TRUE AS n WHERE FALSE", true, false),
        (
            empty,
            "SELECT 9223372036854775807 + 1 AS n WHERE FALSE",
            true,
            false,
        ),
        (
            empty,
            "SELECT 1 AS n WHERE 9223372036854775807 + 1 = 0",
            true,
            false,
        ),
        (empty, "SELECT NOT 1 AS n WHERE FALSE", true, false),
        (empty, "SELECT 1 AS n WHERE 0", true, false),
        (one, "SELECT 1 AS n WHERE (1 + 1 = 2) OR NULL", true, false),
        (empty, "SELECT 1 AS n WHERE TRUE AND NULL", true, false),
        (
            both,
            "SELECT 2 AS n UNION ALL SELECT 1 AS different",
            true,
            true,
        ),
        (both, "SELECT 2 AS x UNION ALL SELECT 1 AS n", true, false),
        (both, "SELECT 2 AS x UNION ALL SELECT 1 AS n", false, true),
        (twice, one, true, false),
        (twice, both, true, false),
        (
            twice,
            "SELECT 1 AS n UNION ALL (SELECT 1 AS y UNION ALL SELECT 0 AS z WHERE FALSE)",
            true,
            false,
        ),
        (
            "SELECT 's' AS n",
            "SELECT NULL AS n WHERE FALSE UNION ALL SELECT 's' AS x",
            true,
            false,
        ),
        (
            "SELECT TRUE AS n",
            "SELECT NULL AS n WHERE FALSE UNION ALL SELECT TRUE AS y",
            true,
            false,
        ),
        (
            empty,
            "SELECT 1 AS n WHERE FALSE UNION ALL SELECT TRUE AS y WHERE FALSE",
            true,
            false,
        ),
        (
            one,
            "SELECT 1 AS n UNION ALL SELECT 1 AS x, 2 AS y WHERE FALSE",
            true,
            false,
        ),
        (
            one,
            "SELECT 1 AS n UNION ALL SELECT NULL AS y WHERE FALSE",
            true,
            false,
        ),
        (
            one,
            "SELECT 1 AS n UNION DISTINCT SELECT 1 AS n",
            true,
            false,
        ),
        (one, "SELECT DISTINCT 1 AS n", true, false),
        (one, "SELECT 1 AS n LIMIT 1", true, false),
        (one, "SELECT 1 AS n ORDER BY n", true, false),
        (
            "SELECT 1 AS a, NULL AS b UNION ALL SELECT NULL AS c, FALSE AS d",
            "SELECT NULL AS a, FALSE AS b UNION ALL SELECT 1 AS x, NULL AS y",
            true,
            true,
        ),
        (
            "SELECT 1 AS a UNION ALL SELECT 1 AS b UNION ALL SELECT 2 AS c",
            "SELECT 1 AS a UNION ALL SELECT 2 AS b UNION ALL SELECT 2 AS c",
            true,
            false,
        ),
    ])
}

fn tree_cases<const N: usize>(cases: [(&str, &str, bool, bool); N]) -> Vec<Json> {
    cases
        .into_iter()
        .enumerate()
        .map(|(i, (l, r, names, expected))| {
            let opts = SmtOptions {
                compare_names: names,
                conditional: false,
                counterexamples: false,
                ..Default::default()
            };
            let verdict = prove_equivalent_smt(l, r, &opts);
            let success = verdict.status == SmtStatus::Proven
                && verdict.method.as_deref() == Some("closed query evaluation");
            assert_eq!(success, expected, "tree {i}: {verdict:?}");
            let kernel = closed_kernel_decides(l, r, names);
            let a = tree_observation(l, &opts);
            let b = tree_observation(r, &opts);
            if success {
                let count = a[3][1].as_array().unwrap().len();
                assert_eq!(kernel, Some(count), "tree {i}");
                assert_eq!(
                    verdict.reason,
                    format!("both queries read no data and return the same {count} row(s)")
                );
            }
            json!([i, names, a, b, kernel.is_some(), success])
        })
        .collect()
}

#[test]
fn closed_union_route() {
    assert_eq!(union_cases().len(), 27);
}

#[test]
#[ignore = "emits synthetic observations for experiments/check_lean.py"]
fn closed_union_observations() {
    for case in union_cases() {
        println!("UNION_TREE {case}");
    }
}

fn source_cases() -> Vec<Json> {
    let one = "SELECT 1 AS x";
    let empty = "SELECT 1 AS x WHERE FALSE";
    let two = "SELECT 2 AS x UNION ALL SELECT 2 AS x";
    let product =
        "SELECT b.x AS x FROM (SELECT 1 AS x UNION ALL SELECT 1 AS y) a, (SELECT 2 AS x) b";
    // The kernel refuses what the BigQuery specification
    // (experiments/sql-foundations/bigquery) refuses: in tree 4 the bare `x`
    // is also a range variable; trees 17 and 19 compare `empty` (`WHERE`
    // without `FROM`, as is tree 19's `b`), and tree 17's item overflows on
    // the row `WHERE` discards, which BigQuery may still evaluate and fail on.
    tree_cases([
        (product, two, true, true),
        (product, "SELECT 2 AS x", true, false),
        (product, "SELECT a.x AS x FROM (SELECT 1 AS x UNION ALL SELECT 1 AS x) a, (SELECT 2 AS x) b", true, false),
        (one, "SELECT T.X AS X FROM (SELECT 1 AS x) t", true, true),
        (one, "SELECT x AS x FROM (SELECT 1 AS x) x", true, false),
        (one, "SELECT * FROM (SELECT 1 AS x)", true, true),
        (one, "SELECT * FROM (SELECT 1 AS z) t", true, false),
        (one, "SELECT * FROM (SELECT 1 AS z) t", false, true),
        (one, "SELECT x AS x FROM (SELECT 1 AS x) a, (SELECT 1 AS x) b", true, false),
        (one, "SELECT a.x AS x FROM (SELECT 1 AS x) a, (SELECT 2 AS x) a", true, false),
        (one, "SELECT a.x AS x FROM (SELECT 1 AS x, 2 AS x) a", true, false),
        (one, "SELECT a.x AS x FROM (SELECT 1 AS y) a", true, false),
        (one, "SELECT a.x AS x FROM (SELECT * FROM (SELECT 1 AS x) y) a", true, true),
        (one, "SELECT -b.y AS x FROM (SELECT FALSE AS f, NULL AS n) a, (SELECT -1 AS y) b WHERE NOT f AND n IS NULL", true, true),
        (one, "SELECT a.x AS x FROM (SELECT 1 AS x UNION ALL SELECT NULL AS y) a WHERE x IS NOT NULL", true, true),
        (empty, "SELECT z AS x FROM (SELECT 1 AS x WHERE FALSE) a", true, false),
        (empty, "SELECT x AS x FROM (SELECT 1 AS x) a WHERE x", true, false),
        (empty, "SELECT x + 9223372036854775807 AS x FROM (SELECT 1 AS x) a WHERE x > 1", true, false),
        (empty, "SELECT * FROM (SELECT TRUE AS x WHERE FALSE) b", true, false),
        (empty, "SELECT 1 AS x FROM (SELECT 1 AS x) a, (SELECT NULL AS y WHERE FALSE) b", true, false),
        (two, "SELECT * FROM (SELECT 2 AS x) a UNION ALL SELECT b.y AS z FROM (SELECT 2 AS y) b", true, true),
        ("SELECT 1 AS x, 2 AS y, 3 AS z", "SELECT *, a.x + b.y AS z FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b", true, true),
        ("SELECT 1 AS x, 3 AS y UNION ALL SELECT 2 AS x, 4 AS y", "SELECT * FROM (SELECT 1 AS x UNION ALL SELECT 2 AS x) a, (SELECT 3 AS y UNION ALL SELECT 4 AS y) b WHERE x + 2 = y", true, true),
        ("SELECT 'yes' AS x", "SELECT c.x AS x FROM (SELECT NULL AS x) a, (SELECT 2 AS x) b, (SELECT 'yes' AS x) c", true, true),
    ])
}

#[test]
fn closed_source_route() {
    assert_eq!(source_cases().len(), 24);
}

#[test]
#[ignore = "emits synthetic observations for experiments/check_lean.py"]
fn closed_source_observations() {
    for case in source_cases() {
        println!("SOURCE_TREE {case}");
    }
}

fn layout_cases() -> Vec<Json> {
    let pair = "SELECT 1 AS x, 2 AS x";
    let star = "SELECT * FROM (SELECT 1 AS x) a, (SELECT 2 AS x) b";
    let empty = "SELECT 1 AS x, TRUE AS y WHERE FALSE";
    let triple = "SELECT * FROM (SELECT 1 AS x, 2 AS y) a, (SELECT 3 AS z) b";
    // The kernel refuses `WHERE` without `FROM` (`empty`), as the BigQuery
    // specification (experiments/sql-foundations/bigquery) does: tree 6.
    tree_cases([
        (star, pair, true, true),
        (star, "SELECT 2 AS x, 1 AS x", true, false),
        (star, "SELECT 1 AS x, 2 AS y", true, false),
        (star, "SELECT 1 AS x, 2 AS y", false, true),
        (triple, "SELECT 1 AS x, 2 AS y, 3 AS z", true, true),
        (triple, "SELECT *, z AS z FROM (SELECT 1 AS x, 2 AS y) a, (SELECT 3 AS z) b", true, false),
        (empty, "SELECT * FROM (SELECT 1 AS x WHERE FALSE) a, (SELECT TRUE AS y) b", true, false),
        (empty, "SELECT * FROM (SELECT 1 AS x) a, (SELECT TRUE AS z WHERE FALSE) b", true, false),
        ("SELECT 2 AS y, 1 AS x, 2 AS y, 1 AS x, 2 AS y",
         "SELECT b.y AS y, *, * FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b", true, true),
        ("SELECT 1 AS x, 2 AS y, 3 AS x, 4 AS z, 5 AS x",
         "SELECT * FROM (SELECT 1 AS x, 2 AS y) a, (SELECT 3 AS x, 4 AS z) b, (SELECT 5 AS x) c", true, true),
        ("SELECT 7 AS n",
         "SELECT b.x + z AS n FROM (SELECT 1 AS x, 2 AS y) a, (SELECT 3 AS x, 4 AS z) b WHERE b.x > a.x", true, true),
        ("SELECT 1 AS x, 2 AS y, 3 AS z",
         "SELECT * FROM (SELECT * FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b) c, (SELECT 3 AS z) d", true, true),
        ("SELECT 2 AS x, NULL AS y UNION ALL SELECT 2 AS x, NULL AS y",
         "SELECT * FROM (SELECT 2 AS x UNION ALL SELECT 2 AS z) a, (SELECT NULL AS y) b", true, true),
        ("SELECT 2 AS x", "SELECT q.x AS x FROM (SELECT * FROM (SELECT 1 AS x) a, (SELECT 2 AS x) b) q", true, false),
    ])
}

#[test]
fn closed_layout_route() {
    assert_eq!(layout_cases().len(), 14);
}

#[test]
#[ignore = "emits synthetic observations for experiments/check_lean.py"]
fn closed_layout_observations() {
    for case in layout_cases() {
        println!("LAYOUT_TREE {case}");
    }
}

fn syntax_cases() -> Vec<Json> {
    let one = "SELECT 1";
    let x = "SELECT 1 AS x";
    // The kernel refuses `WHERE` without `FROM`, as the BigQuery specification
    // (experiments/sql-foundations/bigquery) does: trees 13 and 16.
    tree_cases([
        (one, "SELECT (1)", true, true),
        (one, x, true, false),
        (one, x, false, true),
        (x, "SELECT X FROM (SELECT 1 AS x)", true, true),
        (x, "SELECT A.X FROM (SELECT 1 AS X) a", true, true),
        (x, "SELECT ((a.x)) FROM (SELECT 1 AS x) A", true, true),
        (x, "SELECT ((a.x)) AS Y FROM (SELECT 1 AS x) a", true, false),
        (x, "SELECT a.y AS X FROM (SELECT 1 AS y) A", true, true),
        (one, "SELECT a.x + 0 FROM (SELECT 1 AS X) a", true, true),
        (one, "SELECT * FROM (SELECT 1)", true, true),
        (
            x,
            "SELECT B.X FROM (SELECT A.X FROM (SELECT 1 AS X) A) b",
            true,
            true,
        ),
        (
            x,
            "SELECT B.Y FROM (SELECT A.X FROM (SELECT 1 AS X) A) b",
            true,
            false,
        ),
        (
            x,
            "SELECT X FROM (SELECT 1 AS X UNION ALL SELECT 0 AS y) t WHERE t.x > 0",
            true,
            true,
        ),
        (
            x,
            "SELECT 1 AS X UNION ALL SELECT 2 WHERE FALSE",
            true,
            false,
        ),
        (x, "SELECT COUNT(*) AS x", true, false),
        (one, "SELECT 1 WHERE ABS(1) = 1", true, false),
        (
            "SELECT 1 AS x WHERE FALSE",
            "SELECT T.X FROM (SELECT 1 AS X) t WHERE NULL",
            true,
            false,
        ),
        (
            "SELECT 1 AS x, 2 AS y",
            "SELECT x, B.Y FROM (SELECT 1 AS X) a, (SELECT 2 AS y) b",
            true,
            true,
        ),
    ])
}

#[test]
fn closed_syntax_route() {
    assert_eq!(syntax_cases().len(), 18);
}

#[test]
#[ignore = "emits synthetic observations for experiments/check_lean.py"]
fn closed_syntax_observations() {
    use kumosql_prover::util::{contains_aggregate, contains_window, visit_shallow};
    use kumosql_sql::ast::Expr;

    for case in syntax_cases() {
        println!("SYNTAX_TREE {case}");
    }
    for sql in [
        "X",
        "a.X",
        "((TableAlias.X))",
        "1 + 2",
        "COUNT(*)",
        "SUM(x) OVER ()",
        "COALESCE(x, SUM(y))",
        "1 + COUNT(*)",
        "NOT (SUM(x) IS NULL)",
        "(SELECT MAX(x))",
        "ABS(x) IN (SELECT SUM(y))",
        "COUNT(*) IN (SELECT 1)",
        "ARRAY_AGG(x ORDER BY MAX(y) LIMIT 1)",
        "ANY_VALUE(x HAVING MAX MIN(y))",
        "ROW_NUMBER() OVER (PARTITION BY SUM(x) ORDER BY COUNT(*))",
        "MAX(x) OVER (ORDER BY ABS(y))",
        "COALESCE((SELECT MAX(y)), ROW_NUMBER() OVER ())",
    ] {
        let expr = kumosql_sql::parse_expr(sql).unwrap();
        let mut calls = Vec::new();
        visit_shallow(&expr, &mut |e| {
            if let Expr::Function(f) = e {
                let name = f.upper_name();
                calls.push((
                    kumosql_prover::volatile::base_name(&name).to_owned(),
                    f.over.is_some(),
                ));
            }
        });
        let data = json!([
            expr,
            expr.implicit_name(),
            calls,
            contains_aggregate(&expr),
            contains_window(&expr)
        ]);
        println!("SHALLOW_EXPR {data}");
    }
}
