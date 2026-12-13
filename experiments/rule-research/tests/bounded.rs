//! Runs every pair in its bound and checks exactly what the model observed: the tallies and
//! the smallest witness of each kind. These numbers are bounded evidence. Agreement within a
//! bound is not a proof, and a witness shows only that a premise matters for this model.

use rule_research::model::databases;
use rule_research::rules::{pairs, Pair, Role};
use rule_research::{check, Report, Witness};

/// `(id, databases, outside premise, unmodelled, equal, both error, rows differ,
/// original-only error, rewrite-only error)`.
const TALLIES: &[(&str, [usize; 8])] = &[
    ("FA-1", [220, 0, 0, 163, 19, 0, 38, 0]),
    ("FA-2", [220, 0, 0, 163, 19, 0, 38, 0]),
    ("FA-3", [220, 0, 0, 0, 0, 220, 0, 0]),
    ("FA-4", [220, 0, 0, 163, 0, 57, 0, 0]),
    ("FA-5", [220, 0, 84, 0, 0, 136, 0, 0]),
    ("FA-6", [20, 0, 0, 16, 0, 4, 0, 0]),
    ("AJR-1", [1540, 0, 0, 1540, 0, 0, 0, 0]),
    ("AJR-2", [1540, 0, 0, 1540, 0, 0, 0, 0]),
    ("AJR-3", [1540, 0, 0, 1540, 0, 0, 0, 0]),
    ("AJR-4", [1540, 0, 0, 1378, 0, 162, 0, 0]),
    ("AJR-5", [1540, 0, 0, 298, 0, 1242, 0, 0]),
    ("AJR-6", [1540, 0, 0, 568, 0, 0, 972, 0]),
    ("FJ-1", [3025, 0, 0, 3025, 0, 0, 0, 0]),
    ("FJ-2", [3025, 0, 0, 3025, 0, 0, 0, 0]),
    ("FJ-3", [3025, 0, 0, 244, 0, 2781, 0, 0]),
    ("FJ-4", [3025, 0, 0, 550, 0, 2475, 0, 0]),
    ("FJ-5", [3025, 0, 0, 1540, 1458, 0, 0, 27]),
    ("TP-1", [455, 0, 0, 455, 0, 0, 0, 0]),
    ("TP-2", [455, 0, 0, 307, 0, 148, 0, 0]),
    ("TP-3", [455, 280, 0, 175, 0, 0, 0, 0]),
    ("TP-4", [84, 0, 0, 53, 29, 0, 0, 2]),
    ("CA-1", [220, 0, 0, 104, 0, 116, 0, 0]),
    ("CA-2", [220, 120, 0, 100, 0, 0, 0, 0]),
    ("CA-3", [220, 0, 0, 219, 0, 1, 0, 0]),
    ("CA-4", [220, 0, 0, 220, 0, 0, 0, 0]),
    ("LO-1", [150, 0, 0, 51, 0, 99, 0, 0]),
    ("LO-2", [150, 0, 0, 150, 0, 0, 0, 0]),
];

/// The smallest witness of each kind: `(id, kind, witness)`. Kinds: `rows` (both sides
/// return rows that differ), `original-error`, `rewrite-error`.
const WITNESSES: &[(&str, &str, &str)] = &[
    (
        "FA-1",
        "original-error",
        "t[(NULL, 1), (NULL, MAX)] => error (INT64 overflow in SUM) | []",
    ),
    (
        "FA-2",
        "original-error",
        "t[(0, 1), (0, MAX)] => error (INT64 overflow in SUM) | []",
    ),
    ("FA-3", "rows", "t[] => [] | [(0)]"),
    (
        "FA-4",
        "rows",
        "t[(NULL, NULL), (NULL, 1)] => [(NULL, 2)] | [(NULL, 1)]",
    ),
    (
        "FA-5",
        "rows",
        "t[(1, NULL)] => [(1, 1)] | [(NULL, 1), (1, 1)]",
    ),
    ("FA-6", "rows", "f[(-1), (1)] => [] | [(1, 1)]"),
    (
        "AJR-4",
        "rows",
        "t[(0, NULL)] u[(0, 0), (0, 0)] => [(0, 2)] | [(0, 1)]",
    ),
    ("AJR-5", "rows", "t[(NULL, NULL)] u[] => [] | [(NULL, 0)]"),
    (
        "AJR-6",
        "original-error",
        "t[(NULL, NULL)] u[(NULL, 0)] => error (division by zero) | [(NULL, 0)]",
    ),
    (
        "FJ-3",
        "rows",
        "t[(NULL, NULL)] u[] => [] | [(NULL, NULL, NULL)]",
    ),
    (
        "FJ-4",
        "rows",
        "t[(NULL, NULL)] u[] => [(NULL, NULL, NULL)] | []",
    ),
    (
        "FJ-5",
        "rewrite-error",
        "t[] u[(NULL, 0)] => [] | error (division by zero)",
    ),
    (
        "TP-2",
        "rows",
        "r[(0, 0, 1), (0, 0, 1)] => [(0, 2)] | [(0, 1)]",
    ),
    (
        "TP-4",
        "rewrite-error",
        "r[(0, 0, -1), (0, 1, 1), (0, 1, MAX)] => [(0, MAX)] | error (INT64 overflow in SUM)",
    ),
    ("CA-1", "rows", "t[(NULL, NULL)] => [(0)] | [(NULL)]"),
    ("CA-3", "rows", "t[] => [(0)] | [(NULL)]"),
    (
        "LO-1",
        "rows",
        "t[(0, 0), (0, 0)] u[] => one of {[(0, NULL)]} | one of {[]}",
    ),
];

fn tally(r: &Report) -> [usize; 8] {
    [
        r.databases,
        r.outside_premise,
        r.unmodelled,
        r.equal,
        r.both_error,
        r.rows_differ,
        r.left_error_only,
        r.right_error_only,
    ]
}

fn witnesses(r: &Report) -> Vec<(&'static str, &Witness)> {
    [
        ("rows", &r.first_rows_difference),
        ("original-error", &r.first_left_error_only),
        ("rewrite-error", &r.first_right_error_only),
    ]
    .into_iter()
    .filter_map(|(kind, w)| w.as_ref().map(|w| (kind, w)))
    .collect()
}

#[test]
fn every_pair_matches_its_recorded_observations() {
    let mut failures = Vec::new();
    let all = pairs();
    assert_eq!(all.len(), TALLIES.len(), "a pair without recorded tallies");
    for pair in &all {
        let report = check(pair);
        let got = tally(&report);
        println!("{:<6} {:?} {:?}", pair.id, got, pair.role);
        match TALLIES.iter().find(|(id, _)| *id == pair.id) {
            Some((_, want)) if *want == got => {}
            want => failures.push(format!("{}: tallies {got:?}, recorded {want:?}", pair.id)),
        }
        let found = witnesses(&report);
        let recorded: Vec<(&str, &str)> = WITNESSES
            .iter()
            .filter(|(id, ..)| *id == pair.id)
            .map(|(_, kind, w)| (*kind, *w))
            .collect();
        let shown: Vec<(&str, String)> = found.iter().map(|(k, w)| (*k, w.to_string())).collect();
        for (kind, w) in &shown {
            println!("       {kind}: {w}");
        }
        if shown.len() != recorded.len()
            || shown
                .iter()
                .zip(&recorded)
                .any(|((k, w), (rk, rw))| k != rk || w != rw)
        {
            failures.push(format!(
                "{}: witnesses {shown:?}, recorded {recorded:?}",
                pair.id
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The roles state what the tallies must show, so a mislabelled pair fails here.
#[test]
fn roles_match_the_observations() {
    for pair in pairs() {
        let r = check(&pair);
        match pair.role {
            // Guarded pairs may still differ by an error the rewrite removes (FA-1, FA-2),
            // never by rows or by an error the rewrite introduces.
            Role::Guarded | Role::Probe(_) => assert!(
                r.rows_differ == 0 && r.right_error_only == 0,
                "{} should agree",
                pair.id
            ),
            Role::Dropped(_) => assert!(r.rows_differ > 0, "{} should have a witness", pair.id),
            Role::Errors(_) => assert!(
                r.rows_differ == 0 && r.left_error_only + r.right_error_only > 0,
                "{} should differ only by errors",
                pair.id
            ),
        }
    }
}

fn pair(id: &str) -> Pair {
    pairs()
        .into_iter()
        .find(|p| p.id == id)
        .expect("known pair")
}

/// Within the bound, CA-1 differs exactly when some row fails k = 1 (it adds 0 on the left)
/// and no row has k = 1 with a non-NULL v. A row with k = 1 and a NULL v adds NULL to both
/// sides, so the recorded premise is sufficient but not necessary.
#[test]
fn the_conditional_sum_differs_exactly_when_a_zero_meets_no_contribution() {
    let p = pair("CA-1");
    for db in databases(&(p.tables)()) {
        let t = &db[0];
        let contributes = t.iter().any(|r| r[0] == Some(1) && r[1].is_some());
        let zero = t.iter().any(|r| r[0] != Some(1));
        let differs = (p.left)(&db) != (p.right)(&db);
        assert_eq!(differs, zero && !contributes, "{db:?}");
    }
}

/// A unique (k, g) is sufficient for TP-2, not necessary: some inputs with a repeated
/// (k, g) still agree. Necessity for a data-independent premise stays open.
#[test]
fn a_unique_partial_key_is_sufficient_but_not_necessary() {
    let p = pair("TP-2");
    let agreeing_repeats: Vec<_> = databases(&(p.tables)())
        .into_iter()
        .filter(|db| {
            let keys: std::collections::BTreeSet<_> = db[0].iter().map(|r| (r[0], r[1])).collect();
            keys.len() < db[0].len() && (p.left)(db) == (p.right)(db)
        })
        .collect();
    println!(
        "{} agreeing inputs repeat (k, g); first {:?}",
        agreeing_repeats.len(),
        agreeing_repeats.first()
    );
    assert_eq!(agreeing_repeats.len(), 132);
    // An all-NULL partial group: MIN and SUM are both NULL.
    assert_eq!(
        agreeing_repeats.first().map(|db| db[0].clone()),
        Some(vec![
            vec![Some(0), Some(0), None],
            vec![Some(0), Some(0), None]
        ])
    );
}
