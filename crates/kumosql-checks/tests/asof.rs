//! `asof`: the diagnosis admits "at most one match" only from an applicable passing run, and the
//! conclusion holds on the in-repo evaluator for every small bag the generated overlap check
//! passes. Coverage is never implied. Nothing here touches a warehouse.

use kumosql_checks::asof::{
    diagnose, AsOfAssumption, AsOfContext, AsOfJoin, Coverage, Edge, JoinNullBound, MatchBound,
    OverlapRun, ReasonCode,
};
use kumosql_checks::periods::{NullBound, PeriodOverlap};
use kumosql_checks::TypedCheckError;
use kumosql_facts::{SnapshotId, Timestamp};
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

const TABLE: &str = "proj.ds.prices";
const COLUMNS: [&str; 3] = ["product_id", "valid_from", "valid_to"];
const NOW: Timestamp = Timestamp(1_000_000);

fn rule() -> PeriodOverlap {
    PeriodOverlap::new(TABLE, ["product_id"], "valid_from", "valid_to")
}

fn join() -> AsOfJoin {
    AsOfJoin::half_open(
        TABLE,
        [("pid", "product_id")],
        "valid_from",
        "valid_to",
        "t",
    )
}

fn live() -> AsOfContext {
    AsOfContext::live(NOW)
}

fn codes(d: &kumosql_checks::asof::AsOfDiagnosis) -> Vec<ReasonCode> {
    d.reasons.iter().map(|r| r.code).collect()
}

// ---------------------------------------------------------------------------------------------
// Admission
// ---------------------------------------------------------------------------------------------

#[test]
fn fresh_live_pass_admits_at_most_one_with_assumption() {
    let run = OverlapRun::passed(rule(), Timestamp(NOW.0 - 60));
    let d = diagnose(&join(), &[run], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::AtMostOne);
    assert_eq!(d.coverage, Coverage::NotEstablished);
    assert!(d.left_join_preserves_probe_rows());
    assert_eq!(d.admitted_run, Some(0));
    assert_eq!(
        d.assumptions,
        [AsOfAssumption::UnchangedSinceRun {
            observed_at: Timestamp(NOW.0 - 60)
        }]
    );
    assert_eq!(
        d.model,
        ["joins/AsOf.atMostOne", "joins/AsOf.leftRows_preserved"]
    );
}

#[test]
fn pinned_snapshot_pass_admits_without_assumption() {
    let ctx = AsOfContext::on_snapshot("s1", NOW);
    // age does not matter for a pinned snapshot
    let run = OverlapRun::passed(rule(), Timestamp(0)).on_snapshot("s1");
    let d = diagnose(&join(), &[run], &ctx).unwrap();
    assert_eq!(d.matches, MatchBound::AtMostOne);
    assert!(d.assumptions.is_empty());
}

#[test]
fn missing_evidence_withholds() {
    let d = diagnose(&join(), &[], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
    assert!(!d.left_join_preserves_probe_rows());
    assert_eq!(codes(&d), [ReasonCode::NoEvidence]);
    assert!(d.model.is_empty());
    assert_eq!(d.coverage, Coverage::NotEstablished);
}

#[test]
fn unusable_runs_withhold_with_reasons() {
    let ctx = AsOfContext::on_snapshot("s1", NOW);
    let cases: Vec<(OverlapRun, ReasonCode)> = vec![
        (
            OverlapRun::inconclusive(rule(), NOW).on_snapshot("s1"),
            ReasonCode::Inconclusive,
        ),
        (
            OverlapRun::passed(rule(), NOW).on_snapshot("s0"),
            ReasonCode::DifferentSnapshot,
        ),
        // a live-data run says nothing about a pinned snapshot
        (
            OverlapRun::passed(rule(), NOW),
            ReasonCode::DifferentSnapshot,
        ),
        (
            OverlapRun::passed(rule(), Timestamp(NOW.0 + 1)).on_snapshot("s1"),
            ReasonCode::FromFuture,
        ),
        (
            OverlapRun::passed(
                PeriodOverlap::new("proj.ds.other", ["product_id"], "valid_from", "valid_to"),
                NOW,
            )
            .on_snapshot("s1"),
            ReasonCode::OtherRule,
        ),
        (
            OverlapRun::passed(
                PeriodOverlap::new(TABLE, ["product_id"], "valid_from", "expires"),
                NOW,
            )
            .on_snapshot("s1"),
            ReasonCode::OtherRule,
        ),
        // the check compared periods per (product_id, region); the join only equates product_id
        (
            OverlapRun::passed(
                PeriodOverlap::new(TABLE, ["product_id", "region"], "valid_from", "valid_to"),
                NOW,
            )
            .on_snapshot("s1"),
            ReasonCode::OtherRule,
        ),
        (
            OverlapRun::failed(rule(), NOW).on_snapshot("s1"),
            ReasonCode::Failed,
        ),
    ];
    for (run, code) in cases {
        let d = diagnose(&join(), std::slice::from_ref(&run), &ctx).unwrap();
        assert_eq!(d.matches, MatchBound::Unknown, "{run:?}");
        assert!(codes(&d).contains(&code), "{run:?}: {:?}", d.reasons);
        assert!(d.admitted_run.is_none());
    }
}

#[test]
fn stale_live_run_withholds() {
    let ctx = live().max_age_seconds(3600);
    let old = OverlapRun::passed(rule(), Timestamp(NOW.0 - 3601));
    let d = diagnose(&join(), &[old], &ctx).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
    assert!(codes(&d).contains(&ReasonCode::Stale));
    let edge = OverlapRun::passed(rule(), Timestamp(NOW.0 - 3600));
    assert_eq!(
        diagnose(&join(), &[edge], &ctx).unwrap().matches,
        MatchBound::AtMostOne
    );
    // a snapshot run cannot speak for live data, however fresh
    let snap = OverlapRun::passed(rule(), NOW).on_snapshot("s1");
    let d = diagnose(&join(), &[snap], &ctx).unwrap();
    assert_eq!(codes(&d)[0], ReasonCode::DifferentSnapshot);
}

#[test]
fn failure_blocks_even_beside_a_pass() {
    let pass = OverlapRun::passed(rule(), NOW);
    let fail = OverlapRun::failed(rule(), Timestamp(NOW.0 - 10));
    let d = diagnose(&join(), &[pass.clone(), fail], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
    assert!(codes(&d).contains(&ReasonCode::Failed));

    // a stale live failure still blocks: nothing shows the data changed since
    let old_fail = OverlapRun::failed(rule(), Timestamp(0));
    let d = diagnose(&join(), &[pass, old_fail], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);

    // only a failure known to be on another snapshot is set aside for a pinned join
    let ctx = AsOfContext::on_snapshot("s1", NOW);
    let pass = OverlapRun::passed(rule(), NOW).on_snapshot("s1");
    let other = OverlapRun::failed(rule(), NOW).on_snapshot("s0");
    let d = diagnose(&join(), &[pass.clone(), other], &ctx).unwrap();
    assert_eq!(d.matches, MatchBound::AtMostOne);
    let unknown = OverlapRun::failed(rule(), NOW);
    let d = diagnose(&join(), &[pass, unknown], &ctx).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
}

#[test]
fn failure_of_another_rule_does_not_block() {
    let pass = OverlapRun::passed(rule(), NOW);
    let other = OverlapRun::failed(
        PeriodOverlap::new(TABLE, ["region"], "valid_from", "valid_to"),
        NOW,
    );
    let d = diagnose(&join(), &[other, pass], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::AtMostOne);
    assert_eq!(d.admitted_run, Some(1));
    assert_eq!(codes(&d), [ReasonCode::OtherRule]);
}

#[test]
fn newest_pass_is_admitted() {
    let a = OverlapRun::passed(rule(), Timestamp(NOW.0 - 100));
    let b = OverlapRun::passed(rule(), Timestamp(NOW.0 - 5));
    let d = diagnose(&join(), &[a, b], &live()).unwrap();
    assert_eq!(d.admitted_run, Some(1));
}

#[test]
fn closed_interval_withholds_even_with_a_pass() {
    let run = OverlapRun::passed(rule(), NOW);
    let closed = join().edges(Edge::Inclusive, Edge::Inclusive);
    let d = diagnose(&closed, std::slice::from_ref(&run), &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
    assert_eq!(codes(&d), [ReasonCode::ClosedInterval]);
    for (lower, upper) in [
        (Edge::Exclusive, Edge::Inclusive),
        (Edge::Exclusive, Edge::Exclusive),
    ] {
        let d = diagnose(
            &join().edges(lower, upper),
            std::slice::from_ref(&run),
            &live(),
        )
        .unwrap();
        assert_eq!(d.matches, MatchBound::AtMostOne, "{lower:?} {upper:?}");
    }
}

#[test]
fn composite_entity_must_be_equated_exactly() {
    let rule = PeriodOverlap::new(TABLE, ["product_id", "region"], "valid_from", "valid_to");
    let run = OverlapRun::passed(rule, NOW);
    let both = AsOfJoin::half_open(
        TABLE,
        [("r", "region"), ("pid", "product_id")], // any order
        "valid_from",
        "valid_to",
        "t",
    );
    assert_eq!(
        diagnose(&both, std::slice::from_ref(&run), &live())
            .unwrap()
            .matches,
        MatchBound::AtMostOne
    );
    let partial = join();
    assert_eq!(
        diagnose(&partial, std::slice::from_ref(&run), &live())
            .unwrap()
            .matches,
        MatchBound::Unknown
    );
    let repeated = AsOfJoin::half_open(
        TABLE,
        [
            ("pid", "product_id"),
            ("pid2", "product_id"),
            ("r", "region"),
        ],
        "valid_from",
        "valid_to",
        "t",
    );
    let d = diagnose(&repeated, &[run], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
    assert!(codes(&d).contains(&ReasonCode::RepeatedEntity));
}

#[test]
fn null_conventions_of_the_run_do_not_matter() {
    for null_start in [NullBound::Invalid, NullBound::Unbounded] {
        for null_end in [NullBound::Invalid, NullBound::Unbounded] {
            let run = OverlapRun::passed(rule().null_start(null_start).null_end(null_end), NOW);
            for reading in [JoinNullBound::NoMatch, JoinNullBound::Unbounded] {
                let d = diagnose(
                    &join().null_bounds(reading),
                    std::slice::from_ref(&run),
                    &live(),
                )
                .unwrap();
                assert_eq!(d.matches, MatchBound::AtMostOne);
            }
        }
    }
}

#[test]
fn structural_errors_are_redacted() {
    let mut bad = join();
    bad.keys.clear();
    assert_eq!(
        diagnose(&bad, &[], &live()),
        Err(TypedCheckError::InvalidInput {
            field: "keys",
            reason: "at least one key pair is required"
        })
    );
    let mut bad = join();
    bad.end = "valid_from".into();
    assert!(diagnose(&bad, &[], &live()).is_err());
    let mut bad = join();
    bad.keys[0].entity = "valid_to".into();
    assert!(diagnose(&bad, &[], &live()).is_err());
    let mut bad = join();
    bad.probe_time = "sec\nret".into();
    let err = diagnose(&bad, &[], &live()).unwrap_err().to_string();
    assert!(!err.contains("sec"), "{err}");
    assert!(diagnose(&join(), &[], &live().max_age_seconds(-1)).is_err());
}

#[test]
fn messages_never_name_tables_or_columns() {
    let runs = [
        OverlapRun::passed(PeriodOverlap::new("secret.ds.t", ["c"], "s", "e"), NOW),
        OverlapRun::failed(rule(), NOW),
        OverlapRun::passed(rule(), NOW).on_snapshot("snap-secret"),
    ];
    let d = diagnose(
        &join().edges(Edge::Inclusive, Edge::Inclusive),
        &runs,
        &live(),
    )
    .unwrap();
    let text = serde_json::to_string(&d.reasons).unwrap();
    for needle in ["secret", "proj", "product_id", "valid_"] {
        assert!(!text.contains(needle), "{needle} in {text}");
    }
}

#[test]
fn strict_json_round_trip() {
    let j = serde_json::to_value(join()).unwrap();
    assert_eq!(
        j,
        serde_json::json!({
            "table": TABLE,
            "keys": [{"probe": "pid", "entity": "product_id"}],
            "start": "valid_from",
            "end": "valid_to",
            "probe_time": "t",
            "lower": "inclusive",
            "upper": "exclusive",
            "null_bounds": "unbounded"
        })
    );
    let mut extra = j.clone();
    extra["coverage"] = serde_json::json!("full");
    assert!(serde_json::from_value::<AsOfJoin>(extra).is_err());
    let mut missing = j;
    missing.as_object_mut().unwrap().remove("null_bounds");
    assert!(serde_json::from_value::<AsOfJoin>(missing).is_err());

    let run = serde_json::json!({
        "check": serde_json::to_value(rule()).unwrap(),
        "result": "passed",
        "snapshot": "s1",
        "observed_at": 5
    });
    let run: OverlapRun = serde_json::from_value(run).unwrap();
    assert_eq!(run.snapshot, Some(SnapshotId::new("s1")));
    let d = diagnose(&join(), &[run], &AsOfContext::on_snapshot("s1", NOW)).unwrap();
    let out = serde_json::to_value(&d).unwrap();
    assert_eq!(out["matches"], "at_most_one");
    assert_eq!(out["coverage"], "not_established");
}

// ---------------------------------------------------------------------------------------------
// The conclusion on data: every small bag the generated check passes
// ---------------------------------------------------------------------------------------------

/// One period row: entity, start, end (`None` is `NULL`).
type Row = (Option<i64>, Option<i64>, Option<i64>);

fn int(v: Option<i64>) -> Sv {
    v.map_or(Sv::Null, Sv::Int)
}

fn database(rows: &[Row]) -> Database {
    let mut db = Database::new();
    db.insert(
        TABLE,
        Table {
            columns: COLUMNS.iter().map(|c| (*c).to_owned()).collect(),
            rows: rows
                .iter()
                .map(|&(e, s, t)| vec![int(e), int(s), int(t)])
                .collect(),
        },
    );
    // every probe key (including NULL) against every probe time (including NULL)
    let mut probes = Vec::new();
    for (i, (k, t)) in [None, Some(1), Some(2)]
        .into_iter()
        .flat_map(|k| [None, Some(0), Some(1), Some(2), Some(3), Some(4)].map(move |t| (k, t)))
        .enumerate()
    {
        probes.push(vec![Sv::Int(i as i64), int(k), int(t)]);
    }
    db.insert(
        "proj.ds.probes",
        Table {
            columns: vec!["id".into(), "pid".into(), "t".into()],
            rows: probes,
        },
    );
    db
}

fn passes(check_sql: &str, db: &Database) -> bool {
    evaluate_sql(check_sql, db)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}"))
        .rows
        .is_empty()
}

/// The as-of join written out by hand, per probe row: (matches, LEFT JOIN rows).
fn join_counts(j: &AsOfJoin, db: &Database) -> Vec<(i64, i64)> {
    let open = j.null_bounds == JoinNullBound::Unbounded;
    let cmp = |e: Edge| if e == Edge::Inclusive { "<=" } else { "<" };
    let lower = format!("d.valid_from {} p.t", cmp(j.lower));
    let upper = format!("p.t {} d.valid_to", cmp(j.upper));
    let (lower, upper) = if open {
        (
            format!("(d.valid_from IS NULL OR {lower})"),
            format!("(d.valid_to IS NULL OR {upper})"),
        )
    } else {
        (lower, upper)
    };
    let sql = format!(
        "SELECT p.id, COUNT(d.product_id) AS matches, COUNT(*) AS left_rows \
         FROM `proj.ds.probes` AS p LEFT JOIN `{TABLE}` AS d \
         ON p.pid = d.product_id AND {lower} AND {upper} \
         GROUP BY p.id"
    );
    let mut rows: Vec<(i64, i64, i64)> = evaluate_sql(&sql, db)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{sql}"))
        .rows
        .into_iter()
        .map(|r| match (&r[0], &r[1], &r[2]) {
            (Sv::Int(id), Sv::Int(m), Sv::Int(l)) => (*id, *m, *l),
            other => panic!("{other:?}"),
        })
        .collect();
    rows.sort_unstable();
    rows.into_iter().map(|(_, m, l)| (m, l)).collect()
}

fn bags(values: &[Row], max: usize) -> Vec<Vec<Row>> {
    let mut out = vec![vec![]];
    let mut frontier: Vec<(usize, Vec<Row>)> = vec![(0, vec![])];
    for _ in 0..max {
        let mut next = Vec::new();
        for (from, bag) in &frontier {
            for (i, v) in values.iter().enumerate().skip(*from) {
                let mut b = bag.clone();
                b.push(*v);
                out.push(b.clone());
                next.push((i, b));
            }
        }
        frontier = next;
    }
    out
}

#[test]
fn admitted_conclusion_holds_on_every_small_passing_bag() {
    let bounds = [None, Some(1), Some(2), Some(3)];
    let mut values = Vec::new();
    for e in [Some(1), Some(2)] {
        for s in bounds {
            for t in bounds {
                values.push((e, s, t));
            }
        }
    }
    let all = bags(&values, 3);
    let shapes: Vec<AsOfJoin> = [Edge::Inclusive, Edge::Exclusive]
        .into_iter()
        .flat_map(|l| [Edge::Inclusive, Edge::Exclusive].map(move |u| (l, u)))
        .flat_map(|(l, u)| {
            [JoinNullBound::NoMatch, JoinNullBound::Unbounded]
                .map(move |n| join().edges(l, u).null_bounds(n))
        })
        .collect();

    let (mut passing, mut admitted, mut unmatched, mut closed_double) = (0, 0, 0, 0);
    for null_start in [NullBound::Invalid, NullBound::Unbounded] {
        for null_end in [NullBound::Invalid, NullBound::Unbounded] {
            let check = rule().null_start(null_start).null_end(null_end);
            let sql = check.violation_sql().unwrap().sql;
            let run = OverlapRun::passed(check, NOW);
            for bag in &all {
                let db = database(bag);
                if !passes(&sql, &db) {
                    continue;
                }
                passing += 1;
                for shape in &shapes {
                    let d = diagnose(shape, std::slice::from_ref(&run), &live()).unwrap();
                    let counts = join_counts(shape, &db);
                    assert_eq!(counts.len(), 18);
                    let max = counts.iter().map(|c| c.0).max().unwrap();
                    if d.matches == MatchBound::AtMostOne {
                        admitted += 1;
                        assert!(max <= 1, "{shape:?} on {bag:?}: {counts:?}");
                        // LEFT JOIN: exactly one row per probe row
                        assert!(counts.iter().all(|c| c.1 == 1), "{shape:?} on {bag:?}");
                        // a probe of an entity that has periods, at a non-NULL time, unmatched
                        let gap = counts.iter().enumerate().any(|(i, c)| {
                            let key = [None, Some(1), Some(2)][i / 6];
                            c.0 == 0
                                && i % 6 != 0
                                && key.is_some()
                                && bag.iter().any(|r| r.0 == key)
                        });
                        unmatched += usize::from(gap);
                    } else {
                        assert_eq!(
                            (shape.lower, shape.upper),
                            (Edge::Inclusive, Edge::Inclusive)
                        );
                        closed_double += usize::from(max > 1);
                    }
                }
            }
        }
    }
    assert!(passing > 700, "{passing}");
    // six of the eight shapes are admitted on every pass
    assert_eq!(admitted, 6 * passing);
    // non-overlap is not coverage: most admitted cases leave a probe of a present entity at a
    // non-NULL time unmatched (only an all-time row read as open covers every time)
    assert!(unmatched * 2 > admitted, "{unmatched} of {admitted}");
    // withholding closed intervals is necessary: passes exist where they double-match
    assert!(closed_double > 50, "{closed_double}");
}

#[test]
fn gaps_boundaries_and_open_ends_on_data() {
    // [1, 2) and [3, NULL) for product 1: a gap at 2, a boundary at 1 and 3, an open end.
    let bag = [(Some(1), Some(1), Some(2)), (Some(1), Some(3), None)];
    let db = database(&bag);
    let check = rule().violation_sql().unwrap();
    assert!(passes(&check.sql, &db));
    let d = diagnose(&join(), &[OverlapRun::passed(rule(), NOW)], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::AtMostOne);

    let counts = join_counts(&join(), &db);
    // probe ids 6..12 are key 1 at times NULL, 0, 1, 2, 3, 4
    let key1: Vec<i64> = counts[6..12].iter().map(|c| c.0).collect();
    assert_eq!(key1, [0, 0, 1, 0, 1, 1]);
    // the same join reading NULL bounds plainly loses the open-ended current row
    let plain = join_counts(&join().null_bounds(JoinNullBound::NoMatch), &db);
    let key1: Vec<i64> = plain[6..12].iter().map(|c| c.0).collect();
    assert_eq!(key1, [0, 0, 1, 0, 0, 0]);
    // key 2 and NULL keys never match
    assert!(counts[..6].iter().chain(&counts[12..]).all(|c| c.0 == 0));
}

#[test]
fn closed_boundary_double_match_on_a_passing_bag() {
    let bag = [(Some(1), Some(1), Some(2)), (Some(1), Some(2), Some(3))];
    let db = database(&bag);
    assert!(passes(&rule().violation_sql().unwrap().sql, &db));
    let closed = join().edges(Edge::Inclusive, Edge::Inclusive);
    let counts = join_counts(&closed, &db);
    assert_eq!(counts[6 + 3].0, 2, "time 2 is in both closed periods");
    let d = diagnose(&closed, &[OverlapRun::passed(rule(), NOW)], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
}

#[test]
fn failing_bag_is_never_admitted_from_its_own_run() {
    // overlapping periods: the run fails, so no conclusion; the join really fans out
    let bag = [(Some(1), Some(1), Some(3)), (Some(1), Some(2), None)];
    let db = database(&bag);
    assert!(!passes(&rule().violation_sql().unwrap().sql, &db));
    let d = diagnose(&join(), &[OverlapRun::failed(rule(), NOW)], &live()).unwrap();
    assert_eq!(d.matches, MatchBound::Unknown);
    assert_eq!(join_counts(&join(), &db)[6 + 3].0, 2);
}

#[test]
fn snapshot_context_round_trip() {
    let ctx = AsOfContext::on_snapshot(SnapshotId::new("s"), NOW).max_age_seconds(5);
    let back: AsOfContext = serde_json::from_value(serde_json::to_value(&ctx).unwrap()).unwrap();
    assert_eq!(back, ctx);
}
