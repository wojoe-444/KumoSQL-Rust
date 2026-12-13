//! The sampled identities. Each [`Pair`] is an original query and a rewrite, written twice:
//! as BigQuery SQL over synthetic tables, and as model queries. Every SQL text and example
//! here was written for this experiment. Nothing is copied from an upstream file.
//!
//! Tables, all `INT64`: `t(k, v)`, `u(k, w)`, `r(k, g, v)`, `rk(k, g, v)` (the same shape as
//! `r`, used where `(k, g)` is assumed unique), and `f(x)` (model only).

use std::collections::BTreeSet;

use crate::model::*;

/// How a pair relates to the upstream rule it samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Every sufficient premise holds. Expected to agree in the bound.
    Guarded,
    /// One premise relaxed, expecting agreement anyway: the premise is sufficient but, in
    /// the bound, not necessary.
    Probe(&'static str),
    /// One premise dropped. Expected to disagree, with a smallest witness.
    Dropped(&'static str),
    /// Premises hold, but a runtime error tells the sides apart.
    Errors(&'static str),
}

pub struct Pair {
    pub id: &'static str,
    /// The README section and the upstream locations it samples.
    pub family: &'static str,
    pub role: Role,
    /// BigQuery spelling: original, rewrite. `None` when `INT64` cannot express it.
    pub sql: Option<(&'static str, &'static str)>,
    pub tables: fn() -> Vec<TableDomain>,
    /// Databases that break this predicate are skipped and counted.
    pub premise: Option<fn(&[Bag]) -> bool>,
    pub left: fn(&[Bag]) -> Eval,
    pub right: fn(&[Bag]) -> Eval,
}

const MAX: i64 = i64::MAX;
const NULL: V = None;

fn table(name: &'static str, columns: &[(&'static str, &[V])], max_rows: usize) -> TableDomain {
    TableDomain {
        name,
        columns: columns.iter().map(|(c, d)| (*c, d.to_vec())).collect(),
        max_rows,
    }
}

const KEYS: &[V] = &[NULL, Some(0), Some(1)];
const SMALL: &[V] = &[NULL, Some(0), Some(1)];

fn ok(t: T) -> R<T> {
    Ok(t)
}

// ================================================================ filter–aggregate transpose

const FA: &str = "filter-aggregate: Calcite FilterAggregateTransposeRule; SQLSolver calcite_tests pairs 76, 88, 114, 208";

fn fa_tables() -> Vec<TableDomain> {
    // MAX makes SUM overflow with two rows.
    vec![table(
        "t",
        &[("k", KEYS), ("v", &[NULL, Some(1), Some(MAX)])],
        3,
    )]
}

fn fa_small() -> Vec<TableDomain> {
    vec![table("t", &[("k", KEYS), ("v", SMALL)], 3)]
}

fn count_sum(g: &[Row]) -> R<Row> {
    Ok(vec![count_star(g), sum(g.iter().map(|r| r[1]))?])
}

fn count_only(g: &[Row]) -> R<Row> {
    Ok(vec![count_star(g)])
}

fn key0(r: &Row) -> Row {
    vec![r[0]]
}

fn fa1_left(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, count_sum).and_then(|g| filter(&g, |r| ok(eq(r[0], Some(1))))))
}

fn fa1_right(db: &[Bag]) -> Eval {
    Eval::of(filter(&db[0], |r| ok(eq(r[0], Some(1)))).and_then(|t| group_by(&t, key0, count_sum)))
}

fn is_null(v: V) -> T {
    Some(v.is_none())
}

fn fa1n_left(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, count_sum).and_then(|g| filter(&g, |r| ok(is_null(r[0])))))
}

fn fa1n_right(db: &[Bag]) -> Eval {
    Eval::of(filter(&db[0], |r| ok(is_null(r[0]))).and_then(|t| group_by(&t, key0, count_sum)))
}

fn fa2_left(db: &[Bag]) -> Eval {
    // the single global row, then HAVING FALSE
    let rows = vec![vec![count_star(&db[0])]];
    Eval::of(filter(&rows, |_| ok(Some(false))))
}

fn fa2_right(db: &[Bag]) -> Eval {
    Eval::of(filter(&db[0], |_| ok(Some(false))).map(|t| vec![vec![count_star(&t)]]))
}

fn fa3_left(db: &[Bag]) -> Eval {
    let grouped = group_by(&db[0], key0, |g| {
        Ok(vec![count_star(g), max(g.iter().map(|r| r[1]))])
    });
    Eval::of(
        grouped
            .and_then(|g| filter(&g, |r| ok(gt(r[2], Some(0)))))
            .map(|g| g.into_iter().map(|r| vec![r[0], r[1]]).collect()),
    )
}

fn fa3_right(db: &[Bag]) -> Eval {
    Eval::of(filter(&db[0], |r| ok(gt(r[1], Some(0)))).and_then(|t| group_by(&t, key0, count_only)))
}

/// `GROUP BY ROLLUP (k)` with COUNT(*). Whether BigQuery emits the grand-total row over an
/// empty input was not established from its documentation, so that input is unmodelled.
fn rollup_count(rows: &[Row]) -> Result<Bag, Eval> {
    if rows.is_empty() {
        return Err(Eval::Unmodelled("ROLLUP over an empty input"));
    }
    let mut out = group_by(rows, key0, count_only).map_err(|e| Eval::Error(e.0))?;
    out.push(vec![NULL, count_star(rows)]);
    Ok(out)
}

fn fa4_left(db: &[Bag]) -> Eval {
    match rollup_count(&db[0]) {
        Ok(g) => Eval::of(filter(&g, |r| ok(eq(r[0], Some(1))))),
        Err(e) => e,
    }
}

fn fa4_right(db: &[Bag]) -> Eval {
    let t = filter(&db[0], |r| ok(eq(r[0], Some(1)))).expect("total predicate");
    match rollup_count(&t) {
        Ok(g) => Eval::rows(g),
        Err(e) => e,
    }
}

fn fa5_tables() -> Vec<TableDomain> {
    // x and -x fall in one group, as -0.0 and 0.0 do for FLOAT64, or 'a' and 'A' under
    // COLLATE 'und:ci'. The predicate `x > 0` tells them apart.
    vec![table("f", &[("x", &[Some(-1), Some(0), Some(1)])], 3)]
}

/// GROUP BY a class of `x`, reporting one member `x` and COUNT(*). Which member BigQuery
/// reports is unspecified. The model takes the least one.
fn by_class(rows: &[Row]) -> Bag {
    groups(rows, |r| r[0].map(i64::abs))
        .into_iter()
        .map(|(_, members)| vec![min(members.iter().map(|r| r[0])), count_star(&members)])
        .collect()
}

fn fa5_left(db: &[Bag]) -> Eval {
    Eval::of(filter(&by_class(&db[0]), |r| ok(gt(r[0], Some(0)))))
}

fn fa5_right(db: &[Bag]) -> Eval {
    Eval::of(filter(&db[0], |r| ok(gt(r[0], Some(0)))).map(|t| by_class(&t)))
}

// ================================================================ aggregate–join removal

const AJR: &str = "aggregate-join removal: Calcite AggregateJoinRemoveRule; SQLSolver calcite_tests pair 215; Lean Count.countDistinctRemoveLeft";

fn ajr_tables() -> Vec<TableDomain> {
    vec![
        table("t", &[("k", KEYS), ("v", SMALL)], 2),
        table("u", &[("k", KEYS), ("w", &[Some(0), Some(1)])], 2),
    ]
}

fn on_keys(l: &Row, r: &Row) -> R<T> {
    Ok(eq(l[0], r[0]))
}

fn joined_left(db: &[Bag]) -> R<Bag> {
    Ok(left_join(&db[0], &db[1], on_keys)?
        .iter()
        .map(|j| flatten(j, 2))
        .collect())
}

fn count_distinct_v(g: &[Row]) -> R<Row> {
    Ok(vec![count_distinct(g.iter().map(|r| r[1]))])
}

fn ajr1_left(db: &[Bag]) -> Eval {
    Eval::of(joined_left(db).and_then(|j| group_by(&j, key0, count_distinct_v)))
}

fn ajr1_right(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, count_distinct_v))
}

fn ajr2_left(db: &[Bag]) -> Eval {
    Eval::of(joined_left(db).and_then(|j| group_by(&j, key0, |_| Ok(vec![]))))
}

fn ajr2_right(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, |_| Ok(vec![])))
}

fn min_max_v(g: &[Row]) -> R<Row> {
    Ok(vec![
        min(g.iter().map(|r| r[1])),
        max(g.iter().map(|r| r[1])),
    ])
}

fn ajr3_left(db: &[Bag]) -> Eval {
    Eval::of(joined_left(db).and_then(|j| group_by(&j, key0, min_max_v)))
}

fn ajr3_right(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, min_max_v))
}

fn ajr4_left(db: &[Bag]) -> Eval {
    Eval::of(joined_left(db).and_then(|j| group_by(&j, key0, count_only)))
}

fn ajr4_right(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, count_only))
}

fn ajr5_left(db: &[Bag]) -> Eval {
    let joined = inner_join(&db[0], &db[1], on_keys)
        .map(|j| j.iter().map(|j| flatten(j, 2)).collect::<Bag>());
    Eval::of(joined.and_then(|j| group_by(&j, key0, count_distinct_v)))
}

fn ajr6_left(db: &[Bag]) -> Eval {
    let joined = left_join(&db[0], &db[1], |l, r| Ok(eq(l[0], div(Some(1), r[1])?)));
    Eval::of(joined.and_then(|j| {
        let flat: Bag = j.iter().map(|j| flatten(j, 2)).collect();
        group_by(&flat, key0, count_distinct_v)
    }))
}

// ================================================================ filter–join placement

const FJ: &str =
    "filter-join placement: Calcite FilterJoinRule and JoinRelType.canPush*; Lean FilterPush";

fn fj_tables() -> Vec<TableDomain> {
    vec![
        table("t", &[("k", KEYS), ("v", SMALL)], 2),
        table("u", &[("k", KEYS), ("w", SMALL)], 2),
    ]
}

/// `t.k, t.v, u.w` of each joined row.
fn project_kvw(rows: Vec<Joined>) -> Bag {
    rows.iter()
        .map(|j| vec![j.0[0], j.0[1], right_col(j, 1)])
        .collect()
}

fn fj1_left(db: &[Bag]) -> Eval {
    let j =
        left_join(&db[0], &db[1], on_keys).and_then(|j| filter(&j, |j| ok(eq(j.0[1], Some(1)))));
    Eval::of(j.map(project_kvw))
}

fn fj1_right(db: &[Bag]) -> Eval {
    let t = filter(&db[0], |r| ok(eq(r[1], Some(1))));
    Eval::of(
        t.and_then(|t| left_join(&t, &db[1], on_keys))
            .map(project_kvw),
    )
}

fn fj2_left(db: &[Bag]) -> Eval {
    let j = left_join(&db[0], &db[1], |l, r| {
        Ok(and(eq(l[0], r[0]), eq(r[1], Some(1))))
    });
    Eval::of(j.map(project_kvw))
}

fn fj2_right(db: &[Bag]) -> Eval {
    let u = filter(&db[1], |r| ok(eq(r[1], Some(1))));
    Eval::of(
        u.and_then(|u| left_join(&db[0], &u, on_keys))
            .map(project_kvw),
    )
}

fn fj3_left(db: &[Bag]) -> Eval {
    let j = left_join(&db[0], &db[1], on_keys)
        .and_then(|j| filter(&j, |j| ok(eq(right_col(j, 1), Some(1)))));
    Eval::of(j.map(project_kvw))
}

fn fj4_left(db: &[Bag]) -> Eval {
    let j = left_join(&db[0], &db[1], |l, r| {
        Ok(and(eq(l[0], r[0]), eq(l[1], Some(1))))
    });
    Eval::of(j.map(project_kvw))
}

fn fj5_left(db: &[Bag]) -> Eval {
    let j = left_join(&db[0], &db[1], |l, r| {
        Ok(and(eq(l[0], r[0]), eq(div(Some(1), r[1])?, Some(1))))
    });
    Eval::of(j.map(project_kvw))
}

fn fj5_right(db: &[Bag]) -> Eval {
    let u = filter(&db[1], |r| Ok(eq(div(Some(1), r[1])?, Some(1))));
    Eval::of(
        u.and_then(|u| left_join(&db[0], &u, on_keys))
            .map(project_kvw),
    )
}

// ================================================================ two-phase aggregation

const TP: &str = "two-phase aggregation: VeriEQL Calcite benchmark index 326; Calcite AggregateJoinTransposeRule splitting";

fn tp_tables(name: &'static str) -> Vec<TableDomain> {
    vec![table(
        name,
        &[
            ("k", &[Some(0), Some(1)]),
            ("g", &[Some(0), Some(1)]),
            ("v", &[NULL, Some(1), Some(2)]),
        ],
        3,
    )]
}

fn tp_r() -> Vec<TableDomain> {
    tp_tables("r")
}

fn tp_rk() -> Vec<TableDomain> {
    tp_tables("rk")
}

fn tp_overflow() -> Vec<TableDomain> {
    vec![table(
        "r",
        &[
            ("k", &[Some(0)]),
            ("g", &[Some(0), Some(1)]),
            ("v", &[Some(-1), Some(1), Some(MAX)]),
        ],
        3,
    )]
}

fn sum_v(g: &[Row]) -> R<Row> {
    Ok(vec![sum(g.iter().map(|r| r[2]))?])
}

fn tp_left(db: &[Bag]) -> Eval {
    Eval::of(group_by(&db[0], key0, sum_v))
}

/// `SUM(p)` over `(k, g)` partials `p = partial(v)`.
fn two_phase(db: &[Bag], partial: fn(&[Row]) -> R<V>) -> Eval {
    let inner = group_by(&db[0], |r| vec![r[0], r[1]], |g| Ok(vec![partial(g)?]));
    Eval::of(inner.and_then(|p| group_by(&p, key0, sum_v)))
}

fn tp1_right(db: &[Bag]) -> Eval {
    two_phase(db, |g| sum(g.iter().map(|r| r[2])))
}

fn tp2_right(db: &[Bag]) -> Eval {
    two_phase(db, |g| Ok(min(g.iter().map(|r| r[2]))))
}

fn unique_kg(db: &[Bag]) -> bool {
    let keys: BTreeSet<(V, V)> = db[0].iter().map(|r| (r[0], r[1])).collect();
    keys.len() == db[0].len()
}

// ================================================================ conditional aggregation

const CA: &str =
    "conditional aggregation: VeriEQL Calcite benchmark index 13 (aggregate FILTER versus CASE)";

fn ca_tables() -> Vec<TableDomain> {
    vec![table("t", &[("k", KEYS), ("v", SMALL)], 3)]
}

/// `IF(k = 1, then, otherwise)`: UNKNOWN takes the `otherwise` branch.
fn if_k1(r: &Row, then: V, otherwise: V) -> V {
    if holds(eq(r[0], Some(1))) {
        then
    } else {
        otherwise
    }
}

fn one(v: V) -> Eval {
    Eval::rows(vec![vec![v]])
}

fn ca1_left(db: &[Bag]) -> Eval {
    Eval::of(sum(db[0].iter().map(|r| if_k1(r, r[1], Some(0)))).map(|v| vec![vec![v]]))
}

fn ca1_right(db: &[Bag]) -> Eval {
    Eval::of(sum(db[0].iter().map(|r| if_k1(r, r[1], NULL))).map(|v| vec![vec![v]]))
}

fn some_k1_with_v(db: &[Bag]) -> bool {
    db[0].iter().any(|r| r[0] == Some(1) && r[1].is_some())
}

fn countif_k1(db: &[Bag]) -> Eval {
    one(count(db[0].iter().map(|r| if_k1(r, Some(1), NULL))))
}

fn ca3_right(db: &[Bag]) -> Eval {
    Eval::of(sum(db[0].iter().map(|r| if_k1(r, Some(1), Some(0)))).map(|v| vec![vec![v]]))
}

// ================================================================ LIMIT through an outer join

const LO: &str = "limit through an outer join: VeriEQL Calcite benchmark index 166; Calcite SortJoinTransposeRule";

fn lo_tables() -> Vec<TableDomain> {
    vec![
        table("t", &[("k", &[Some(0), Some(1)]), ("v", &[Some(0)])], 3),
        table(
            "u",
            &[("k", &[Some(0), Some(1)]), ("w", &[Some(0), Some(1)])],
            2,
        ),
    ]
}

/// `t.k, u.w` of `u RIGHT JOIN t ON u.k = t.k`, written as `t LEFT JOIN u`.
fn lo_join(t: &[Row], u: &[Row]) -> Bag {
    left_join(t, u, on_keys)
        .expect("total predicate")
        .iter()
        .map(|j| vec![j.0[0], right_col(j, 1)])
        .collect()
}

fn lo_left(db: &[Bag]) -> Eval {
    Eval::Outcomes(limit_offset(&lo_join(&db[0], &db[1]), 1, 1))
}

fn lo_pushed(db: &[Bag], inner_limit: usize, inner_offset: usize) -> Eval {
    let mut out = BTreeSet::new();
    for t in limit_offset(&db[0], inner_limit, inner_offset) {
        out.extend(limit_offset(&lo_join(&t, &db[1]), 1, 1));
    }
    Eval::Outcomes(out)
}

fn lo1_right(db: &[Bag]) -> Eval {
    lo_pushed(db, 1, 1)
}

fn lo2_right(db: &[Bag]) -> Eval {
    lo_pushed(db, 2, 0)
}

// ================================================================ the list

pub fn pairs() -> Vec<Pair> {
    let ajr_right_sql = "SELECT k, COUNT(DISTINCT v) AS d FROM t GROUP BY k";
    let fj_pushed_left =
        "SELECT l.k, l.v, u.w FROM (SELECT * FROM t WHERE v = 1) AS l LEFT JOIN u ON l.k = u.k";
    let fj_pushed_right =
        "SELECT t.k, t.v, p.w FROM t LEFT JOIN (SELECT * FROM u WHERE w = 1) AS p ON t.k = p.k";
    let tp_sum = "SELECT k, SUM(v) AS s FROM r GROUP BY k";
    let tp_sum_sum =
        "SELECT k, SUM(p) AS s FROM (SELECT k, g, SUM(v) AS p FROM r GROUP BY k, g) GROUP BY k";
    let ca_zero = "SELECT SUM(IF(k = 1, v, 0)) AS s FROM t";
    let ca_null = "SELECT SUM(IF(k = 1, v, NULL)) AS s FROM t";
    let lo_original = "SELECT t.k, u.w FROM u RIGHT JOIN t ON u.k = t.k LIMIT 1 OFFSET 1";
    vec![
        Pair {
            id: "FA-1",
            family: FA,
            role: Role::Guarded,
            sql: Some((
                "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM t GROUP BY k HAVING k = 1",
                "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM t WHERE k = 1 GROUP BY k",
            )),
            tables: fa_tables,
            premise: None,
            left: fa1_left,
            right: fa1_right,
        },
        Pair {
            id: "FA-2",
            family: FA,
            role: Role::Guarded,
            sql: Some((
                "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM t GROUP BY k HAVING k IS NULL",
                "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM t WHERE k IS NULL GROUP BY k",
            )),
            tables: fa_tables,
            premise: None,
            left: fa1n_left,
            right: fa1n_right,
        },
        Pair {
            id: "FA-3",
            family: FA,
            role: Role::Dropped("the aggregate has a group key"),
            sql: Some((
                "SELECT COUNT(*) AS n FROM t HAVING FALSE",
                "SELECT COUNT(*) AS n FROM t WHERE FALSE",
            )),
            tables: fa_small,
            premise: None,
            left: fa2_left,
            right: fa2_right,
        },
        Pair {
            id: "FA-4",
            family: FA,
            role: Role::Dropped("the filter reads only group keys"),
            sql: Some((
                "SELECT k, COUNT(*) AS n FROM t GROUP BY k HAVING MAX(v) > 0",
                "SELECT k, COUNT(*) AS n FROM t WHERE v > 0 GROUP BY k",
            )),
            tables: fa_small,
            premise: None,
            left: fa3_left,
            right: fa3_right,
        },
        Pair {
            id: "FA-5",
            family: FA,
            role: Role::Dropped("every grouping set contains the filtered keys"),
            sql: Some((
                "SELECT k, COUNT(*) AS n FROM t GROUP BY ROLLUP (k) HAVING k = 1",
                "SELECT k, COUNT(*) AS n FROM t WHERE k = 1 GROUP BY ROLLUP (k)",
            )),
            tables: fa_small,
            premise: None,
            left: fa4_left,
            right: fa4_right,
        },
        Pair {
            id: "FA-6",
            family: FA,
            role: Role::Dropped("the filter respects grouping equality"),
            sql: None,
            tables: fa5_tables,
            premise: None,
            left: fa5_left,
            right: fa5_right,
        },
        Pair {
            id: "AJR-1",
            family: AJR,
            role: Role::Guarded,
            sql: Some((
                "SELECT t.k, COUNT(DISTINCT t.v) AS d FROM t LEFT JOIN u ON t.k = u.k GROUP BY t.k",
                ajr_right_sql,
            )),
            tables: ajr_tables,
            premise: None,
            left: ajr1_left,
            right: ajr1_right,
        },
        Pair {
            id: "AJR-2",
            family: AJR,
            role: Role::Guarded,
            sql: Some(("SELECT DISTINCT t.k FROM t LEFT JOIN u ON t.k = u.k", "SELECT DISTINCT k FROM t")),
            tables: ajr_tables,
            premise: None,
            left: ajr2_left,
            right: ajr2_right,
        },
        Pair {
            id: "AJR-3",
            family: AJR,
            role: Role::Probe("every aggregate is DISTINCT (MIN and MAX ignore duplicates)"),
            sql: Some((
                "SELECT t.k, MIN(t.v) AS lo, MAX(t.v) AS hi FROM t LEFT JOIN u ON t.k = u.k GROUP BY t.k",
                "SELECT k, MIN(v) AS lo, MAX(v) AS hi FROM t GROUP BY k",
            )),
            tables: ajr_tables,
            premise: None,
            left: ajr3_left,
            right: ajr3_right,
        },
        Pair {
            id: "AJR-4",
            family: AJR,
            role: Role::Dropped("every aggregate ignores duplicates"),
            sql: Some((
                "SELECT t.k, COUNT(*) AS n FROM t LEFT JOIN u ON t.k = u.k GROUP BY t.k",
                "SELECT k, COUNT(*) AS n FROM t GROUP BY k",
            )),
            tables: ajr_tables,
            premise: None,
            left: ajr4_left,
            right: ajr4_right,
        },
        Pair {
            id: "AJR-5",
            family: AJR,
            role: Role::Dropped("the join preserves every row of the read side (LEFT, not INNER)"),
            sql: Some((
                "SELECT t.k, COUNT(DISTINCT t.v) AS d FROM t JOIN u ON t.k = u.k GROUP BY t.k",
                ajr_right_sql,
            )),
            tables: ajr_tables,
            premise: None,
            left: ajr5_left,
            right: ajr1_right,
        },
        Pair {
            id: "AJR-6",
            family: AJR,
            role: Role::Errors("the removed ON condition can fail"),
            sql: Some((
                "SELECT t.k, COUNT(DISTINCT t.v) AS d FROM t LEFT JOIN u ON t.k = DIV(1, u.w) GROUP BY t.k",
                ajr_right_sql,
            )),
            tables: ajr_tables,
            premise: None,
            left: ajr6_left,
            right: ajr1_right,
        },
        Pair {
            id: "FJ-1",
            family: FJ,
            role: Role::Guarded,
            sql: Some(("SELECT t.k, t.v, u.w FROM t LEFT JOIN u ON t.k = u.k WHERE t.v = 1", fj_pushed_left)),
            tables: fj_tables,
            premise: None,
            left: fj1_left,
            right: fj1_right,
        },
        Pair {
            id: "FJ-2",
            family: FJ,
            role: Role::Guarded,
            sql: Some(("SELECT t.k, t.v, u.w FROM t LEFT JOIN u ON t.k = u.k AND u.w = 1", fj_pushed_right)),
            tables: fj_tables,
            premise: None,
            left: fj2_left,
            right: fj2_right,
        },
        Pair {
            id: "FJ-3",
            family: FJ,
            role: Role::Dropped("a WHERE conjunct moves only into the preserved side"),
            sql: Some(("SELECT t.k, t.v, u.w FROM t LEFT JOIN u ON t.k = u.k WHERE u.w = 1", fj_pushed_right)),
            tables: fj_tables,
            premise: None,
            left: fj3_left,
            right: fj2_right,
        },
        Pair {
            id: "FJ-4",
            family: FJ,
            role: Role::Dropped("an ON conjunct moves only into the NULL-supplying side"),
            sql: Some(("SELECT t.k, t.v, u.w FROM t LEFT JOIN u ON t.k = u.k AND t.v = 1", fj_pushed_left)),
            tables: fj_tables,
            premise: None,
            left: fj4_left,
            right: fj1_right,
        },
        Pair {
            id: "FJ-5",
            family: FJ,
            role: Role::Errors("the moved ON conjunct can fail"),
            sql: Some((
                "SELECT t.k, t.v, u.w FROM t LEFT JOIN u ON t.k = u.k AND DIV(1, u.w) = 1",
                "SELECT t.k, t.v, p.w FROM t LEFT JOIN (SELECT * FROM u WHERE DIV(1, w) = 1) AS p ON t.k = p.k",
            )),
            tables: fj_tables,
            premise: None,
            left: fj5_left,
            right: fj5_right,
        },
        Pair {
            id: "TP-1",
            family: TP,
            role: Role::Guarded,
            sql: Some((tp_sum, tp_sum_sum)),
            tables: tp_r,
            premise: None,
            left: tp_left,
            right: tp1_right,
        },
        Pair {
            id: "TP-2",
            family: TP,
            role: Role::Dropped("(k, g) is unique, so each partial group has one row"),
            sql: Some((tp_sum, "SELECT k, SUM(p) AS s FROM (SELECT k, g, MIN(v) AS p FROM r GROUP BY k, g) GROUP BY k")),
            tables: tp_r,
            premise: None,
            left: tp_left,
            right: tp2_right,
        },
        Pair {
            id: "TP-3",
            family: TP,
            role: Role::Guarded,
            sql: Some((
                "SELECT k, SUM(v) AS s FROM rk GROUP BY k",
                "SELECT k, SUM(p) AS s FROM (SELECT k, g, MIN(v) AS p FROM rk GROUP BY k, g) GROUP BY k",
            )),
            tables: tp_rk,
            premise: Some(unique_kg),
            left: tp_left,
            right: tp2_right,
        },
        Pair {
            id: "TP-4",
            family: TP,
            role: Role::Errors("a partial SUM can overflow when the total does not"),
            sql: Some((tp_sum, tp_sum_sum)),
            tables: tp_overflow,
            premise: None,
            left: tp_left,
            right: tp1_right,
        },
        Pair {
            id: "CA-1",
            family: CA,
            role: Role::Dropped("some row has k = 1 and a non-NULL v"),
            sql: Some((ca_zero, ca_null)),
            tables: ca_tables,
            premise: None,
            left: ca1_left,
            right: ca1_right,
        },
        Pair {
            id: "CA-2",
            family: CA,
            role: Role::Guarded,
            sql: Some((ca_zero, ca_null)),
            tables: ca_tables,
            premise: Some(some_k1_with_v),
            left: ca1_left,
            right: ca1_right,
        },
        Pair {
            id: "CA-3",
            family: CA,
            role: Role::Dropped("the input has a row"),
            sql: Some(("SELECT COUNTIF(k = 1) AS n FROM t", "SELECT SUM(IF(k = 1, 1, 0)) AS n FROM t")),
            tables: ca_tables,
            premise: None,
            left: countif_k1,
            right: ca3_right,
        },
        Pair {
            id: "CA-4",
            family: CA,
            role: Role::Guarded,
            sql: Some(("SELECT COUNTIF(k = 1) AS n FROM t", "SELECT COUNT(IF(k = 1, 1, NULL)) AS n FROM t")),
            tables: ca_tables,
            premise: None,
            left: countif_k1,
            right: countif_k1,
        },
        Pair {
            id: "LO-1",
            family: LO,
            role: Role::Dropped("the pushed clause keeps OFFSET + LIMIT rows and skips none"),
            sql: Some((
                lo_original,
                "SELECT l.k, u.w FROM u RIGHT JOIN (SELECT * FROM t LIMIT 1 OFFSET 1) AS l ON u.k = l.k LIMIT 1 OFFSET 1",
            )),
            tables: lo_tables,
            premise: None,
            left: lo_left,
            right: lo1_right,
        },
        Pair {
            id: "LO-2",
            family: LO,
            role: Role::Guarded,
            sql: Some((
                lo_original,
                "SELECT l.k, u.w FROM u RIGHT JOIN (SELECT * FROM t LIMIT 2) AS l ON u.k = l.k LIMIT 1 OFFSET 1",
            )),
            tables: lo_tables,
            premise: None,
            left: lo_left,
            right: lo2_right,
        },
    ]
}
