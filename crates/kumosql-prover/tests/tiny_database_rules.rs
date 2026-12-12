//! Focused tests of the tiny-database support in `tests/tiny_databases` (issue #98).
//!
//! Offline, deterministic and small: every space here has a few thousand databases at most and the
//! only engine is the in-repo evaluator. Run with
//! `cargo test -p kumosql-prover --test tiny_database_rules -j 2`.

#[path = "tiny_databases/mod.rs"]
mod tiny_databases;

use std::time::Duration;

use kumosql_prover::eval::Database;
use kumosql_prover::Value;
use serde_json::json;
use tiny_databases::{
    Bound, Bounds, Column, Finding, Origin, Premise, PremiseState, Preserve, Replay, ShrinkBounds,
    ShrinkError, Space, SpaceError, TableShape,
};

fn space(tables: Vec<TableShape>, max_rows: usize) -> Space {
    Space::new(
        tables,
        Bounds {
            max_rows_per_table: max_rows,
            ..Bounds::default()
        },
    )
    .expect("space")
}

fn rows(db: &Database, table: &str) -> Vec<Vec<Value>> {
    db.tables[table].rows.clone()
}

fn ints(rows: &[Vec<Value>]) -> Vec<Vec<Option<i64>>> {
    rows.iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Int(i) => Some(*i),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// enumeration
// ---------------------------------------------------------------------------------------------

fn parent_child() -> Space {
    space(
        vec![
            TableShape::new("parent", vec![Column::key("k1"), Column::key("k2")]),
            TableShape::new("child", vec![Column::key("k1"), Column::key("k2")]),
        ],
        2,
    )
}

#[test]
fn enumeration_covers_empty_duplicate_null_unmatched_and_composite_shapes() {
    let s = parent_child();
    let dbs = s.databases(usize::MAX);
    let any = |f: &dyn Fn(&Database) -> bool| dbs.iter().any(|(_, d)| f(d));

    assert!(any(
        &|d| rows(d, "parent").is_empty() && rows(d, "child").is_empty()
    ));
    assert!(any(&|d| {
        let c = rows(d, "child");
        c.len() == 2 && c[0] == c[1]
    }));
    assert!(any(&|d| rows(d, "child")
        .iter()
        .any(|r| r.iter().any(Value::is_null))));
    // a child key with no parent: the parent has rows and none of them equals the child's
    assert!(any(&|d| {
        let (p, c) = (rows(d, "parent"), rows(d, "child"));
        !p.is_empty() && !c.is_empty() && c.iter().all(|cr| !p.contains(cr))
    }));
    // composite keys: one part NULL next to a full key sharing the other part
    assert!(any(&|d| {
        let c = rows(d, "child");
        c.contains(&vec![Value::Int(1), Value::Null])
            && c.contains(&vec![Value::Int(1), Value::Int(2)])
    }));
}

#[test]
fn enumeration_is_deterministic_smallest_first_and_matches_the_exact_size() {
    let s = parent_child();
    let a = s.databases(usize::MAX);
    let b = s.databases(usize::MAX);
    assert_eq!(a.len(), b.len());
    assert!(a.iter().zip(&b).all(|(x, y)| x.0 == y.0 && x.1 == y.1));

    let enumerated: Vec<usize> = a
        .iter()
        .filter(|(o, _)| *o == Origin::Enumerated)
        .map(|(_, d)| d.tables.values().map(|t| t.rows.len()).sum())
        .collect();
    assert!(
        enumerated.windows(2).all(|w| w[0] <= w[1]),
        "not smallest first"
    );
    assert_eq!(enumerated[0], 0, "the empty database comes first");

    // 9 rows per table: 1 + 9 + 45 bags each
    let size = s.size();
    assert_eq!(
        size.row_domain,
        vec![("parent".into(), 9), ("child".into(), 9)]
    );
    assert_eq!(size.databases, 55 * 55);
    assert_eq!(enumerated.len() as u128, size.databases);
}

#[test]
fn a_misdeclared_space_is_rejected() {
    let ok = || vec![TableShape::new("t", vec![Column::key("k")])];
    assert!(Space::new(ok(), Bounds::default()).is_ok());
    assert_eq!(
        Space::new(vec![], Bounds::default()).unwrap_err(),
        SpaceError::NoTables
    );
    assert!(matches!(
        Space::new(
            vec![TableShape::new(
                "t",
                vec![Column::key("k").with_pool(vec![])]
            )],
            Bounds::default()
        ),
        Err(SpaceError::EmptyPool { .. })
    ));
    let wide = TableShape::new(
        "w",
        vec![
            Column::text("a"),
            Column::text("b"),
            Column::text("c"),
            Column::text("d"),
            Column::text("e"),
        ],
    );
    assert!(matches!(
        Space::new(vec![wide], Bounds::default()),
        Err(SpaceError::DomainTooLarge { size: 1024, .. })
    ));
}

// ---------------------------------------------------------------------------------------------
// seeded special cases: ties, collation, precision
// ---------------------------------------------------------------------------------------------

fn seed_labels(s: &Space) -> Vec<&'static str> {
    s.seeds().iter().map(|(l, _)| *l).collect()
}

#[test]
fn seeds_build_ties_collation_variants_and_float_precision_cases() {
    let t = space(
        vec![TableShape::new(
            "t",
            vec![Column::key("id"), Column::int("score")],
        )],
        2,
    );
    assert_eq!(seed_labels(&t).iter().filter(|l| **l == "ties").count(), 1);
    let ties = &t.seeds().into_iter().find(|(l, _)| *l == "ties").unwrap().1;
    assert_eq!(
        ints(&rows(ties, "t")),
        vec![vec![Some(1), Some(1)], vec![Some(2), Some(1)]],
        "equal scores, different ids"
    );

    let w = space(vec![TableShape::new("w", vec![Column::text("s")])], 2);
    let coll = w
        .seeds()
        .into_iter()
        .find(|(l, _)| *l == "collation")
        .unwrap()
        .1;
    let strings: Vec<Value> = rows(&coll, "w")
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect();
    assert_eq!(
        strings,
        vec![
            Value::Str("a".into()),
            Value::Str("A".into()),
            Value::Str("a ".into())
        ]
    );

    let m = space(
        vec![TableShape::new(
            "m",
            vec![Column::float("x"), Column::float("y"), Column::float("z")],
        )],
        1,
    );
    let prec = m
        .seeds()
        .into_iter()
        .find(|(l, _)| *l == "precision")
        .unwrap()
        .1;
    assert_eq!(
        rows(&prec, "m")[0],
        vec![Value::Float(0.1), Value::Float(0.2), Value::Float(0.3)]
    );
    // a space without float or text columns has no such seeds
    assert!(!seed_labels(&t).contains(&"collation"));
}

#[test]
fn seeds_expose_a_tie_a_case_variant_and_a_float_rounding_difference_first() {
    let t = space(
        vec![TableShape::new(
            "t",
            vec![Column::key("id"), Column::int("score")],
        )],
        2,
    );
    let tie = t.find_difference(
        "SELECT id FROM t WHERE score = (SELECT MAX(score) FROM t)",
        "SELECT MAX(id) AS id FROM t WHERE score = (SELECT MAX(score) FROM t)",
        &[],
    );
    let d = tie
        .difference()
        .expect("a tie breaks `all maxima` vs `one id`");
    assert_eq!(d.origin, Origin::Seed("ties"));

    let w = space(vec![TableShape::new("w", vec![Column::text("s")])], 2);
    let case = w.find_difference(
        "SELECT s FROM w WHERE s = 'a'",
        "SELECT s FROM w WHERE TRIM(LOWER(s)) = 'a'",
        &[],
    );
    assert_eq!(
        case.difference().expect("case variants").origin,
        Origin::Seed("collation")
    );

    let m = space(
        vec![TableShape::new(
            "m",
            vec![Column::float("x"), Column::float("y"), Column::float("z")],
        )],
        1,
    );
    let sum = m.find_difference(
        "SELECT 1 AS hit FROM m WHERE x + y + z = z + y + x",
        "SELECT 1 AS hit FROM m WHERE x IS NOT NULL AND y IS NOT NULL AND z IS NOT NULL",
        &[],
    );
    assert_eq!(
        sum.difference()
            .expect("float addition is not associative")
            .origin,
        Origin::Seed("precision")
    );
}

// ---------------------------------------------------------------------------------------------
// bounds and what a finding may claim
// ---------------------------------------------------------------------------------------------

fn one_table(max_rows: usize) -> Space {
    space(vec![TableShape::new("t", vec![Column::key("x")])], max_rows)
}

#[test]
fn exhausting_the_bounds_is_reported_as_bounded_agreement() {
    let s = one_table(2);
    // 3 values -> 1 + 3 + 6 bags, plus one `ties` seed
    match s.find_difference("SELECT x FROM t", "SELECT x FROM t WHERE TRUE", &[]) {
        Finding::AgreementWithinBounds(c) => {
            assert_eq!(c.compared, 11);
            assert_eq!(c.seeds_compared, 1);
            assert_eq!(c.skipped_by_premises, 0);
        }
        other => panic!("expected bounded agreement, got {other:?}"),
    }
}

#[test]
fn case_and_time_limits_are_distinct_from_exhaustion() {
    let capped = Space::new(
        vec![TableShape::new("t", vec![Column::key("x")])],
        Bounds {
            max_cases: 4,
            ..Bounds::default()
        },
    )
    .unwrap();
    match capped.find_difference("SELECT x FROM t", "SELECT x FROM t", &[]) {
        Finding::BoundsReached {
            bound: Bound::CaseLimit,
            coverage,
        } => {
            assert_eq!(coverage.compared, 4);
        }
        other => panic!("{other:?}"),
    }
    // a limit equal to the size of the space is still exhaustion
    let exact = Space::new(
        vec![TableShape::new("t", vec![Column::key("x")])],
        Bounds {
            max_cases: 11,
            ..Bounds::default()
        },
    )
    .unwrap();
    assert!(matches!(
        exact.find_difference("SELECT x FROM t", "SELECT x FROM t", &[]),
        Finding::AgreementWithinBounds(_)
    ));
    let timed = Space::new(
        vec![TableShape::new("t", vec![Column::key("x")])],
        Bounds {
            max_elapsed: Duration::ZERO,
            ..Bounds::default()
        },
    )
    .unwrap();
    match timed.find_difference("SELECT x FROM t", "SELECT x FROM t", &[]) {
        Finding::BoundsReached {
            bound: Bound::TimeLimit,
            coverage,
        } => {
            assert_eq!(coverage.compared, 0);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn agreement_on_every_small_database_is_not_a_proof() {
    // `LEAST(COUNT(*), 2)` is COUNT(*) on every table of at most two rows and wrong from three.
    let left = "SELECT COUNT(*) AS n FROM t";
    let right = "SELECT CASE WHEN COUNT(*) > 2 THEN 2 ELSE COUNT(*) END AS n FROM t";
    assert!(matches!(
        one_table(2).find_difference(left, right, &[]),
        Finding::AgreementWithinBounds(_)
    ));
    let three = one_table(3).find_difference(left, right, &[]);
    assert_eq!(
        three.difference().expect("three rows").left.rows,
        vec![vec![Value::Int(3)]]
    );
}

#[test]
fn unsupported_semantics_are_never_reported_as_agreement() {
    let s = one_table(2);
    // BigQuery collation is not modelled by the evaluator (the parser refuses COLLATE)
    for sql in [
        "SELECT x FROM t WHERE 'a' = 'A' COLLATE 'und:ci'",
        "SELECT ROW_NUMBER() OVER (ORDER BY x) AS n FROM t",
        "SELECT x FROM t ORDER BY x LIMIT 1",
    ] {
        match s.find_difference(sql, sql, &[]) {
            Finding::Unsupported { reason, coverage } => {
                assert!(reason.starts_with("a query:"), "{reason}");
                assert_eq!(coverage.compared, 0);
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
    // an unsupported premise is also a refusal: the rule was not tested under it
    let odd = Premise::new(
        "odd",
        "needs a window",
        "SELECT ROW_NUMBER() OVER (ORDER BY x) FROM t",
    );
    assert!(matches!(
        s.find_difference("SELECT x FROM t", "SELECT x FROM t", &[odd]),
        Finding::Unsupported { reason, .. } if reason.starts_with("premise odd:")
    ));
}

#[test]
fn a_query_error_is_a_failure_not_an_unsupported_or_a_difference() {
    let s = one_table(1);
    assert!(matches!(
        s.find_difference("SELECT 1 / 0 AS n FROM t", "SELECT 0 AS n FROM t", &[]),
        Finding::Failed { message, .. } if message.contains("division by zero")
    ));
}

// ---------------------------------------------------------------------------------------------
// the fanout witness
// ---------------------------------------------------------------------------------------------

const REVENUE_WITH_JOIN: &str = "SELECT SUM(o.amount) AS revenue FROM orders AS o LEFT JOIN promotions AS p ON p.order_id = o.order_id";
const REVENUE_PLAIN: &str = "SELECT SUM(amount) AS revenue FROM orders";

fn orders_promotions() -> Space {
    space(
        vec![
            TableShape::new(
                "orders",
                vec![Column::key("order_id"), Column::int("amount")],
            ),
            TableShape::new(
                "promotions",
                vec![Column::key("promo_id"), Column::key("order_id")],
            ),
        ],
        2,
    )
}

fn promotion_unique() -> Premise {
    Premise::new(
        "promotions_order_id_unique",
        "at most one promotion row per non-NULL order_id",
        "SELECT order_id FROM promotions WHERE order_id IS NOT NULL GROUP BY order_id HAVING COUNT(*) > 1",
    )
}

#[test]
fn a_promotions_fanout_is_found_shrunk_and_replayable() {
    let s = orders_promotions();
    let unique = promotion_unique();

    // under the premise the finite space agrees; that is bounded evidence, not a proof
    match s.find_difference(
        REVENUE_WITH_JOIN,
        REVENUE_PLAIN,
        std::slice::from_ref(&unique),
    ) {
        Finding::AgreementWithinBounds(c) => assert!(c.skipped_by_premises > 0 && c.compared > 0),
        other => panic!("{other:?}"),
    }

    // without it a fanout shows up
    let found = s.find_difference(REVENUE_WITH_JOIN, REVENUE_PLAIN, &[]);
    let d = found.difference().expect("fanout without the premise");
    assert_eq!(d.only_left.len(), 1);
    assert_eq!(d.only_right.len(), 1);

    // shrink while the premise stays violated: one order, two promotions on it
    let shrunk = s
        .shrink(
            REVENUE_WITH_JOIN,
            REVENUE_PLAIN,
            &d.database,
            &Preserve {
                holds: vec![],
                violates: vec![unique.clone()],
            },
            &ShrinkBounds::default(),
        )
        .expect("reproducible");
    assert!(shrunk.one_minimal && shrunk.stopped_by.is_none());
    assert_eq!(
        ints(&rows(&shrunk.database, "orders")),
        vec![vec![Some(1), Some(1)]]
    );
    assert_eq!(
        ints(&rows(&shrunk.database, "promotions")),
        vec![vec![Some(1), Some(1)], vec![Some(1), Some(1)]]
    );
    assert_eq!(
        shrunk.left.rows,
        vec![vec![Value::Int(2)]],
        "the amount is counted twice"
    );
    assert_eq!(shrunk.right.rows, vec![vec![Value::Int(1)]]);

    // export, parse back and replay
    let replay = Replay::capture(
        &s,
        REVENUE_WITH_JOIN,
        REVENUE_PLAIN,
        &shrunk.database,
        std::slice::from_ref(&unique),
        "fanout: two promotions on one order",
    )
    .unwrap();
    assert!(replay.is_difference());
    assert_eq!(replay.premises[0].1, PremiseState::Violated);
    replay.verify().expect("fresh record replays");

    let witness = replay.to_witness_json();
    assert_eq!(
        witness,
        json!({
            "tables": {
                "orders": [{"order_id": 1, "amount": 1}],
                "promotions": [{"promo_id": 1, "order_id": 1}, {"promo_id": 1, "order_id": 1}],
            },
            "left_bag": [[2]],
            "right_bag": [[1]],
        })
    );
    let sql = replay.setup_sql();
    assert!(
        sql.contains("CREATE TEMP TABLE orders (order_id INT64, amount INT64);"),
        "{sql}"
    );
    assert!(
        sql.contains("INSERT INTO promotions VALUES (1, 1), (1, 1);"),
        "{sql}"
    );

    let doc: serde_json::Value =
        serde_json::from_str(&replay.to_replay_json().to_string()).unwrap();
    assert_eq!(doc["witness"], witness);
    assert_eq!(doc["claim"], "checked_difference");
    let back = Replay::from_replay_json(&doc).expect("parses");
    back.verify().expect("round trip replays");
    assert_eq!(back.to_witness_json(), witness);
}

#[test]
fn a_stale_or_edited_replay_fails_verification() {
    let s = orders_promotions();
    let unique = promotion_unique();
    let d = s.find_difference(REVENUE_WITH_JOIN, REVENUE_PLAIN, &[]);
    let db = &d.difference().unwrap().database;
    let replay = Replay::capture(&s, REVENUE_WITH_JOIN, REVENUE_PLAIN, db, &[unique], "").unwrap();
    let doc = replay.to_replay_json();

    let mut bag = doc.clone();
    bag["witness"]["left_bag"] = json!([[999]]);
    assert!(Replay::from_replay_json(&bag)
        .unwrap()
        .verify()
        .unwrap_err()
        .contains("left bag"));

    let mut premise = doc.clone();
    premise["premises"][0]["state"] = json!("holds");
    assert!(Replay::from_replay_json(&premise)
        .unwrap()
        .verify()
        .unwrap_err()
        .contains("premise"));

    let mut claim = doc.clone();
    claim["claim"] = json!("no_difference_on_this_database");
    assert!(Replay::from_replay_json(&claim)
        .unwrap()
        .verify()
        .unwrap_err()
        .contains("claim"));

    let mut format = doc;
    format["format"] = json!("other");
    assert!(Replay::from_replay_json(&format).is_err());
}

#[test]
fn count_distinct_makes_the_same_fanout_irrelevant_on_the_finite_space() {
    let s = orders_promotions();
    // the duplicated promotions that broke the revenue sum cannot change the distinct count
    let joined = "SELECT COUNT(DISTINCT o.order_id) AS n FROM orders AS o LEFT JOIN promotions AS p ON p.order_id = o.order_id";
    let plain = "SELECT COUNT(DISTINCT order_id) AS n FROM orders";
    match s.find_difference(joined, plain, &[]) {
        Finding::AgreementWithinBounds(c) => assert_eq!(c.skipped_by_premises, 0),
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// a NULL defeats a proposed rule
// ---------------------------------------------------------------------------------------------

const NOT_IN: &str = "SELECT k FROM a WHERE k NOT IN (SELECT k FROM b)";
const NOT_EXISTS: &str = "SELECT k FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k)";

fn a_b() -> Space {
    space(
        vec![
            TableShape::new("a", vec![Column::key("k")]),
            TableShape::new("b", vec![Column::key("k")]),
        ],
        2,
    )
}

fn not_null(table: &str) -> Premise {
    Premise::new(
        &format!("{table}_k_not_null"),
        "k is never NULL",
        &format!("SELECT k FROM {table} WHERE k IS NULL"),
    )
}

#[test]
fn a_null_defeats_not_in_to_not_exists_and_the_shrunk_witness_keeps_the_premises_straight() {
    let s = a_b();
    let (a_nn, b_nn) = (not_null("a"), not_null("b"));

    // with both keys non-NULL the finite space agrees (bounded evidence only)
    assert!(matches!(
        s.find_difference(NOT_IN, NOT_EXISTS, &[a_nn.clone(), b_nn.clone()]),
        Finding::AgreementWithinBounds(_)
    ));
    // assuming only the left key is non-NULL is not enough: a NULL in b defeats the rule
    let found = s.find_difference(NOT_IN, NOT_EXISTS, std::slice::from_ref(&a_nn));
    let d = found.difference().expect("a NULL in b.k");
    assert!(d.database.tables["b"].rows.iter().any(|r| r[0].is_null()));

    let shrunk = s
        .shrink(
            NOT_IN,
            NOT_EXISTS,
            &d.database,
            &Preserve {
                holds: vec![a_nn.clone()],
                violates: vec![b_nn.clone()],
            },
            &ShrinkBounds::default(),
        )
        .unwrap();
    assert_eq!(ints(&rows(&shrunk.database, "a")), vec![vec![Some(1)]]);
    assert_eq!(rows(&shrunk.database, "b"), vec![vec![Value::Null]]);
    assert!(
        shrunk.left.rows.is_empty(),
        "NOT IN over a NULL is never true"
    );
    assert_eq!(shrunk.right.rows, vec![vec![Value::Int(1)]]);

    // the same difference with the premises the other way round is a different witness
    let flipped = s
        .shrink(
            NOT_IN,
            NOT_EXISTS,
            &d.database,
            &Preserve {
                holds: vec![b_nn],
                violates: vec![a_nn],
            },
            &ShrinkBounds::default(),
        )
        .unwrap_err();
    assert!(
        matches!(flipped, ShrinkError::NotReproducible(_)),
        "{flipped:?}"
    );
}

#[test]
fn shrinking_stops_at_its_bound_and_says_it_is_not_minimal() {
    let s = a_b();
    let d = s.find_difference(NOT_IN, NOT_EXISTS, &[]);
    let start = &d.difference().unwrap().database;
    let tiny = ShrinkBounds {
        max_evaluations: 2,
        ..ShrinkBounds::default()
    };
    let r = s
        .shrink(NOT_IN, NOT_EXISTS, start, &Preserve::default(), &tiny)
        .unwrap();
    assert_eq!(r.stopped_by, Some(Bound::CaseLimit));
    assert!(!r.one_minimal);
    // the result still differs: shrinking never trades the property for size
    assert_ne!(r.left.rows, r.right.rows);
}
