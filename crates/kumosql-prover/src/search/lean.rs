//! Proof obligations for experiments/check_lean.py. Only generated integer
//! tables, structural terms and decisions are sent to Lean.
use super::*;
use crate::{check_containment_with, ContainmentSemantics as Mode, ContainmentStatus as Status};

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "none".into(),
        Value::Int(n) => format!("some ({n})"),
        _ => panic!("expected a nullable integer"),
    }
}

fn cells<'a>(values: impl Iterator<Item = &'a Value>) -> String {
    format!("[{}]", values.map(cell).collect::<Vec<_>>().join(", "))
}

fn rows(result: &[Vec<Value>]) -> String {
    cells(result.iter().map(|row| {
        assert_eq!(row.len(), 1);
        &row[0]
    }))
}

fn comparisons() {
    use Value::{Int, Null};
    let bags = [
        vec![],
        vec![Null],
        vec![Null, Null],
        vec![Int(1)],
        vec![Int(1), Int(1)],
        vec![Null, Int(1), Int(-2)],
        vec![Int(-2), Null, Int(1)],
    ];
    let relation = |xs: &[Value], width: usize| Relation {
        columns: vec!["a".into(); width],
        rows: xs.iter().map(|x| vec![x.clone(); width]).collect(),
    };
    for a in &bags {
        for b in &bags {
            for width in [1, 2] {
                for (cmp, kind) in [
                    (Comparison::Equal, ".equal"),
                    (Comparison::SubBag, "(.sub .bag)"),
                    (Comparison::SubSet, "(.sub .set)"),
                ] {
                    let result = differs(&relation(a, 1), &relation(b, width), cmp);
                    println!(
                        "COMPARE example : differs {kind} 1 {width} ({} : Rows) {} = {result} := by decide +kernel",
                        cells(a.iter()), cells(b.iter())
                    );
                }
            }
        }
    }
}

// Build the SQL and the structural description together. An absent bound
// means no WHERE clause. Every query projects one aligned column.
struct Case {
    sql: String,
    term: String,
}

fn select(table: &str, distinct: bool, bound: Option<i64>) -> Case {
    let source = usize::from(table == "u");
    let modifier = if distinct { "DISTINCT " } else { "" };
    let filter = bound.map_or_else(String::new, |n| format!(" WHERE a > {n}"));
    let threshold = bound.map_or_else(|| "none".into(), |n| format!("(some ({n}))"));
    Case {
        sql: format!("SELECT {modifier}a FROM {table}{filter}"),
        term: format!("(.select {source} {distinct} {threshold})"),
    }
}

fn combine(x: &Case, op: &str, y: &Case) -> Case {
    let keyword = match op {
        "unionAll" => "UNION ALL",
        "union" => "UNION DISTINCT",
        "inter" => "INTERSECT DISTINCT",
        "except" => "EXCEPT DISTINCT",
        _ => unreachable!(),
    };
    Case {
        sql: format!("{} {keyword} {}", x.sql, y.sql),
        term: format!("(.combine .{op} {} {})", x.term, y.term),
    }
}

fn certify(tag: &str, mode: Mode, x: &Case, y: &Case, expected: Status) {
    let result = check_containment_with(&x.sql, &y.sql, None, mode, &SearchConfig::default());
    assert_eq!(result.semantics, mode);
    assert_eq!(result.status, expected, "{} / {}: {result:?}", x.sql, y.sql);
    let s = if mode == Mode::Bag { ".bag" } else { ".set" };
    let pair = format!("{s} {} {}", x.term, y.term);
    match result.status {
        Status::Contained => {
            assert!(result.counterexample.is_none());
            println!("{tag} example : Included {pair} := sound 4 _ _ _ (by decide +kernel)");
        }
        Status::NotContained => {
            // Refutation cases have exactly one source, including in SQLX.
            let w = result.counterexample.unwrap();
            assert_eq!(w.tables.len(), 1);
            let input = cells(w.tables[0].iter().map(|r| &r["a"]));
            println!(
                "{tag} example : Separated {pair} {input} {} {} := separate (by decide +kernel)",
                rows(&w.left_rows),
                rows(&w.right_rows)
            );
        }
        Status::Unknown => panic!("expected decisive pair"),
    }
}

// Each stage can change independently. Negated rank > -(k+1) means rank <= k.
fn stages(table: &str) {
    for group in [false, true] {
        for window in [false, true] {
            let query = |w: i64, h: i64, k: i64| {
                let mut sql = format!("SELECT a FROM {table} WHERE a > {w}");
                let mut having = "none".to_owned();
                let mut qualify = "none".to_owned();
                if group {
                    sql.push_str(&format!(" GROUP BY a HAVING SUM(b) > {h}"));
                    having = format!("(some {h})");
                }
                if window {
                    sql.push_str(&format!(" QUALIFY RANK() OVER (ORDER BY a) <= {k}"));
                    qualify = format!("(some ({}))", -k - 1);
                }
                (sql, format!("⟨some {w}, {having}, {qualify}⟩"))
            };
            let (x, narrow) = query(10, 10, 1);
            for (w, h, k, accepted) in [
                (5, 10, 1, !group && !window),
                (10, 5, 1, !window),
                (10, 10, 5, true),
            ] {
                if (!group && h != 10) || (!window && k != 1) {
                    continue;
                }
                let (y, broad) = query(w, h, k);
                let result =
                    check_containment_with(&x, &y, None, Mode::Bag, &SearchConfig::default());
                assert_eq!(result.contained(), accepted, "{x} / {y}: {result:?}");
                let args = format!("{group} {window} {narrow} {broad}");
                if accepted {
                    assert_eq!(
                        result.method.as_deref(),
                        Some("stronger filter over the same rows")
                    );
                    println!("STAGE example : Stronger {args} := stronger (by decide +kernel)");
                } else {
                    println!("STAGE example : allowed {args} = false := by decide +kernel");
                }
            }
        }
    }
}

#[test]
#[ignore = "consumed by experiments/check_lean.py"]
fn replay_containment() {
    comparisons();
    for (x, y) in [
        ("SELECT a FROM ${ref('x')}", "SELECT a FROM ${ref('y')}"),
        ("SELECT a FROM t WHERE ${test()}", "SELECT a FROM t"),
        (
            "config {type: 'view'} SELECT a FROM t",
            "config {type: 'table'} SELECT a FROM t",
        ),
    ] {
        let result = check_containment_with(x, y, None, Mode::Bag, &SearchConfig::default());
        assert_eq!(result.status, Status::Unknown);
        assert!(result.counterexample.is_none());
    }
    for (tag, table) in [("SUBSQL", "t"), ("SUBX", r#"${ref("t")}"#)] {
        stages(table);
        let leaf = |bound| select(table, false, bound);
        let all = leaf(None);
        let keys = select(table, true, None);
        let other = select("u", false, None);
        for mode in [Mode::Bag, Mode::Set] {
            for p in [None, Some(-1), Some(0), Some(2)] {
                for q in [None, Some(-1), Some(0), Some(2)] {
                    for d in [false, true] {
                        let x = select(table, d, p);
                        let y = select(table, d, q);
                        let expected = if p >= q {
                            Status::Contained
                        } else {
                            Status::NotContained
                        };
                        certify(tag, mode, &x, &y, expected);
                    }
                }
            }
            let expected = if mode == Mode::Bag {
                Status::NotContained
            } else {
                Status::Contained
            };
            certify(tag, mode, &all, &keys, expected);
            for (x, y) in [
                (leaf(Some(1)), combine(&other, "unionAll", &all)),
                (leaf(Some(1)), combine(&all, "unionAll", &other)),
                (combine(&all, "except", &other), leaf(None)),
                (combine(&all, "inter", &other), leaf(None)),
                (combine(&other, "inter", &all), leaf(None)),
                (
                    combine(&all, "inter", &other),
                    combine(&other, "unionAll", &all),
                ),
                (
                    combine(&all, "except", &other),
                    combine(&other, "unionAll", &all),
                ),
                (leaf(None), combine(&all, "unionAll", &leaf(Some(2)))),
            ] {
                certify(tag, mode, &x, &y, Status::Contained);
            }
            for (x, y) in [
                (leaf(None), combine(&all, "inter", &leaf(Some(2)))),
                (leaf(None), combine(&all, "except", &leaf(Some(2)))),
                (combine(&all, "unionAll", &all), leaf(Some(2))),
            ] {
                certify(tag, mode, &x, &y, Status::NotContained);
            }
            let union = combine(&all, "union", &leaf(Some(2)));
            certify(tag, mode, &all, &union, expected);
        }
    }
}
