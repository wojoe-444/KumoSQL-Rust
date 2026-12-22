//! Applying a join plan keeps the meaning of the query: `to_sql` edits the original statement
//! (only FROM and WHERE are rewritten). Shapes whose joins cannot be reordered safely are refused.
//! Result bags are checked on the pure-Rust evaluator.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::joinorder::*;
use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};

fn int(i: i64) -> Value {
    Value::Int64(i)
}

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

/// `t` has duplicate and NULL values, `mc` links `t` to `c` several times, `c` has a NULL country.
fn database() -> Database {
    let mut db = Database::new();
    let t_rows: Vec<Vec<Value>> = (0..12)
        .map(|i| {
            vec![
                int(i),
                if i % 4 == 0 { Value::Null } else { int(i % 3) },
                int(i * 2),
            ]
        })
        .collect();
    db.add(
        "t",
        Table::new(
            vec![
                ("id".into(), EvalType::Int64),
                ("g".into(), EvalType::Int64),
                ("v".into(), EvalType::Int64),
            ],
            t_rows,
        ),
    );
    let mc_rows: Vec<Vec<Value>> = (0..30).map(|i| vec![int(i % 12), int(i % 5)]).collect();
    db.add(
        "mc",
        Table::new(
            vec![
                ("movie_id".into(), EvalType::Int64),
                ("company_id".into(), EvalType::Int64),
            ],
            mc_rows,
        ),
    );
    let c_rows: Vec<Vec<Value>> = vec![
        vec![int(0), text("us")],
        vec![int(1), text("fr")],
        vec![int(2), text("us")],
        vec![int(3), Value::Null],
        vec![int(4), text("de")],
    ];
    db.add(
        "c",
        Table::new(
            vec![
                ("id".into(), EvalType::Int64),
                ("country".into(), EvalType::String),
            ],
            c_rows,
        ),
    );
    db
}

/// The rows of a query, one text per row; sorted unless the query orders them.
fn rows(db: &Database, sql: &str, ordered: bool) -> Vec<String> {
    let result =
        evaluate(sql, db, &EvalOptions::default()).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut out: Vec<String> = result.rows.iter().map(|r| format!("{r:?}")).collect();
    if !ordered {
        out.sort();
    }
    out
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// Plans that join the relations in many different orders and shapes: the optimiser under
/// every ranking of the relations' sizes, and the greedy one.
fn plans(q: &JoinQuery) -> Vec<Plan> {
    let aliases = q.aliases();
    let mut out = Vec::new();
    let n = aliases.len();
    let mut perm: Vec<usize> = (0..n).collect();
    // every permutation of the sizes (heap's algorithm would do; n is tiny)
    fn permute(perm: &mut Vec<usize>, k: usize, all: &mut Vec<Vec<usize>>) {
        if k == perm.len() {
            all.push(perm.clone());
            return;
        }
        for i in k..perm.len() {
            perm.swap(k, i);
            permute(perm, k + 1, all);
            perm.swap(k, i);
        }
    }
    let mut all = Vec::new();
    permute(&mut perm, 0, &mut all);
    for sizes in all {
        let weight: BTreeMap<String, f64> = aliases
            .iter()
            .enumerate()
            .map(|(i, a)| (a.clone(), 10f64.powi(sizes[i] as i32 + 1)))
            .collect();
        let mut card = |s: &BTreeSet<String>| -> f64 {
            s.iter().map(|a| weight[a]).product::<f64>() / 7.0f64.powi(s.len() as i32 - 1)
        };
        out.push(optimize(q, &mut card, "cout").unwrap());
        out.push(greedy(q, &mut card, "hash").unwrap());
    }
    out
}

/// The query run as written and under every plan gives the same rows.
fn assert_same_under_every_plan(sql: &str, ordered: bool) -> BTreeSet<String> {
    let db = database();
    let q = parse_join_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let want = rows(&db, sql, ordered);
    assert!(
        !want.is_empty(),
        "{sql} returns nothing; the test would prove little"
    );
    let mut texts = BTreeSet::new();
    for plan in plans(&q) {
        let got = try_to_sql(&q, &plan).unwrap_or_else(|e| panic!("{sql} under {plan}: {e}"));
        assert_eq!(
            rows(&db, &got, ordered),
            want,
            "{sql}\n=> {got}\nunder {plan}"
        );
        assert_eq!(got, to_sql(&q, &plan));
        texts.insert(got);
    }
    texts
}

const CHAIN: &str = "FROM t JOIN mc ON t.id = mc.movie_id JOIN c ON mc.company_id = c.id";

#[test]
fn the_plans_really_reorder_the_joins() {
    let texts = assert_same_under_every_plan(&format!("SELECT t.id, c.country {CHAIN}"), false);
    assert!(texts.len() >= 3, "{texts:?}");
}

#[test]
fn distinct_is_kept() {
    let sql = format!("SELECT DISTINCT c.country {CHAIN}");
    let texts = assert_same_under_every_plan(&sql, false);
    assert!(texts.iter().all(|t| t.contains("DISTINCT")), "{texts:?}");
    let db = database();
    let plain = rows(&db, &format!("SELECT c.country {CHAIN}"), false);
    let distinct = rows(&db, &sql, false);
    assert!(distinct.len() < plain.len());
}

#[test]
fn a_predicate_with_unqualified_columns_stays_in_the_where_clause() {
    let sql =
        "SELECT t.id FROM t, mc, c WHERE t.id = mc.movie_id AND mc.company_id = c.id AND country = 'us'";
    let texts = assert_same_under_every_plan(sql, false);
    assert!(
        texts.iter().all(|t| t.contains("country = 'us'")),
        "{texts:?}"
    );
    // several relations, no qualifier at all
    let sql = "SELECT t.id FROM t, mc, c WHERE t.id = mc.movie_id AND mc.company_id = c.id AND v > company_id";
    assert_same_under_every_plan(sql, false);
}

#[test]
fn a_predicate_over_several_relations_stays_in_the_where_clause() {
    let sql = format!("SELECT t.id, mc.company_id {CHAIN} WHERE t.v > mc.company_id + c.id");
    assert_same_under_every_plan(&sql, false);
    // OR binds looser than the AND the predicates are joined with
    let sql = format!("SELECT t.id, mc.company_id {CHAIN} WHERE t.v > 15 OR mc.company_id = 2");
    assert_same_under_every_plan(&sql, false);
    let sql = format!(
        "SELECT t.id {CHAIN} WHERE (t.v > 15 OR mc.company_id = 2) AND (c.id < 3 OR c.country IS NULL)"
    );
    assert_same_under_every_plan(&sql, false);
}

#[test]
fn filters_written_in_an_inner_join_condition_are_kept() {
    let sql = "SELECT t.id FROM t JOIN mc ON t.id = mc.movie_id AND mc.company_id > 1 JOIN c ON mc.company_id = c.id AND c.country = 'us'";
    assert_same_under_every_plan(sql, false);
}

#[test]
fn rewrites_refuse_conditions_that_could_bind_to_a_later_relation() {
    for predicate in ["v > 1", "c.country = 'us'"] {
        let sql = format!("SELECT t.id FROM t JOIN mc ON t.id = mc.movie_id AND {predicate} JOIN c ON mc.company_id = c.id");
        let q = parse_join_query(&sql).unwrap();
        let plan = plans(&q).remove(0);
        let error = try_to_sql(&q, &plan).unwrap_err();
        assert!(error.contains("original join"), "{error}");
        assert_eq!(to_sql(&q, &plan), sql);
    }
}

#[test]
fn rewrites_refuse_volatile_predicates() {
    for sql in [
        format!("SELECT t.id {CHAIN} WHERE RAND() < 0.5"),
        format!("SELECT ANY_VALUE(t.v) {CHAIN}"),
        format!("SELECT APPROX_COUNT_DISTINCT(t.v) {CHAIN}"),
    ] {
        let q = parse_join_query(&sql).unwrap();
        let plan = plans(&q).remove(0);
        let error = try_to_sql(&q, &plan).unwrap_err();
        assert!(error.contains("volatile"), "{sql}: {error}");
        assert_eq!(to_sql(&q, &plan), sql);
    }
    // one value per query run is the same value under any join order
    let sql = format!("SELECT t.id {CHAIN} WHERE t.v > EXTRACT(YEAR FROM CURRENT_DATE())");
    let q = parse_join_query(&sql).unwrap();
    try_to_sql(&q, &plans(&q).remove(0)).unwrap();
}

#[test]
fn constant_predicates_are_kept() {
    let always = assert_same_under_every_plan(
        &format!("SELECT t.id {CHAIN} WHERE 1 = 1 AND t.v > 3"),
        false,
    );
    assert!(always.iter().all(|t| t.contains("1 = 1")), "{always:?}");
    // a constant that is false empties the result; dropping it would not
    let db = database();
    let sql = format!("SELECT t.id {CHAIN} WHERE 1 = 0");
    let q = parse_join_query(&sql).unwrap();
    assert!(rows(&db, &sql, false).is_empty());
    for plan in plans(&q) {
        let got = to_sql(&q, &plan);
        assert!(rows(&db, &got, false).is_empty(), "{got}");
        assert!(got.contains("1 = 0"), "{got}");
    }
}

#[test]
fn offset_is_kept() {
    let sql = format!(
        "SELECT t.id, mc.company_id {CHAIN} ORDER BY t.id, mc.company_id, c.id LIMIT 5 OFFSET 7"
    );
    let texts = assert_same_under_every_plan(&sql, true);
    assert!(texts.iter().all(|t| t.contains("OFFSET 7")), "{texts:?}");
}

#[test]
fn null_ordering_is_kept() {
    let sql =
        format!("SELECT t.g, t.id {CHAIN} ORDER BY t.g DESC NULLS LAST, t.id, mc.company_id, c.id");
    let texts = assert_same_under_every_plan(&sql, true);
    assert!(texts.iter().all(|t| t.contains("NULLS LAST")), "{texts:?}");
    let sql =
        format!("SELECT t.g, t.id {CHAIN} ORDER BY t.g ASC NULLS FIRST, t.id, mc.company_id, c.id");
    assert_same_under_every_plan(&sql, true);
}

#[test]
fn group_by_all_is_kept() {
    let sql = format!("SELECT c.country, COUNT(*) AS n {CHAIN} GROUP BY ALL");
    let texts = assert_same_under_every_plan(&sql, false);
    assert!(
        texts.iter().all(|t| t.contains("GROUP BY ALL")),
        "{texts:?}"
    );
}

#[test]
fn grouping_having_and_rollup_are_kept() {
    let sql = format!(
        "SELECT t.g, SUM(t.v) AS s {CHAIN} GROUP BY t.g HAVING SUM(t.v) > 10 ORDER BY t.g NULLS LAST"
    );
    assert_same_under_every_plan(&sql, true);
    let sql =
        format!("SELECT t.g, c.country, COUNT(*) AS n {CHAIN} GROUP BY ROLLUP (t.g, c.country)");
    let q = parse_join_query(&sql).unwrap();
    for plan in plans(&q) {
        assert!(to_sql(&q, &plan).contains("ROLLUP"), "{plan}");
    }
}

#[test]
fn schema_qualified_table_names_are_kept() {
    let sql = "SELECT t.id FROM proj.ds.t AS t, proj.ds.mc AS mc, ds.c WHERE t.id = mc.movie_id AND mc.company_id = c.id";
    let q = parse_join_query(sql).unwrap();
    assert_eq!(q.tables["c"], "c");
    for plan in plans(&q) {
        let got = to_sql(&q, &plan);
        for path in ["proj.ds.t", "proj.ds.mc", "ds.c"] {
            assert!(got.contains(path), "{path} lost: {got}");
        }
        assert!(kumosql_sql::parse_query(&got).is_ok(), "{got}");
    }
    // the evaluator knows the tables by their last name
    let db = database();
    let plain = "SELECT t.id FROM t, mc, c WHERE t.id = mc.movie_id AND mc.company_id = c.id";
    let first = plans(&q).remove(0);
    let got = to_sql(&q, &first);
    if let Ok(result) = evaluate(&got, &db, &EvalOptions::default()) {
        let mut have: Vec<String> = result.rows.iter().map(|r| format!("{r:?}")).collect();
        have.sort();
        assert_eq!(have, rows(&db, plain, false));
    }
}

#[test]
fn the_alias_and_select_list_are_kept() {
    let sql = "SELECT x.id AS movie, y.company_id FROM t AS x JOIN mc AS y ON x.id = y.movie_id";
    let texts = assert_same_under_every_plan(sql, false);
    assert!(texts.iter().all(|t| t.contains("AS movie")), "{texts:?}");
}

#[test]
fn star_is_refused_when_the_plan_would_reorder_its_columns() {
    let sql = "SELECT * FROM t JOIN mc ON t.id = mc.movie_id";
    let q = parse_join_query(sql).unwrap();
    let in_order = optimize(&q, &mut |s| s.len() as f64, "cout").unwrap();
    // t first, as written
    let (mut kept, mut swapped) = (0, 0);
    for plan in plans(&q) {
        match try_to_sql(&q, &plan) {
            Ok(got) => {
                kept += 1;
                assert_eq!(
                    rows(&database(), &got, false),
                    rows(&database(), sql, false),
                    "{got}"
                );
            }
            Err(e) => {
                swapped += 1;
                assert!(e.contains("SELECT *"), "{e}");
                // the safe answer: the query unchanged
                assert_eq!(to_sql(&q, &plan), q.sql);
            }
        }
    }
    assert!(kept > 0 && swapped > 0, "{kept} {swapped} {in_order}");
    // `t.*` does not depend on the order
    assert_same_under_every_plan(
        "SELECT t.*, mc.company_id FROM t JOIN mc ON t.id = mc.movie_id",
        false,
    );
}

#[test]
fn shapes_that_cannot_be_reordered_are_refused_when_parsing() {
    let refused = |sql: &str, why: &str| {
        let err = parse_join_query(sql).expect_err(sql);
        assert!(err.contains(why), "{sql}: {err}");
    };
    refused(
        "SELECT t.id FROM t LEFT JOIN mc ON t.id = mc.movie_id",
        "outer joins",
    );
    refused(
        "SELECT t.id FROM t RIGHT OUTER JOIN mc ON t.id = mc.movie_id",
        "outer joins",
    );
    refused(
        "SELECT t.id FROM t FULL JOIN mc ON t.id = mc.movie_id",
        "outer joins",
    );
    refused("SELECT t.id FROM t JOIN mc USING (id)", "USING");
    refused("SELECT t.id FROM t NATURAL JOIN mc", "NATURAL");
    refused(
        "SELECT t.id FROM t JOIN (SELECT 1 AS id) AS d ON t.id = d.id",
        "derived tables",
    );
    refused(
        "WITH w AS (SELECT 1 AS id) SELECT t.id FROM t JOIN w ON t.id = w.id",
        "plain SELECT",
    );
    refused(
        "SELECT t.id FROM t UNION ALL SELECT mc.movie_id FROM mc",
        "only SELECT",
    );
    refused("SELECT 1 FROM t AS x, mc AS x", "used twice");
    // the first inner join of a chain is fine, an outer one later is not
    refused(
        "SELECT t.id FROM t JOIN mc ON t.id = mc.movie_id LEFT JOIN c ON mc.company_id = c.id",
        "outer joins",
    );
}

#[test]
fn a_plan_that_does_not_belong_to_the_query_is_not_applied() {
    let sql = format!("SELECT t.id {CHAIN}");
    let q = parse_join_query(&sql).unwrap();
    let other = parse_join_query("SELECT t.id FROM t JOIN mc ON t.id = mc.movie_id").unwrap();
    let plan = optimize(&other, &mut |s| s.len() as f64, "cout").unwrap();
    assert!(try_to_sql(&q, &plan).is_err());
    assert_eq!(to_sql(&q, &plan), q.sql);
    // a contracted query is not text that can be rewritten
    let contracted = contract(&q, &set(&["t", "mc"]));
    let p = optimize(&contracted, &mut |s| s.len() as f64, "cout").unwrap();
    assert!(try_to_sql(&contracted, &p).is_err());
}
