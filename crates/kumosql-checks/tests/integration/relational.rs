//! Relational checks (join match counts, disjoint keys).
//!
//! * Differential: on **every** small instance, the generated SQL run by the in-repo evaluator
//!   returns exactly the rows the reference semantics (`evaluate`) implies.
//! * Adversarial: duplicates, NULL keys, repeated and colliding column names, quoting, refusals,
//!   strict JSON input and value-free diagnostics.
//! * Fixtures: JSON inputs under `tests/fixtures/relational` and their exact generated scripts.
//!   Set `KUMOSQL_BLESS_RELATIONAL=1` to rewrite the `.sql` files after an intended change.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_checks::relational::{
    DisjointKeysCheck, JoinMatchCheck, KeySide, MatchBounds, MatchViolation, RelationalCheck,
    RelationalError,
};
use kumosql_checks::{CheckOptions, TableRef, Unsupported};
use kumosql_facts::{col, lit, Column, FactError, Instance, Matching, Predicate, Row, Value};
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

// -------------------------------------------------------------------------------------------
// exhaustive instances
// -------------------------------------------------------------------------------------------

fn sv(v: &Value) -> Sv {
    match v {
        Value::Null => Sv::Null,
        Value::Bool(b) => Sv::Bool(*b),
        Value::Int(i) => Sv::Int(*i),
        Value::Str(s) => Sv::Str(s.clone()),
    }
}

fn dom(values: &[Option<i64>]) -> Vec<Value> {
    values
        .iter()
        .map(|v| v.map_or(Value::Null, Value::Int))
        .collect()
}

const N1: &[Option<i64>] = &[None, Some(1)];
const N12: &[Option<i64>] = &[None, Some(1), Some(2)];
const ONE_TWO: &[Option<i64>] = &[Some(1), Some(2)];

/// A relation whose every bag of up to `max_rows` rows over the column domains is tried.
struct Rel {
    name: &'static str,
    columns: Vec<&'static str>,
    domains: Vec<Vec<Value>>,
    max_rows: usize,
}

impl Rel {
    fn new(
        name: &'static str,
        columns: &[(&'static str, &[Option<i64>])],
        max_rows: usize,
    ) -> Self {
        Self {
            name,
            columns: columns.iter().map(|(c, _)| *c).collect(),
            domains: columns.iter().map(|(_, d)| dom(d)).collect(),
            max_rows,
        }
    }

    fn all_rows(&self) -> Vec<Vec<Value>> {
        let mut rows = vec![vec![]];
        for d in &self.domains {
            rows = rows
                .into_iter()
                .flat_map(|r| {
                    d.iter().map(move |v| {
                        let mut r = r.clone();
                        r.push(v.clone());
                        r
                    })
                })
                .collect();
        }
        rows
    }

    /// Every multiset of up to `max_rows` rows, each in one fixed order.
    fn bags(&self) -> Vec<Vec<Vec<Value>>> {
        let rows = self.all_rows();
        let mut out = vec![vec![]];
        let mut frontier: Vec<(usize, Vec<Vec<Value>>)> = vec![(0, vec![])];
        for _ in 0..self.max_rows {
            let mut next = Vec::new();
            for (start, bag) in &frontier {
                for (i, row) in rows.iter().enumerate().skip(*start) {
                    let mut bag = bag.clone();
                    bag.push(row.clone());
                    out.push(bag.clone());
                    next.push((i, bag));
                }
            }
            frontier = next;
        }
        out
    }
}

fn row_of(columns: &[&str], values: &[Value]) -> Row {
    columns
        .iter()
        .zip(values)
        .map(|(c, v)| (Column::from(*c), v.clone()))
        .collect()
}

/// Calls `f` on every combination of bags, as a reference instance and an evaluator database.
fn each_instance(relations: &[Rel], mut f: impl FnMut(&Instance, &Database)) {
    let per: Vec<Vec<Vec<Vec<Value>>>> = relations.iter().map(Rel::bags).collect();
    let mut counter = vec![0usize; per.len()];
    'outer: loop {
        let mut instance = Instance::new();
        let mut db = Database::new();
        for (r, rel) in relations.iter().enumerate() {
            let bag = &per[r][counter[r]];
            instance = instance.with_rows(
                rel.name,
                bag.iter().map(|v| row_of(&rel.columns, v)).collect(),
            );
            db.insert(
                rel.name,
                Table {
                    columns: rel.columns.iter().map(|c| (*c).to_owned()).collect(),
                    rows: bag.iter().map(|r| r.iter().map(sv).collect()).collect(),
                },
            );
        }
        f(&instance, &db);
        for r in 0..counter.len() {
            counter[r] += 1;
            if counter[r] < per[r].len() {
                continue 'outer;
            }
            counter[r] = 0;
        }
        break;
    }
}

fn sorted(rows: Vec<Vec<Sv>>) -> Vec<String> {
    let mut out: Vec<String> = rows.into_iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

fn run_sql(sql: &str, db: &Database) -> Vec<Vec<Sv>> {
    evaluate_sql(sql, db)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{sql}"))
        .rows
}

/// What a join-match query must return, from the reference semantics: grouped by the reported
/// columns, or one row per violating child row with identity columns.
fn join_expected(
    check: &JoinMatchCheck,
    instance: &Instance,
    reported: &[String],
    grouped: bool,
) -> Vec<Vec<Sv>> {
    let rows = instance.rows(&check.child.relation).unwrap();
    let mut groups: BTreeMap<(Vec<Value>, u64, MatchViolation), i64> = BTreeMap::new();
    let mut out = Vec::new();
    for v in check.evaluate(instance).unwrap() {
        let key: Vec<Value> = reported
            .iter()
            .map(|c| rows[v.row][&Column::from(c.as_str())].clone())
            .collect();
        if grouped {
            *groups.entry((key, v.matches, v.reason)).or_default() += 1;
        } else {
            let mut r: Vec<Sv> = key.iter().map(sv).collect();
            r.push(Sv::Int(v.matches as i64));
            r.push(Sv::Str(v.reason.as_str().to_owned()));
            out.push(r);
        }
    }
    for ((key, matches, reason), n) in groups {
        let mut r: Vec<Sv> = key.iter().map(sv).collect();
        r.push(Sv::Int(n));
        r.push(Sv::Int(matches as i64));
        r.push(Sv::Str(reason.as_str().to_owned()));
        out.push(r);
    }
    out
}

/// Runs a join-match check on every instance; returns (tried, violating).
fn join_differential(
    check: &JoinMatchCheck,
    options: &CheckOptions,
    relations: &[Rel],
) -> (usize, usize) {
    let generated = check.violation_sql(options).unwrap();
    let grouped = generated.columns.iter().any(|c| c == "violating_rows");
    let extra = if grouped { 3 } else { 2 };
    let reported = generated.columns[..generated.columns.len() - extra].to_vec();
    let (mut tried, mut violating) = (0, 0);
    each_instance(relations, |instance, db| {
        let want = join_expected(check, instance, &reported, grouped);
        let got = run_sql(&generated.sql, db);
        tried += 1;
        violating += usize::from(!want.is_empty());
        assert_eq!(
            sorted(got),
            sorted(want),
            "join match differs\nsql:\n{}\ninstance: {instance:?}",
            generated.sql
        );
    });
    (tried, violating)
}

fn disjoint_differential(check: &DisjointKeysCheck, relations: &[Rel]) -> (usize, usize) {
    let generated = check.violation_sql(&CheckOptions::new()).unwrap();
    let key_columns = &generated.columns[..generated.columns.len() - 2];
    let (mut tried, mut violating) = (0, 0);
    each_instance(relations, |instance, db| {
        let rows = instance.rows(&check.left.relation).unwrap();
        let want: Vec<Vec<Sv>> = check
            .evaluate(instance)
            .unwrap()
            .into_iter()
            .map(|o| {
                let mut r: Vec<Sv> = key_columns
                    .iter()
                    .map(|c| sv(&rows[o.left_rows[0]][&Column::from(c.as_str())]))
                    .collect();
                r.push(Sv::Int(o.left_rows.len() as i64));
                r.push(Sv::Int(o.right_rows.len() as i64));
                r
            })
            .collect();
        let got = run_sql(&generated.sql, db);
        tried += 1;
        violating += usize::from(!want.is_empty());
        assert_eq!(
            sorted(got),
            sorted(want),
            "disjoint keys differ\nsql:\n{}\ninstance: {instance:?}",
            generated.sql
        );
    });
    (tried, violating)
}

fn both_outcomes((tried, violating): (usize, usize), what: &str) {
    assert!(violating > 0, "no violating instance for {what}");
    assert!(violating < tried, "every instance violates {what}");
}

const BOUNDS: &[MatchBounds] = &[
    MatchBounds {
        min: 1,
        max: Some(1),
    },
    MatchBounds {
        min: 0,
        max: Some(1),
    },
    MatchBounds { min: 1, max: None },
    MatchBounds {
        min: 0,
        max: Some(0),
    },
    MatchBounds { min: 2, max: None },
    MatchBounds {
        min: 2,
        max: Some(2),
    },
];

#[test]
fn join_match_single_column_every_bound_and_matching() {
    for &matching in &[Matching::Sql, Matching::NullSafe] {
        for &bounds in BOUNDS {
            let check = JoinMatchCheck::new(KeySide::new("c", ["k"]), KeySide::new("p", ["k"]))
                .matching(matching)
                .bounds(bounds);
            let relations = [
                Rel::new("c", &[("k", N12)], 3),
                Rel::new("p", &[("k", N12)], 3),
            ];
            both_outcomes(
                join_differential(&check, &CheckOptions::new(), &relations),
                &format!("{bounds} {matching:?}"),
            );
        }
    }
}

#[test]
fn join_match_composite_repeated_columns_and_scopes() {
    for &matching in &[Matching::Sql, Matching::NullSafe] {
        for &bounds in &[MatchBounds::exactly_one(), MatchBounds::between(2, 3)] {
            // The child key repeats `a`: a parent matches when x and y both agree with it.
            let check = JoinMatchCheck::new(
                KeySide::new("c", ["a", "a"]).filter(Predicate::eq(col("f"), lit(1))),
                KeySide::new("p", ["x", "y"]).filter(Predicate::is_not_null(col("z"))),
            )
            .matching(matching)
            .bounds(bounds);
            let relations = [
                Rel::new("c", &[("a", N1), ("f", N1)], 2),
                Rel::new("p", &[("x", N1), ("y", N1), ("z", N1)], 3),
            ];
            both_outcomes(
                join_differential(&check, &CheckOptions::new(), &relations),
                &format!("{bounds} {matching:?}"),
            );
        }
    }
}

#[test]
fn join_match_identity_columns_report_each_duplicate_row() {
    for &matching in &[Matching::Sql, Matching::NullSafe] {
        let check = JoinMatchCheck::new(KeySide::new("c", ["k"]), KeySide::new("p", ["k"]))
            .matching(matching);
        let options = CheckOptions::new().identity("c", ["id"]);
        assert_eq!(
            check.violation_sql(&options).unwrap().columns,
            ["id", "k", "matches", "violation"]
        );
        let relations = [
            Rel::new("c", &[("id", ONE_TWO), ("k", N1)], 3),
            Rel::new("p", &[("k", N1)], 3),
        ];
        both_outcomes(join_differential(&check, &options, &relations), "identity");
    }
}

#[test]
fn join_match_self_reference() {
    // Each employee's manager is exactly one employee row: child and parent are one relation.
    let check = JoinMatchCheck::new(
        KeySide::new("t", ["manager"]).filter(Predicate::is_not_null(col("manager"))),
        KeySide::new("t", ["id"]),
    );
    let relations = [Rel::new("t", &[("id", ONE_TWO), ("manager", N12)], 3)];
    both_outcomes(
        join_differential(&check, &CheckOptions::new(), &relations),
        "self reference",
    );
}

#[test]
fn disjoint_keys_single_column_both_matchings() {
    for &matching in &[Matching::Sql, Matching::NullSafe] {
        let check = DisjointKeysCheck::new(KeySide::new("a", ["k"]), KeySide::new("b", ["j"]))
            .matching(matching);
        let relations = [
            Rel::new("a", &[("k", N12)], 3),
            Rel::new("b", &[("j", N12)], 3),
        ];
        both_outcomes(disjoint_differential(&check, &relations), "single column");
    }
}

#[test]
fn disjoint_keys_composite_mapping_with_scopes() {
    for &matching in &[Matching::Sql, Matching::NullSafe] {
        // Keys map by position across different column names, each side filtered.
        let check = DisjointKeysCheck::new(
            KeySide::new("a", ["k1", "k2"]).filter(Predicate::eq(col("live"), lit(1))),
            KeySide::new("b", ["j2", "j1"]),
        )
        .matching(matching);
        let relations = [
            Rel::new("a", &[("k1", N1), ("k2", N1), ("live", N1)], 2),
            Rel::new("b", &[("j1", N1), ("j2", N1)], 3),
        ];
        both_outcomes(disjoint_differential(&check, &relations), "composite");
    }
}

#[test]
fn disjoint_keys_partitions_of_one_table() {
    // Active and archived rows in one table, told apart by status.
    let check = DisjointKeysCheck::new(
        KeySide::new("t", ["k"]).filter(Predicate::eq(col("s"), lit(1))),
        KeySide::new("t", ["k"]).filter(Predicate::eq(col("s"), lit(2))),
    );
    let relations = [Rel::new("t", &[("k", N12), ("s", N12)], 3)];
    both_outcomes(disjoint_differential(&check, &relations), "one table");
}

/// The check and the [`kumosql_facts::DisjointKeysFact`] it establishes agree on every small
/// instance: the fact holds exactly when the check's query, and the fact's own violation query,
/// return no rows. This is what lets a passing check stand behind the fact that `UNION`
/// reasoning consumes (#409).
#[test]
fn disjoint_keys_fact_and_check_agree_on_every_instance() {
    let cases = [
        (
            DisjointKeysCheck::new(KeySide::new("a", ["k"]), KeySide::new("b", ["j"])),
            vec![
                Rel::new("a", &[("k", N12)], 3),
                Rel::new("b", &[("j", N12)], 3),
            ],
        ),
        (
            DisjointKeysCheck::new(
                KeySide::new("a", ["k1", "k2"]).filter(Predicate::eq(col("live"), lit(1))),
                KeySide::new("b", ["j2", "j1"]),
            ),
            vec![
                Rel::new("a", &[("k1", N1), ("k2", N1), ("live", N1)], 2),
                Rel::new("b", &[("j1", N1), ("j2", N1)], 3),
            ],
        ),
        (
            DisjointKeysCheck::new(
                KeySide::new("t", ["k"]).filter(Predicate::eq(col("s"), lit(1))),
                KeySide::new("t", ["k"]).filter(Predicate::eq(col("s"), lit(2))),
            ),
            vec![Rel::new("t", &[("k", N12), ("s", N12)], 3)],
        ),
    ];
    for (check, relations) in cases {
        for matching in [Matching::Sql, Matching::NullSafe] {
            let check = check.clone().matching(matching);
            let fact = check.fact().unwrap();
            let kumosql_facts::Fact::DisjointKeys(inner) = &fact else {
                panic!("a disjoint-keys check establishes a disjoint-keys fact");
            };
            // The bridge is lossless up to the fact's normal form.
            assert_eq!(DisjointKeysCheck::from_fact(inner).fact().unwrap(), fact);
            let from_fact = kumosql_checks::violation_sql(&fact, &CheckOptions::new()).unwrap();
            assert_eq!(from_fact.kind, "disjoint_keys");
            assert_eq!(from_fact.fact, fact.id());
            // Same text as the check written in the fact's side order.
            let same_order = DisjointKeysCheck::from_fact(inner)
                .violation_sql(&CheckOptions::new())
                .unwrap();
            assert_eq!(from_fact.sql, same_order.sql);
            assert_eq!(from_fact.columns, same_order.columns);
            let (mut holding, mut failing) = (0, 0);
            each_instance(&relations, |instance, db| {
                let holds = fact.holds_in(instance).unwrap();
                assert_eq!(holds, check.evaluate(instance).unwrap().is_empty());
                assert_eq!(holds, run_sql(&from_fact.sql, db).is_empty());
                if holds {
                    holding += 1;
                } else {
                    failing += 1;
                }
            });
            assert!(holding > 0 && failing > 0);
        }
    }
}

// -------------------------------------------------------------------------------------------
// specific cases
// -------------------------------------------------------------------------------------------

fn ints(column: &str, values: &[Option<i64>]) -> Vec<Row> {
    values
        .iter()
        .map(|v| row_of(&[column], &[v.map_or(Value::Null, Value::Int)]))
        .collect()
}

fn db_of(instance: &[(&str, &str, &[Option<i64>])]) -> (Instance, Database) {
    let mut inst = Instance::new();
    let mut db = Database::new();
    for (rel, column, values) in instance {
        inst = inst.with_rows(*rel, ints(column, values));
        db.insert(
            rel,
            Table {
                columns: vec![(*column).to_owned()],
                rows: values
                    .iter()
                    .map(|v| vec![v.map_or(Sv::Null, Sv::Int)])
                    .collect(),
            },
        );
    }
    (inst, db)
}

#[test]
fn duplicate_child_rows_are_not_fanout() {
    // Two identical orders, one customer: every order matches once. A check that joined first
    // and grouped by the child key would count two join rows and call it fanout.
    let check = JoinMatchCheck::new(
        KeySide::new("orders", ["customer_id"]),
        KeySide::new("customers", ["customer_id"]),
    );
    let (inst, db) = db_of(&[
        ("orders", "customer_id", &[Some(7), Some(7)]),
        ("customers", "customer_id", &[Some(7)]),
    ]);
    assert!(check.evaluate(&inst).unwrap().is_empty());
    let sql = check.violation_sql(&CheckOptions::new()).unwrap().sql;
    assert!(run_sql(&sql, &db).is_empty());

    // Two identical customers: both orders fan out, and both are counted.
    let (inst, db) = db_of(&[
        ("orders", "customer_id", &[Some(7), Some(7)]),
        ("customers", "customer_id", &[Some(7), Some(7)]),
    ]);
    let rows = check.evaluate(&inst).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|r| r.matches == 2 && r.reason == MatchViolation::Fanout));
    assert_eq!(
        run_sql(&sql, &db),
        vec![vec![
            Sv::Int(7),
            Sv::Int(2),
            Sv::Int(2),
            Sv::Str("fanout".into())
        ]]
    );
}

#[test]
fn zero_matches_null_keys_and_too_few_are_distinguished() {
    let check = JoinMatchCheck::new(KeySide::new("c", ["k"]), KeySide::new("p", ["k"]))
        .bounds(MatchBounds::between(2, 3));
    let (inst, db) = db_of(&[
        ("c", "k", &[None, Some(1), Some(2), Some(3), Some(4)]),
        (
            "p",
            "k",
            &[
                None,
                Some(2),
                Some(3),
                Some(3),
                Some(4),
                Some(4),
                Some(4),
                Some(4),
            ],
        ),
    ]);
    let reasons: Vec<(u64, MatchViolation)> = check
        .evaluate(&inst)
        .unwrap()
        .iter()
        .map(|r| (r.matches, r.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            (0, MatchViolation::NullKey),
            (0, MatchViolation::NoMatch),
            (1, MatchViolation::TooFewMatches),
            (4, MatchViolation::Fanout),
        ]
    );
    let sql = check.violation_sql(&CheckOptions::new()).unwrap().sql;
    assert_eq!(run_sql(&sql, &db).len(), 4);

    // Null-safe: the NULL order matches the one NULL customer, which is too few.
    let check = check.matching(Matching::NullSafe);
    assert_eq!(
        check.evaluate(&inst).unwrap()[0].reason,
        MatchViolation::TooFewMatches
    );
}

#[test]
fn null_key_exemption_is_a_child_filter() {
    let check = JoinMatchCheck::new(
        KeySide::new("c", ["k"]).filter(Predicate::is_not_null(col("k"))),
        KeySide::new("p", ["k"]),
    );
    let (inst, db) = db_of(&[("c", "k", &[None, Some(1)]), ("p", "k", &[Some(1)])]);
    assert!(check.evaluate(&inst).unwrap().is_empty());
    let sql = check.violation_sql(&CheckOptions::new()).unwrap().sql;
    assert!(run_sql(&sql, &db).is_empty());
}

#[test]
fn disjoint_reports_shared_keys_once_with_bag_counts() {
    let check = DisjointKeysCheck::new(KeySide::new("a", ["k"]), KeySide::new("b", ["k"]));
    let (inst, db) = db_of(&[
        ("a", "k", &[Some(1), Some(1), Some(2), None]),
        ("b", "k", &[Some(1), Some(1), Some(1), None, Some(3)]),
    ]);
    let overlaps = check.evaluate(&inst).unwrap();
    assert_eq!(overlaps.len(), 1);
    assert_eq!(overlaps[0].left_rows, [0, 1]);
    assert_eq!(overlaps[0].right_rows, [0, 1, 2]);
    let sql = check.violation_sql(&CheckOptions::new()).unwrap().sql;
    assert_eq!(
        run_sql(&sql, &db),
        vec![vec![Sv::Int(1), Sv::Int(2), Sv::Int(3)]]
    );

    // Null-safe matching also reports the NULL key.
    let check = check.matching(Matching::NullSafe);
    assert_eq!(check.evaluate(&inst).unwrap().len(), 2);
    let sql = check.violation_sql(&CheckOptions::new()).unwrap().sql;
    assert_eq!(run_sql(&sql, &db).len(), 2);

    // Duplicates inside one side are not a disjointness violation.
    let (inst, _) = db_of(&[("a", "k", &[Some(5), Some(5)]), ("b", "k", &[Some(6)])]);
    assert!(check.evaluate(&inst).unwrap().is_empty());
}

#[test]
fn disjoint_returns_only_key_columns() {
    let check = DisjointKeysCheck::new(
        KeySide::new("active", ["region", "order_id", "region"]),
        KeySide::new("archive", ["region_code", "id", "region_code"]),
    );
    let generated = check.violation_sql(&CheckOptions::new()).unwrap();
    assert_eq!(
        generated.columns,
        ["region", "order_id", "left_rows", "right_rows"]
    );
    assert!(!generated.sql.contains("SELECT *"));
}

#[test]
fn colliding_column_names_get_fresh_aliases_and_outputs() {
    for name in [
        "_c",
        "_p",
        "_v",
        "_t",
        "violating_rows",
        "matches",
        "violation",
    ] {
        let check = JoinMatchCheck::new(KeySide::new("c", [name]), KeySide::new("p", [name]));
        let generated = check.violation_sql(&CheckOptions::new()).unwrap();
        let mut unique = generated.columns.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), generated.columns.len(), "{name}");
        let (inst, db) = db_of(&[
            ("c", name, &[Some(1), None]),
            ("p", name, &[Some(1), Some(1)]),
        ]);
        let want = check.evaluate(&inst).unwrap().len();
        assert_eq!(run_sql(&generated.sql, &db).len(), want, "{name}");
    }
    for name in ["_l", "_r", "left_rows", "right_rows"] {
        let check = DisjointKeysCheck::new(KeySide::new("a", [name]), KeySide::new("b", [name]));
        let generated = check.violation_sql(&CheckOptions::new()).unwrap();
        let (_, db) = db_of(&[("a", name, &[Some(1)]), ("b", name, &[Some(1)])]);
        assert_eq!(run_sql(&generated.sql, &db).len(), 1, "{name}");
    }
}

#[test]
fn output_names_differ_from_key_columns_in_any_case() {
    // BigQuery column names are case-insensitive, and a query result cannot repeat one.
    for name in ["Violating_Rows", "MATCHES", "Violation"] {
        let check = JoinMatchCheck::new(KeySide::new("c", [name]), KeySide::new("p", [name]));
        let columns = check.violation_sql(&CheckOptions::new()).unwrap().columns;
        let mut lower: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
        lower.sort();
        lower.dedup();
        assert_eq!(lower.len(), columns.len(), "{columns:?}");
    }
    let check = DisjointKeysCheck::new(
        KeySide::new("a", ["LEFT_ROWS"]),
        KeySide::new("b", ["LEFT_ROWS"]),
    );
    let columns = check.violation_sql(&CheckOptions::new()).unwrap().columns;
    assert_eq!(columns, ["LEFT_ROWS", "left_rows_", "right_rows"]);
}

#[test]
fn names_are_quoted_against_injection() {
    let check = JoinMatchCheck::new(
        KeySide::new("p.d.orders` WHERE 1=1; --", ["k`) OR TRUE --"]),
        KeySide::new("p.d.customers", ["id"]),
    );
    let generated = check.violation_sql(&CheckOptions::new()).unwrap();
    assert!(generated
        .sql
        .contains("`p.d.orders\\` WHERE 1=1; --` AS _c"));
    assert!(generated.sql.contains("_c.`k\\`) OR TRUE --`"));
    // The header comment cannot be ended by a name.
    let script = generated.standalone();
    for line in script.lines().take(4) {
        assert!(line.starts_with("--"), "{line}");
    }
}

#[test]
fn bound_tables_and_dataform_refusal() {
    let check = DisjointKeysCheck::new(KeySide::new("a", ["k"]), KeySide::new("b", ["k"]));
    let options = CheckOptions::new().bind("a", TableRef::table("proj.ds.active"));
    assert!(check
        .violation_sql(&options)
        .unwrap()
        .sql
        .contains("FROM `proj.ds.active` AS _t"));
    let options = CheckOptions::new().bind("b", TableRef::dataform("archive"));
    assert_eq!(
        check.violation_sql(&options).unwrap_err(),
        RelationalError::Unsupported(Unsupported::DataformReferenceInSql {
            relation: "b".into()
        })
    );
}

#[test]
fn ill_formed_inputs_are_refused() {
    let side = |cols: &[&str]| KeySide::new("t", cols.iter().copied());
    let err = |r: Result<_, RelationalError>| {
        r.map(|_: kumosql_checks::relational::RelationalSql| ())
            .unwrap_err()
    };
    let opts = CheckOptions::new();

    assert_eq!(
        err(DisjointKeysCheck::new(side(&["a", "b"]), side(&["a"])).violation_sql(&opts)),
        RelationalError::KeyArity {
            first: "left",
            first_len: 2,
            second: "right",
            second_len: 1
        }
    );
    assert_eq!(
        err(JoinMatchCheck::new(side(&[]), side(&["a"])).violation_sql(&opts)),
        RelationalError::EmptyKey { side: "child" }
    );
    assert_eq!(
        err(JoinMatchCheck::new(side(&["a"]), side(&["a"]))
            .bounds(MatchBounds::between(2, 1))
            .violation_sql(&opts)),
        RelationalError::EmptyBounds { min: 2, max: 1 }
    );
    assert_eq!(
        err(JoinMatchCheck::new(side(&["a"]), side(&["a"]))
            .bounds(MatchBounds::at_least(0))
            .violation_sql(&opts)),
        RelationalError::VacuousBounds
    );
    assert!(matches!(
        err(JoinMatchCheck::new(KeySide::new("", ["a"]), side(&["a"])).violation_sql(&opts)),
        RelationalError::Invalid(FactError::BadName { .. })
    ));
    assert!(matches!(
        err(DisjointKeysCheck::new(side(&["a\n"]), side(&["a"])).violation_sql(&opts)),
        RelationalError::Invalid(FactError::BadName { .. })
    ));
    assert_eq!(
        err(DisjointKeysCheck::new(
            side(&["a"]).filter(Predicate::in_list(col("a"), Vec::<Value>::new())),
            side(&["a"])
        )
        .violation_sql(&opts)),
        RelationalError::Invalid(FactError::EmptyInList)
    );
    // The reference semantics refuse what they cannot evaluate instead of guessing.
    let check = DisjointKeysCheck::new(side(&["a"]), KeySide::new("missing", ["a"]));
    assert!(matches!(
        check.evaluate(&Instance::new().with_rows("t", vec![])),
        Err(RelationalError::Eval(_))
    ));
}

#[test]
fn diagnostics_carry_no_filter_values() {
    let secret = "acct-4242-secret";
    let check = JoinMatchCheck::new(
        KeySide::new("orders", ["customer_id"]).filter(Predicate::eq(col("token"), lit(secret))),
        KeySide::new("customers", ["customer_id"]),
    );
    let generated = check.violation_sql(&CheckOptions::new()).unwrap();
    assert!(!generated.description.contains(secret));
    assert!(
        generated.sql.contains(secret),
        "the filter itself is in the SQL"
    );
    let err = check
        .clone()
        .bounds(MatchBounds::between(3, 1))
        .violation_sql(&CheckOptions::new())
        .unwrap_err();
    assert!(!err.to_string().contains(secret));
}

// -------------------------------------------------------------------------------------------
// strict JSON input
// -------------------------------------------------------------------------------------------

fn parse(json: &str) -> Result<RelationalCheck, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

#[test]
fn json_roundtrips_and_defaults() {
    let check = parse(
        r#"{"check":"join_match","child":{"relation":"orders","columns":["customer_id"]},
            "parent":{"relation":"customers","columns":["id"]},"matching":"sql"}"#,
    )
    .unwrap();
    let RelationalCheck::JoinMatch(join) = &check else {
        panic!("{check:?}")
    };
    assert_eq!(join.bounds, MatchBounds::exactly_one());
    assert!(join.child.filter.is_always());
    let again: RelationalCheck =
        serde_json::from_str(&serde_json::to_string(&check).unwrap()).unwrap();
    assert_eq!(again, check);

    let unbounded = parse(
        r#"{"check":"join_match","child":{"relation":"o","columns":["k"]},
            "parent":{"relation":"p","columns":["k"]},"matching":"null_safe",
            "bounds":{"min":1,"max":null}}"#,
    )
    .unwrap();
    let RelationalCheck::JoinMatch(join) = unbounded else {
        panic!()
    };
    assert_eq!(join.bounds, MatchBounds::at_least_one());
    assert_eq!(join.matching, Matching::NullSafe);
}

#[test]
fn json_rejects_unknown_fields_missing_matching_and_bad_values() {
    let base_side = r#"{"relation":"o","columns":["k"]}"#;
    let cases = [
        // unknown top-level field (a misspelled option must not be ignored)
        format!(
            r#"{{"check":"disjoint_keys","left":{base_side},"right":{base_side},"matching":"sql","matchnig":"null_safe"}}"#
        ),
        // unknown field in a side
        format!(
            r#"{{"check":"disjoint_keys","left":{{"relation":"o","columns":["k"],"where":"x"}},"right":{base_side},"matching":"sql"}}"#
        ),
        // unknown field in bounds
        format!(
            r#"{{"check":"join_match","child":{base_side},"parent":{base_side},"matching":"sql","bounds":{{"min":1,"maximum":2}}}}"#
        ),
        // missing matching
        format!(r#"{{"check":"disjoint_keys","left":{base_side},"right":{base_side}}}"#),
        // unknown matching
        format!(
            r#"{{"check":"disjoint_keys","left":{base_side},"right":{base_side},"matching":"fuzzy"}}"#
        ),
        // unknown check kind
        format!(
            r#"{{"check":"join_count","child":{base_side},"parent":{base_side},"matching":"sql"}}"#
        ),
        // missing tag
        format!(r#"{{"left":{base_side},"right":{base_side},"matching":"sql"}}"#),
        // negative bound
        format!(
            r#"{{"check":"join_match","child":{base_side},"parent":{base_side},"matching":"sql","bounds":{{"min":-1}}}}"#
        ),
        // bounds on a disjointness check
        format!(
            r#"{{"check":"disjoint_keys","left":{base_side},"right":{base_side},"matching":"sql","bounds":{{"min":1}}}}"#
        ),
    ];
    for json in &cases {
        assert!(parse(json).is_err(), "accepted: {json}");
    }
}

// -------------------------------------------------------------------------------------------
// fixtures
// -------------------------------------------------------------------------------------------

#[test]
fn fixture_inputs_generate_their_scripts() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/relational");
    let bless = std::env::var_os("KUMOSQL_BLESS_RELATIONAL").is_some();
    let mut seen = 0;
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    entries.sort();
    for input in entries {
        let check: RelationalCheck =
            serde_json::from_str(&std::fs::read_to_string(&input).unwrap())
                .unwrap_or_else(|e| panic!("{}: {e}", input.display()));
        let script = check
            .violation_sql(&CheckOptions::new())
            .unwrap()
            .standalone();
        let expected = input.with_extension("sql");
        if bless {
            std::fs::write(&expected, &script).unwrap();
        }
        let want = std::fs::read_to_string(&expected)
            .unwrap_or_else(|e| panic!("{}: {e}", expected.display()))
            .replace("\r\n", "\n");
        assert_eq!(script, want, "{}", input.display());
        seen += 1;
    }
    assert!(seen >= 4, "expected the fixture corpus, found {seen}");
}
