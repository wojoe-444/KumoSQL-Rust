//! Small examples with answers worked out by hand from BigQuery's documented semantics,
//! before running anything. Each runs through the model and through `kumosql-eval`.

use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};
use rule_research::model::{Bag, Eval, V};
use rule_research::rules::{pairs, Pair};

fn pair(id: &str) -> Pair {
    pairs()
        .into_iter()
        .find(|p| p.id == id)
        .expect("known pair")
}

fn rows(r: &[&[V]]) -> Bag {
    r.iter().map(|r| r.to_vec()).collect()
}

fn eval_rows(pair: &Pair, db: &[Bag], sql: &str) -> Bag {
    let domains = (pair.tables)();
    let db = Database::with_tables(domains.iter().zip(db).map(|(d, rows)| {
        let columns: Vec<(&str, &str)> = d.columns.iter().map(|(c, _)| (*c, "INT64")).collect();
        let rows = rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.map_or(Value::Null, Value::Int64))
                    .collect()
            })
            .collect();
        (
            d.name,
            Table::with_types(&columns, rows).expect("INT64 table"),
        )
    }));
    let result = evaluate(sql, &db, &EvalOptions::default()).expect("evaluates");
    let mut out: Bag = result
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Int64(i) => Some(*i),
                    Value::Null => None,
                    other => panic!("unexpected result in an INT64 example: {other:?}"),
                })
                .collect()
        })
        .collect();
    out.sort();
    out
}

/// Both sides, model and evaluator, against the hand-written answers.
fn expect(id: &str, db: &[Bag], original: Bag, rewrite: Bag) {
    let p = pair(id);
    let (left_sql, right_sql) = p.sql.expect("SQL spelling");
    for (side, model, sql, want) in [
        ("original", (p.left)(db), left_sql, original),
        ("rewrite", (p.right)(db), right_sql, rewrite),
    ] {
        let mut want = want;
        want.sort();
        let got = eval_rows(&p, db, sql);
        match model {
            Eval::Rows(m) => assert_eq!(m, want, "{id} {side}: model"),
            Eval::Outcomes(m) => assert!(m.contains(&want), "{id} {side}: model allows {m:?}"),
            other => panic!("{id} {side}: model returned {other:?}"),
        }
        assert_eq!(got, want, "{id} {side}: kumosql-eval");
    }
}

const N: V = None;
fn s(i: i64) -> V {
    Some(i)
}

#[test]
fn a_key_filter_moves_below_the_grouping() {
    // Group 1 has rows 10 and 20. Groups 2 and NULL fail k = 1 either way.
    let t = rows(&[&[s(1), s(10)], &[s(1), s(20)], &[s(2), s(5)], &[N, s(7)]]);
    expect(
        "FA-1",
        &[t],
        rows(&[&[s(1), s(2), s(30)]]),
        rows(&[&[s(1), s(2), s(30)]]),
    );
}

#[test]
fn a_rollup_grand_total_escapes_the_pushed_filter() {
    // Original: (1, 1), (2, 1), (NULL, 2); HAVING k = 1 keeps (1, 1).
    // Rewrite: only row 1 remains, so ROLLUP gives (1, 1) and the grand total (NULL, 1).
    let t = rows(&[&[s(1), s(0)], &[s(2), s(0)]]);
    expect(
        "FA-5",
        &[t],
        rows(&[&[s(1), s(1)]]),
        rows(&[&[s(1), s(1)], &[N, s(1)]]),
    );
}

#[test]
fn a_left_join_under_a_distinct_aggregate_is_removable_but_not_under_count() {
    // Key 1 matches two rows of u, so each of its t rows appears twice.
    let t = rows(&[&[s(1), s(10)], &[s(1), s(10)], &[s(2), N]]);
    let u = rows(&[&[s(1), s(0)], &[s(1), s(1)]]);
    let db = [t, u];
    // COUNT(DISTINCT v): {10} for key 1, nothing non-NULL for key 2.
    let distinct = rows(&[&[s(1), s(1)], &[s(2), s(0)]]);
    expect("AJR-1", &db, distinct.clone(), distinct);
    // COUNT(*): 2 rows x 2 matches = 4 against 2. Key 2 is padded once.
    expect(
        "AJR-4",
        &db,
        rows(&[&[s(1), s(4)], &[s(2), s(1)]]),
        rows(&[&[s(1), s(2)], &[s(2), s(1)]]),
    );
}

#[test]
fn an_on_condition_of_the_preserved_side_is_not_a_filter() {
    // t.v = 1 is FALSE, so the ON match fails and LEFT JOIN pads the row. Filtering t first
    // removes it.
    let db = [rows(&[&[s(1), s(0)]]), rows(&[&[s(1), s(5)]])];
    expect("FJ-4", &db, rows(&[&[s(1), s(0), N]]), rows(&[]));
}

#[test]
fn a_partial_minimum_is_not_a_partial_sum() {
    // (1, 1) has two rows, 3 and 4. SUM over k = 1 is 17; MIN per (k, g) gives 3 + 10.
    let r = rows(&[
        &[s(1), s(1), s(3)],
        &[s(1), s(1), s(4)],
        &[s(1), s(2), s(10)],
    ]);
    expect(
        "TP-2",
        &[r],
        rows(&[&[s(1), s(17)]]),
        rows(&[&[s(1), s(13)]]),
    );
}

#[test]
fn a_conditional_sum_without_a_matching_row_is_zero_or_null() {
    // No row has k = 1: SUM(IF(k = 1, v, 0)) adds one 0, SUM(IF(k = 1, v, NULL)) sees
    // only NULL.
    expect(
        "CA-1",
        &[rows(&[&[s(2), s(5)]])],
        rows(&[&[s(0)]]),
        rows(&[&[N]]),
    );
    // Over no rows, COUNTIF is 0 and SUM is NULL.
    expect("CA-3", &[rows(&[])], rows(&[&[s(0)]]), rows(&[&[N]]));
}

#[test]
fn an_offset_pushed_below_an_outer_join_is_applied_twice() {
    // Three unmatched rows: the original skips one and keeps one. The rewrite keeps one
    // row of t, then skips it.
    let t = rows(&[&[s(0), s(0)], &[s(1), s(0)], &[s(1), s(0)]]);
    let p = pair("LO-1");
    let db = [t, rows(&[])];
    let (left_sql, right_sql) = p.sql.unwrap();
    assert_eq!(eval_rows(&p, &db, left_sql).len(), 1);
    assert_eq!(eval_rows(&p, &db, right_sql).len(), 0);
    match ((p.left)(&db), (p.right)(&db)) {
        (Eval::Outcomes(l), Eval::Outcomes(r)) => {
            assert!(l.iter().all(|b| b.len() == 1) && l.len() == 2, "{l:?}");
            assert_eq!(
                r.into_iter().collect::<Vec<_>>(),
                vec![Vec::<Vec<V>>::new()]
            );
        }
        other => panic!("{other:?}"),
    }
}
