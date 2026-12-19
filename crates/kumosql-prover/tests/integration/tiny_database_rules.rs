//! Focused tests of the tiny-database support in `tests/tiny_databases` (issue #98).
//!
//! Offline, deterministic and small: every space here has a few thousand databases at most and the
//! only engine is the in-repo evaluator. Run with
//! `cargo test -p kumosql-prover --test tiny_database_rules -j 2`.

#[path = "../tiny_databases/mod.rs"]
mod tiny_databases;

use std::time::Duration;

use kumosql_prover::eval::{Database, Table};
use kumosql_prover::Value;
use serde_json::json;
use tiny_databases::{
    Bound, Bounds, Column, DifferenceKind, Finding, Origin, Premise, PremiseState, Preserve,
    Replay, ShrinkBounds, ShrinkError, Space, SpaceError, TableShape,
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
            &[],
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
            std::slice::from_ref(&a_nn),
            &Preserve {
                holds: vec![],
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
            &[],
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
        .shrink(NOT_IN, NOT_EXISTS, start, &[], &Preserve::default(), &tiny)
        .unwrap();
    assert_eq!(r.stopped_by, Some(Bound::CaseLimit));
    assert!(!r.one_minimal);
    // the result still differs: shrinking never trades the property for size
    assert_ne!(r.left.rows, r.right.rows);
}

// ---------------------------------------------------------------------------------------------
// run-time failures are per database and never agreement
// ---------------------------------------------------------------------------------------------

fn accounted(c: &tiny_databases::Coverage) -> usize {
    c.compared + c.skipped_by_premises + c.runtime_errors + c.unsupported_databases
}

#[test]
fn a_precision_seed_overflow_is_counted_and_does_not_hide_a_later_witness() {
    // the `precision` seed holds 2^53; times 1024 that is 2^63, which overflows INT64. The right
    // side filters that row out first, so only the left query fails there.
    let s = space(vec![TableShape::new("t", vec![Column::int("x")])], 1);
    let left = "SELECT x * 1024 AS y FROM t";
    let right = "SELECT x * 1024 AS y FROM t WHERE x < 2";
    let found = s.find_difference(left, right, &[]);
    let d = found
        .difference()
        .expect("the later database with x = 2 is a witness");
    assert_eq!(d.origin, Origin::Enumerated);
    assert_eq!(d.only_left, vec![vec![Value::Int(2048)]]);
    assert_eq!(d.coverage.runtime_errors, 1);
    assert_eq!(d.coverage.one_sided_errors, 1);
    let first = d.coverage.first_error.as_ref().expect("first error");
    assert_eq!(first.origin, Origin::Seed("precision"));
    assert!(first.message.contains("overflow"), "{first:?}");
    assert_eq!(accounted(&d.coverage), d.coverage.examined);

    // the same failure with nothing to find afterwards is a failure, never agreement
    let same = s.find_difference(left, left, &[]);
    match &same {
        Finding::Failed { message, coverage } => {
            assert_eq!(coverage.runtime_errors, 1);
            assert!(coverage.compared > 0);
            assert!(message.contains("1 of"), "{message}");
            assert!(message.contains("overflow"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!same.is_agreement());
}

#[test]
fn zero_comparisons_are_never_agreement() {
    let s = one_table(2);
    // a premise no database satisfies: everything is skipped
    let never = Premise::new("never", "no database satisfies it", "SELECT 1 AS v");
    match s.find_difference("SELECT x FROM t", "SELECT x FROM t", &[never]) {
        Finding::NoComparisons(c) => {
            assert_eq!(c.compared, 0);
            assert_eq!(c.skipped_by_premises, c.examined);
            assert!(c.examined > 0);
        }
        other => panic!("{other:?}"),
    }
    // a query that fails on every database: nothing compared either
    match s.find_difference("SELECT 1 / 0 AS n", "SELECT 1 AS n", &[]) {
        Finding::Failed { message, coverage } => {
            assert_eq!(coverage.compared, 0);
            assert_eq!(coverage.runtime_errors, coverage.examined);
            assert_eq!(coverage.one_sided_errors, coverage.examined);
            assert!(message.contains("division by zero"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // both sides failing is not one-sided
    match s.find_difference("SELECT 1 / 0 AS n", "SELECT 2 / 0 AS n", &[]) {
        Finding::Failed { coverage, .. } => assert_eq!(coverage.one_sided_errors, 0),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_premise_that_fails_at_run_time_skips_that_database_and_is_counted() {
    let s = one_table(1);
    // `1 / 0` is evaluated for every row, so the premise errors on every non-empty table
    let boom = Premise::new("boom", "fails when it has a row", "SELECT 1 / 0 FROM t");
    match s.find_difference("SELECT x FROM t", "SELECT x FROM t", &[boom]) {
        Finding::Failed { coverage, message } => {
            assert_eq!(coverage.compared, 1, "only the empty database is decidable");
            assert!(coverage.runtime_errors > 0);
            assert_eq!(accounted(&coverage), coverage.examined);
            assert!(message.contains("premise boom"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// exact typed comparison
// ---------------------------------------------------------------------------------------------

#[test]
fn comparison_is_exact_not_group_key_rounded() {
    // the old key rounds to 12 digits and says these are the same value
    assert_eq!(
        Value::Float(0.1 + 0.2).group_key(),
        Value::Float(0.3).group_key()
    );
    let s = space(vec![TableShape::new("m", vec![Column::float("x")])], 1);
    let found = s.find_difference(
        "SELECT 0.1 + 0.2 AS v FROM m",
        "SELECT 0.3 AS v FROM m",
        &[],
    );
    let d = found.difference().expect("0.1 + 0.2 is not 0.3");
    assert_eq!(d.kind, DifferenceKind::Rows);
    assert!(!d.only_left.is_empty());
    assert_eq!(d.only_left.len(), d.only_right.len());

    // NUMERIC arithmetic is exact: no difference
    let exact = s.find_difference(
        "SELECT NUMERIC '0.1' + NUMERIC '0.2' AS v FROM m",
        "SELECT NUMERIC '0.3' AS v FROM m",
        &[],
    );
    assert!(exact.is_agreement(), "{exact:?}");
}

#[test]
fn multiplicities_and_names_count() {
    let t = one_table(2);
    // an identical duplicate is a difference of multiplicity
    let dup = t.find_difference("SELECT x FROM t", "SELECT DISTINCT x FROM t", &[]);
    let d = dup.difference().expect("a duplicate row");
    assert_eq!(d.only_left.len(), 1);
    assert!(d.only_right.is_empty());

    // equal rows under different names: shape-only, neither agreement nor a row difference
    match t.find_difference("SELECT x AS a FROM t", "SELECT x AS b FROM t", &[]) {
        Finding::ShapeOnlyDifference { first, coverage } => {
            assert_eq!(first.kind, DifferenceKind::ColumnNames);
            assert!(coverage.shape_only_differences > 0);
            assert_eq!(coverage.shape_only_differences, coverage.compared);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_int_and_a_float_with_equal_values_differ_in_shape_only() {
    let t = one_table(1);
    let found = t.find_difference("SELECT 1 AS v FROM t", "SELECT 1.0 AS v FROM t", &[]);
    match &found {
        Finding::ShapeOnlyDifference { first, .. } => {
            assert_eq!(first.kind, DifferenceKind::ValueTypes)
        }
        other => panic!("{other:?}"),
    }
    assert!(found.difference().is_none() && !found.is_agreement());
    // a real value difference is still a row difference after widening
    let rows = t.find_difference("SELECT 1 AS v FROM t", "SELECT 2.0 AS v FROM t", &[]);
    assert_eq!(
        rows.difference().expect("1 is not 2.0").kind,
        DifferenceKind::Rows
    );
    // and a row difference found after a shape-only one is not hidden by it
    let both = t.find_difference(
        "SELECT x AS v FROM t",
        "SELECT CAST(x AS FLOAT64) AS v FROM t",
        &[],
    );
    assert!(
        matches!(both, Finding::ShapeOnlyDifference { .. }),
        "{both:?}"
    );
}

#[test]
fn mixed_if_coercion_is_unsupported_not_compared() {
    // BigQuery types this column FLOAT64; the evaluator returns INT64 1 and FLOAT64 1.5 as they come
    let t = one_table(2);
    let sql = "SELECT IF(x = 1, 1, 1.5) AS v FROM t";
    let found = t.find_difference(sql, sql, &[]);
    match &found {
        Finding::Unsupported { reason, coverage } => {
            assert!(coverage.unsupported_databases > 0);
            assert!(
                coverage.compared > 0,
                "databases with one branch still compare"
            );
            assert_eq!(accounted(coverage), coverage.examined);
            assert!(reason.contains("mixes value types"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!found.is_agreement());
}

#[test]
fn documented_limit_a_typed_null_and_the_schema_are_not_available() {
    // The evaluator returns a bare NULL, so an INT64 NULL and a STRING NULL look the same. This is
    // a known blind spot of the support (see the module docs), asserted here so it stays visible:
    // agreement on such results says nothing about the result schema.
    let t = one_table(1);
    let found = t.find_difference(
        "SELECT CAST(NULL AS INT64) AS v FROM t",
        "SELECT CAST(NULL AS STRING) AS v FROM t",
        &[],
    );
    assert!(found.is_agreement(), "{found:?}");
}

// ---------------------------------------------------------------------------------------------
// shrinking keeps the assumed premises and rejects malformed input
// ---------------------------------------------------------------------------------------------

const COUNT: &str = "SELECT COUNT(*) AS n FROM t";
const ONE: &str = "SELECT 1 AS n";

fn unique_k() -> Premise {
    Premise::new(
        "k_unique",
        "k is unique",
        "SELECT k FROM t GROUP BY k HAVING COUNT(*) > 1",
    )
}

fn t_database(rows: Vec<Vec<Value>>) -> Database {
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["k".into()],
            rows,
        },
    );
    db
}

#[test]
fn shrinking_keeps_the_premises_the_search_assumed() {
    let s = k_table(2);
    let unique = unique_k();
    let start = t_database(vec![vec![Value::Int(1)], vec![Value::Int(2)]]);

    // simplifying the cell 2 to 1 would still differ but would break the assumed premise
    let kept = s
        .shrink(
            COUNT,
            ONE,
            &start,
            std::slice::from_ref(&unique),
            &Preserve::default(),
            &ShrinkBounds::default(),
        )
        .unwrap();
    assert_eq!(rows(&kept.database, "t"), rows(&start, "t"));
    assert!(kept.one_minimal);
    assert_eq!(kept.cells_simplified, 0);

    // without the premise the same start shrinks into a violation: that is what the guard prevents
    let unguarded = s
        .shrink(
            COUNT,
            ONE,
            &start,
            &[],
            &Preserve::default(),
            &ShrinkBounds::default(),
        )
        .unwrap();
    assert_eq!(
        rows(&unguarded.database, "t"),
        vec![vec![Value::Int(1)], vec![Value::Int(1)]]
    );

    // a Difference remembers its assumed premises and shrink_difference applies them
    let found = s.find_difference(COUNT, ONE, std::slice::from_ref(&unique));
    let d = found
        .difference()
        .expect("two distinct keys: 2 rows is not 1");
    assert_eq!(d.assumed.len(), 1);
    assert_eq!(d.assumed[0].id, "k_unique");
    let via = s
        .shrink_difference(
            COUNT,
            ONE,
            d,
            &Preserve::default(),
            &ShrinkBounds::default(),
        )
        .unwrap();
    assert!(tiny_databases::premise_state(&via.database, &unique) == Ok(PremiseState::Holds));
}

#[test]
fn a_premise_cannot_be_required_to_hold_and_to_be_violated() {
    let s = k_table(2);
    let unique = unique_k();
    let start = t_database(vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
    for (assumed, keep) in [
        (
            vec![unique.clone()],
            Preserve {
                holds: vec![],
                violates: vec![unique.clone()],
            },
        ),
        (
            vec![],
            Preserve {
                holds: vec![unique.clone()],
                violates: vec![unique.clone()],
            },
        ),
    ] {
        assert_eq!(
            s.shrink(
                COUNT,
                ONE,
                &start,
                &assumed,
                &keep,
                &ShrinkBounds::default()
            )
            .unwrap_err(),
            ShrinkError::Contradictory("k_unique".into())
        );
    }
    // a start that does not differ is not reproducible
    let same = t_database(vec![vec![Value::Int(1)]]);
    assert!(matches!(
        s.shrink(
            COUNT,
            ONE,
            &same,
            &[],
            &Preserve::default(),
            &ShrinkBounds::default()
        ),
        Err(ShrinkError::NotReproducible(_))
    ));
}

#[test]
fn shrinking_rejects_a_malformed_start_without_panicking() {
    let s = space(
        vec![
            TableShape::new("t", vec![Column::key("k").not_null()]),
            TableShape::new("w", vec![Column::text("s"), Column::float("f")]),
        ],
        2,
    );
    let ok = |t: Vec<Vec<Value>>, w: Vec<Vec<Value>>| {
        let mut db = Database::new();
        db.insert(
            "t",
            Table {
                columns: vec!["k".into()],
                rows: t,
            },
        );
        db.insert(
            "w",
            Table {
                columns: vec!["s".into(), "f".into()],
                rows: w,
            },
        );
        db
    };
    let good_w = vec![Value::Str("a".into()), Value::Float(0.1)];
    let good = ok(vec![vec![Value::Int(1)]], vec![good_w.clone()]);
    s.validate_database(&good).expect("well formed");

    let mut missing = good.clone();
    missing.tables.shift_remove("w");
    let mut extra = good.clone();
    extra.insert("zzz", Table::default());
    let mut columns = good.clone();
    columns.tables.get_mut("t").unwrap().columns = vec!["other".into()];
    let cases: Vec<(&str, Database)> = vec![
        ("missing table", missing),
        ("extra table", extra),
        ("wrong columns", columns),
        ("empty database", Database::new()),
        ("short row", ok(vec![vec![]], vec![good_w.clone()])),
        (
            "wide row",
            ok(
                vec![vec![Value::Int(1), Value::Int(1)]],
                vec![good_w.clone()],
            ),
        ),
        (
            "wrong type",
            ok(vec![vec![Value::Str("1".into())]], vec![good_w.clone()]),
        ),
        (
            "NULL in a NOT NULL column",
            ok(vec![vec![Value::Null]], vec![good_w.clone()]),
        ),
        (
            "int outside the pool",
            ok(vec![vec![Value::Int(7)]], vec![good_w.clone()]),
        ),
        (
            "an int in a float column",
            ok(
                vec![vec![Value::Int(1)]],
                vec![vec![Value::Str("a".into()), Value::Int(1)]],
            ),
        ),
        (
            "a float one ulp off the pool",
            ok(
                vec![vec![Value::Int(1)]],
                vec![vec![Value::Str("a".into()), Value::Float(0.1 + 0.2)]],
            ),
        ),
        (
            "text outside the pool",
            ok(
                vec![vec![Value::Int(1)]],
                vec![vec![Value::Str("secret-token".into()), Value::Float(0.1)]],
            ),
        ),
    ];
    for (label, db) in cases {
        let err = s
            .shrink(
                "SELECT k FROM t",
                "SELECT k FROM t WHERE k < 0",
                &db,
                &[],
                &Preserve::default(),
                &ShrinkBounds::default(),
            )
            .expect_err(label);
        match err {
            ShrinkError::Malformed(m) => {
                assert!(!m.contains("secret-token"), "{label}: values leak: {m}")
            }
            other => panic!("{label}: {other:?}"),
        }
        assert!(
            Replay::capture(&s, "SELECT k FROM t", "SELECT k FROM t", &db, &[], "").is_err(),
            "{label}: capture must reject it too"
        );
    }
}

#[test]
fn a_misdeclared_space_is_rejected_beyond_size() {
    let t = |name: &str, cols: Vec<Column>| TableShape::new(name, cols);
    assert_eq!(
        Space::new(
            vec![
                t("a", vec![Column::key("k")]),
                t("A", vec![Column::key("k")])
            ],
            Default::default()
        )
        .unwrap_err(),
        SpaceError::DuplicateTable("a".into())
    );
    assert!(matches!(
        Space::new(
            vec![t("a", vec![Column::key("k"), Column::int("K")])],
            Default::default()
        ),
        Err(SpaceError::DuplicateColumn { .. })
    ));
    for bad in ["a b", "1a", "t;DROP", "", "a.b", "é"] {
        assert!(
            matches!(
                Space::new(vec![t(bad, vec![Column::key("k")])], Default::default()),
                Err(SpaceError::BadName(_))
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        Space::new(
            vec![t(
                "a",
                vec![Column::key("k").with_pool(vec![Value::Str("x".into())])]
            )],
            Default::default()
        ),
        Err(SpaceError::PoolType { .. })
    ));
}

// ---------------------------------------------------------------------------------------------
// replay validation
// ---------------------------------------------------------------------------------------------

fn captured_fanout() -> (Space, Replay) {
    let s = orders_promotions();
    let d = s.find_difference(REVENUE_WITH_JOIN, REVENUE_PLAIN, &[]);
    let db = &d.difference().unwrap().database;
    let r = Replay::capture(
        &s,
        REVENUE_WITH_JOIN,
        REVENUE_PLAIN,
        db,
        &[promotion_unique()],
        "",
    )
    .unwrap();
    (s, r)
}

#[test]
fn replay_rejects_malformed_documents_without_panicking() {
    let (_, replay) = captured_fanout();
    let doc = replay.to_replay_json();
    Replay::from_replay_json(&doc).expect("the pristine document parses");

    let mutate = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut d = doc.clone();
        f(&mut d);
        d
    };
    let cases: Vec<(&str, serde_json::Value)> = vec![
        ("not an object", json!([1, 2])),
        ("null", json!(null)),
        ("unknown top-level key", mutate(&|d| d["extra"] = json!(1))),
        (
            "missing top-level key",
            mutate(&|d| {
                d.as_object_mut().unwrap().remove("left_sql");
            }),
        ),
        (
            "missing columns key",
            mutate(&|d| {
                d.as_object_mut().unwrap().remove("left_columns");
            }),
        ),
        ("wrong format", mutate(&|d| d["format"] = json!("v0"))),
        ("unknown claim", mutate(&|d| d["claim"] = json!("proved"))),
        (
            "witness extra key",
            mutate(&|d| d["witness"]["extra"] = json!([])),
        ),
        (
            "witness missing bag",
            mutate(&|d| {
                d["witness"].as_object_mut().unwrap().remove("right_bag");
            }),
        ),
        (
            "witness extra table",
            mutate(&|d| d["witness"]["tables"]["ghost"] = json!([])),
        ),
        (
            "witness missing table",
            mutate(&|d| {
                d["witness"]["tables"]
                    .as_object_mut()
                    .unwrap()
                    .remove("promotions");
            }),
        ),
        (
            "row missing a column",
            mutate(&|d| {
                d["witness"]["tables"]["orders"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("amount");
            }),
        ),
        (
            "row with an extra column",
            mutate(&|d| {
                d["witness"]["tables"]["orders"][0]["bonus"] = json!(1);
            }),
        ),
        (
            "row not an object",
            mutate(&|d| d["witness"]["tables"]["orders"][0] = json!([1, 1])),
        ),
        (
            "cell of the wrong type",
            mutate(&|d| {
                d["witness"]["tables"]["orders"][0]["amount"] = json!("one");
            }),
        ),
        (
            "float in an int cell",
            mutate(&|d| {
                d["witness"]["tables"]["orders"][0]["amount"] = json!(1.5);
            }),
        ),
        (
            "non-canonical column type",
            mutate(&|d| d["schema"]["orders"][0]["type"] = json!("INTEGER")),
        ),
        (
            "unknown column type",
            mutate(&|d| d["schema"]["orders"][0]["type"] = json!("JSON")),
        ),
        (
            "schema column with extra key",
            mutate(&|d| d["schema"]["orders"][0]["extra"] = json!(1)),
        ),
        (
            "schema without columns",
            mutate(&|d| d["schema"]["orders"] = json!([])),
        ),
        (
            "unsafe table name",
            mutate(&|d| {
                let o = d["schema"].as_object_mut().unwrap();
                let cols = o.remove("orders").unwrap();
                o.insert("orders; DROP TABLE x".into(), cols);
            }),
        ),
        (
            "tampered setup_sql",
            mutate(&|d| d["setup_sql"] = json!("DROP TABLE orders;")),
        ),
        (
            "setup_sql with another value",
            mutate(&|d| {
                let s = d["setup_sql"].as_str().unwrap().replace("(1, 1)", "(1, 2)");
                d["setup_sql"] = json!(s);
            }),
        ),
        (
            "bag row of the wrong width",
            mutate(&|d| d["witness"]["left_bag"] = json!([[1, 2]])),
        ),
        (
            "bag not an array",
            mutate(&|d| d["witness"]["left_bag"] = json!("x")),
        ),
        (
            "bag row not an array",
            mutate(&|d| d["witness"]["left_bag"] = json!([5])),
        ),
        (
            "premise state",
            mutate(&|d| d["premises"][0]["state"] = json!("maybe")),
        ),
        (
            "premise extra key",
            mutate(&|d| d["premises"][0]["extra"] = json!(1)),
        ),
        (
            "duplicate premise ids",
            mutate(&|d| {
                let p = d["premises"][0].clone();
                d["premises"].as_array_mut().unwrap().push(p);
            }),
        ),
        (
            "columns not strings",
            mutate(&|d| d["left_columns"] = json!([1])),
        ),
        ("note not a string", mutate(&|d| d["note"] = json!(null))),
    ];
    for (label, bad) in cases {
        assert!(
            Replay::from_replay_json(&bad).is_err(),
            "{label} was accepted"
        );
    }
}

#[test]
fn replay_validates_a_hand_built_record_before_running_it() {
    let (_, good) = captured_fanout();
    let mut bad = good.clone();
    bad.tables[0].1[0].pop(); // a short row
    assert!(bad.verify().is_err());
    let mut bad = good.clone();
    bad.schema[0].0 = "x; DROP".into();
    assert!(bad.verify().is_err());
    let mut bad = good.clone();
    bad.left_bag = vec![vec![json!(2), json!(2)]]; // wider than the left columns
    assert!(bad.verify().is_err());
    good.verify().expect("the original is fine");
}

#[test]
fn replay_does_not_depend_on_row_bag_or_table_order_but_counts_multiplicity() {
    // zeta before alpha in the space, three rows with a duplicate, two distinct results
    let s = space(
        vec![
            TableShape::new("zeta", vec![Column::key("k")]),
            TableShape::new("alpha", vec![Column::key("k")]),
        ],
        3,
    );
    let (left, right) = ("SELECT k FROM zeta", "SELECT k FROM zeta WHERE k <> 2");
    let mut db = Database::new();
    db.insert(
        "zeta",
        Table {
            columns: vec!["k".into()],
            rows: vec![
                vec![Value::Int(2)],
                vec![Value::Int(1)],
                vec![Value::Int(2)],
            ],
        },
    );
    db.insert(
        "alpha",
        Table {
            columns: vec!["k".into()],
            rows: vec![vec![Value::Null]],
        },
    );
    let replay = Replay::capture(&s, left, right, &db, &[], "order test").unwrap();
    assert!(replay.is_difference());
    replay.verify().unwrap();
    let doc = replay.to_replay_json();
    // canonical table order, whatever the declaration order was
    assert_eq!(replay.schema[0].0, "alpha");
    assert!(replay.setup_sql().starts_with("CREATE TEMP TABLE alpha"));

    // reverse every bag and every table: the same record
    let mut shuffled = doc.clone();
    for side in ["left_bag", "right_bag"] {
        shuffled["witness"][side].as_array_mut().unwrap().reverse();
    }
    shuffled["witness"]["tables"]["zeta"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let back = Replay::from_replay_json(&shuffled).expect("order is irrelevant");
    back.verify().expect("and still replays");
    assert_eq!(back.to_replay_json(), doc, "the record is canonical");

    // one copy of a duplicate fewer is a different bag
    let mut fewer = doc.clone();
    let l = fewer["witness"]["left_bag"].as_array_mut().unwrap();
    let at = l.iter().position(|r| r == &json!([2])).unwrap();
    l.remove(at);
    assert!(Replay::from_replay_json(&fewer)
        .unwrap()
        .verify()
        .unwrap_err()
        .contains("left bag"));
}

#[test]
fn a_shape_only_replay_says_so_and_keeps_the_93_witness_shape() {
    let t = one_table(1);
    let (left, right) = ("SELECT x AS a FROM t", "SELECT x AS b FROM t");
    let found = t.find_difference(left, right, &[]);
    let Finding::ShapeOnlyDifference { first, .. } = found else {
        panic!("{found:?}")
    };
    let replay = Replay::capture(&t, left, right, &first.database, &[], "names only").unwrap();
    assert!(!replay.is_difference());
    replay.verify().unwrap();
    let doc = replay.to_replay_json();
    assert_eq!(doc["claim"], "shape_only_column_names");
    assert_eq!(doc["left_columns"], json!(["a"]));
    assert_eq!(doc["right_columns"], json!(["b"]));
    // the witness itself keeps exactly the #93 members; the bags are equal, honestly
    let witness = doc["witness"].as_object().unwrap();
    assert_eq!(
        witness.keys().map(String::as_str).collect::<Vec<_>>(),
        ["left_bag", "right_bag", "tables"]
    );
    assert_eq!(witness["left_bag"], witness["right_bag"]);
    Replay::from_replay_json(&doc).unwrap().verify().unwrap();

    // relabelling it as a row difference is caught
    let mut lie = doc;
    lie["claim"] = json!("checked_difference");
    assert!(Replay::from_replay_json(&lie)
        .unwrap()
        .verify()
        .unwrap_err()
        .contains("claim"));
}

#[test]
fn exact_values_survive_a_replay_round_trip_through_json_text() {
    // 2^53 + 1 is exact as INT64 and lost as FLOAT64; 0.1 + 0.2 is not 0.3
    let s = space(
        vec![TableShape::new(
            "t",
            vec![Column::int("x"), Column::float("f")],
        )],
        1,
    );
    let (left, right) = (
        "SELECT x + 0 AS v FROM t",
        "SELECT CAST(CAST(x AS FLOAT64) AS INT64) AS v FROM t",
    );
    let found = s.find_difference(left, right, &[]);
    let d = found
        .difference()
        .expect("2^53 + 1 does not survive FLOAT64");
    assert_eq!(d.origin, Origin::Seed("precision"));
    let replay = Replay::capture(&s, left, right, &d.database, &[], "precision seed").unwrap();
    replay.verify().unwrap();
    let text = replay.to_replay_json().to_string();
    assert!(text.contains("9007199254740993"), "{text}");
    let back = Replay::from_replay_json(&serde_json::from_str(&text).unwrap()).unwrap();
    back.verify().unwrap();
    assert_eq!(back.to_replay_json(), replay.to_replay_json());
}

fn k_table(max_rows: usize) -> Space {
    space(vec![TableShape::new("t", vec![Column::key("k")])], max_rows)
}
