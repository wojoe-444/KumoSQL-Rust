//! Filters on grouping keys above an aggregate, and grouping keys fixed by an equality.
//!
//! Each positive pair proves in both directions; every side condition has a near miss that must
//! never be proven (a refutation with a checked counterexample where the pair differs).

use kumosql_prover::search::{find_counterexample, Comparison, SearchConfig};
use kumosql_prover::*;

fn schema() -> ProverSchema {
    let mut s = ProverSchema::new();
    s.add_table(
        "t",
        TableSchema::new(["k1", "k2", "v", "p", "f", "n"]).with_types([
            ("k1", "INT64"),
            ("k2", "STRING"),
            ("v", "INT64"),
            ("p", "BOOL"),
            ("f", "FLOAT64"),
            ("n", "INT64"),
        ]),
    );
    s.add_table(
        "ci",
        TableSchema::new(["k1", "k2", "v"]).with_types([
            ("k1", "INT64"),
            ("k2", "STRING COLLATE 'und:ci'"),
            ("v", "INT64"),
        ]),
    );
    s
}

fn options() -> ProveOptions {
    ProveOptions::default().with_schema(schema())
}

fn status(a: &str, b: &str) -> EquivalenceStatus {
    prove_equivalent(a, b, &options()).status
}

/// Proven in both directions.
fn proves(a: &str, b: &str) {
    for (x, y) in [(a, b), (b, a)] {
        let r = prove_equivalent(x, y, &options());
        assert!(
            r.proven(),
            "not proven: {x}\n        vs {y}\n  {}\n  left:  {}\n  right: {}",
            r.reason,
            r.normalized_left.clone().unwrap_or_default(),
            r.normalized_right.clone().unwrap_or_default()
        );
        // and the bounded evaluator finds nothing that separates them
        let (qx, qy) = (
            kumosql_sql::parse_query(x).unwrap(),
            kumosql_sql::parse_query(y).unwrap(),
        );
        let cfg = SearchConfig {
            trials: 400,
            seed: 563,
            ..SearchConfig::default()
        };
        let found = find_counterexample(&qx, &qy, Some(&schema()), &cfg, Comparison::Equal);
        assert!(
            found.is_none(),
            "proven but separated: {x}\n {y}\n{found:#?}"
        );
    }
}

/// Never proven in either direction.
fn never_proves(a: &str, b: &str) {
    for (x, y) in [(a, b), (b, a)] {
        assert_ne!(
            status(x, y),
            EquivalenceStatus::Proven,
            "proven: {x}\n vs {y}"
        );
    }
}

/// Refuted in both directions, with a database that really separates the pair.
fn refutes(a: &str, b: &str) {
    for (x, y) in [(a, b), (b, a)] {
        let r = prove_equivalent(x, y, &options());
        assert_eq!(
            r.status,
            EquivalenceStatus::NotEquivalent,
            "{x}\n vs {y}\n{r:#?}"
        );
        assert!(
            r.counterexample.is_some(),
            "no counterexample: {x}\n vs {y}"
        );
    }
}

const FILTERED: &str = "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE k2 = 'X' GROUP BY k1";
const CUBE: &str = "SELECT k1, s, c FROM (SELECT k1, k2, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1, k2) WHERE k2 = 'X'";

// ----------------------------------------------------------------------------- positives

#[test]
fn a_filter_on_one_key_of_a_cube_equals_grouping_the_filtered_input() {
    proves(FILTERED, CUBE);
}

#[test]
fn a_filter_on_a_grouping_key_moves_below_the_grouping() {
    proves(
        "SELECT k1, k2, SUM(v) AS s FROM t WHERE k1 > 3 GROUP BY k1, k2",
        "SELECT k1, k2, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) WHERE k1 > 3",
    );
    // a key filter keeps the other conjuncts above the grouping
    proves(
        "SELECT k1, s FROM (SELECT k1, SUM(v) AS s FROM t WHERE k1 > 3 GROUP BY k1) WHERE s > 10",
        "SELECT k1, s FROM (SELECT k1, SUM(v) AS s FROM t GROUP BY k1) WHERE s > 10 AND k1 > 3",
    );
    // the NULL group is filtered as the rows are
    proves(
        "SELECT k1, COUNT(*) AS c FROM t WHERE k1 IS NOT NULL GROUP BY k1",
        "SELECT k1, c FROM (SELECT k1, COUNT(*) AS c FROM t GROUP BY k1) WHERE k1 IS NOT NULL",
    );
}

#[test]
fn a_filter_on_a_key_expression_reads_the_same_expression() {
    proves(
        "SELECT UPPER(k2) AS u, COUNT(*) AS c FROM t WHERE UPPER(k2) = 'X' GROUP BY UPPER(k2)",
        "SELECT u, c FROM (SELECT UPPER(k2) AS u, COUNT(*) AS c FROM t GROUP BY UPPER(k2)) WHERE u = 'X'",
    );
}

#[test]
fn a_pinned_key_is_dropped_from_the_grouping() {
    proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1",
    );
    proves(
        "SELECT k2, SUM(v) AS s FROM t WHERE k1 = 7 GROUP BY k1, k2",
        "SELECT k2, SUM(v) AS s FROM t WHERE k1 = 7 GROUP BY k2",
    );
}

#[test]
fn the_cube_filter_proves_without_declared_types_under_a_disclosed_premise() {
    let r = prove_equivalent(FILTERED, CUBE, &ProveOptions::default());
    assert!(r.proven(), "{r:#?}");
    assert!(
        r.assumptions
            .iter()
            .any(|a| a.contains("compares by exact value")),
        "{:?}",
        r.assumptions
    );
}

// ------------------------------------------------------------------------------ negatives

#[test]
fn a_dropped_key_with_several_values_is_refuted() {
    // k2 is projected away but the filter keeps two values: two groups per k1 become one
    refutes(
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 IN ('X', 'Y') GROUP BY k1",
        "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) WHERE k2 IN ('X', 'Y')",
    );
}

#[test]
fn a_null_test_on_a_key_pins_nothing() {
    // the pair is equivalent, but the NULL group is not a pinned constant: the rule keeps the key
    let flat = "SELECT k1, SUM(v) AS s FROM t WHERE k2 IS NULL GROUP BY k1";
    let cube =
        "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) WHERE k2 IS NULL";
    never_proves(flat, cube);
    let r = prove_equivalent(cube, flat, &options());
    let kept = r.normalized_left.unwrap_or_default();
    assert!(kept.contains("GROUP BY __t1.k1, __t1.k2"), "{kept}");
    // and an IS NULL filter on a different value still differs from the unfiltered cube
    refutes(
        "SELECT k1, SUM(v) AS s FROM t GROUP BY k1",
        "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) WHERE k2 IS NULL",
    );
}

#[test]
fn a_filter_on_an_aggregate_or_a_non_key_stays_above_the_grouping() {
    refutes(
        "SELECT k1, SUM(v) AS s FROM t WHERE v > 3 GROUP BY k1",
        "SELECT k1, s FROM (SELECT k1, SUM(v) AS s FROM t GROUP BY k1) WHERE s > 3",
    );
    refutes(
        "SELECT k1, MAX(n) AS m FROM t WHERE n > 3 GROUP BY k1",
        "SELECT k1, m FROM (SELECT k1, MAX(n) AS m FROM t GROUP BY k1) WHERE m > 3 AND k1 > 0 OR m < 0",
    );
}

#[test]
fn a_volatile_predicate_is_never_moved() {
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE RAND() < 0.5 AND k1 > 0 GROUP BY k1",
        "SELECT k1, s FROM (SELECT k1, SUM(v) AS s FROM t GROUP BY k1) WHERE RAND() < 0.5 AND k1 > 0",
    );
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k1 + CAST(RAND() * 2 AS INT64) > 0 GROUP BY k1",
        "SELECT k1, s FROM (SELECT k1, SUM(v) AS s FROM t GROUP BY k1) WHERE k1 + CAST(RAND() * 2 AS INT64) > 0",
    );
}

#[test]
fn a_correlated_predicate_is_never_moved() {
    // the outer filter reads a column of an enclosing query
    never_proves(
        "SELECT o.k1 FROM t AS o WHERE EXISTS (SELECT 1 FROM (SELECT k1, SUM(v) AS s FROM t GROUP BY k1) AS d WHERE d.k1 = o.n)",
        "SELECT o.k1 FROM t AS o WHERE EXISTS (SELECT 1 FROM t AS i WHERE i.k1 = o.n)",
    );
    // a subquery in the predicate is not moved either
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k1 IN (SELECT n FROM t) GROUP BY k1",
        "SELECT k1, s FROM (SELECT k1, SUM(v) AS s FROM t GROUP BY k1) WHERE k1 IN (SELECT n FROM t WHERE n > 0)",
    );
}

#[test]
fn rollup_cube_and_grouping_sets_keep_their_filters_above() {
    for grouping in [
        "ROLLUP (k1, k2)",
        "CUBE (k1, k2)",
        "GROUPING SETS ((k1, k2), (k1))",
    ] {
        let cube = format!(
            "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY {grouping}) WHERE k2 = 'X'"
        );
        let flat = "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1";
        never_proves(flat, &cube);
        // grouping sets that omit the key give NULL-key rows the filter would drop
        let above = format!(
            "SELECT k1, k2, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY {grouping}) WHERE k1 = 1"
        );
        let below = format!("SELECT k1, k2, SUM(v) AS s FROM t WHERE k1 = 1 GROUP BY {grouping}");
        never_proves(&above, &below);
    }
    // a pinned key is not dropped from ROLLUP
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY ROLLUP (k1, k2)",
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1",
    );
}

#[test]
fn a_constant_that_is_not_a_literal_does_not_pin_a_key() {
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = CAST(RAND() AS STRING) GROUP BY k1, k2",
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = CAST(RAND() AS STRING) GROUP BY k1",
    );
    // a stable-per-query call is not a literal either: the rule keeps the key
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = FORMAT_DATE('%F', CURRENT_DATE()) GROUP BY k1, k2",
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = FORMAT_DATE('%F', CURRENT_DATE()) GROUP BY k1",
    );
    // a NULL constant matches nothing
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = NULL GROUP BY k1, k2",
        "SELECT k1, SUM(v) AS s FROM t WHERE k2 = NULL GROUP BY k1",
    );
}

#[test]
fn dropping_the_only_grouping_key_changes_the_empty_input() {
    // grouping by one pinned key returns no row over no input; grouping by nothing returns one
    refutes(
        "SELECT SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k2",
        "SELECT SUM(v) AS s FROM t WHERE k2 = 'X'",
    );
    refutes(
        "SELECT COUNT(*) AS c FROM t WHERE k1 = 1 GROUP BY k1",
        "SELECT COUNT(*) AS c FROM t WHERE k1 = 1",
    );
    // nor through a cube read
    refutes(
        "SELECT s FROM (SELECT k2, SUM(v) AS s FROM t GROUP BY k2) WHERE k2 = 'X'",
        "SELECT SUM(v) AS s FROM t WHERE k2 = 'X'",
    );
}

#[test]
fn a_pinned_key_that_is_read_outside_an_aggregate_stays() {
    never_proves(
        "SELECT k1, k2, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
        "SELECT k1, 'X' AS k2, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1",
    );
    // the cube read that names the key keeps both keys
    proves(
        "SELECT k1, k2, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
        "SELECT k1, k2, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) WHERE k2 = 'X'",
    );
}

#[test]
fn keys_that_group_distinct_values_together_are_refused() {
    // FLOAT64: 0.0 and -0.0 are one group, two observable values
    never_proves(
        "SELECT SIGN(1 / f) AS sgn, SUM(v) AS s FROM t WHERE f = 0 GROUP BY f, SIGN(1 / f)",
        "SELECT SIGN(1 / f) AS sgn, SUM(v) AS s FROM t WHERE f = 0 GROUP BY SIGN(1 / f)",
    );
    never_proves(
        "SELECT k1, SUM(v) AS s FROM t WHERE f = 1 GROUP BY k1, f",
        "SELECT k1, SUM(v) AS s FROM t WHERE f = 1 GROUP BY k1",
    );
    never_proves(
        "SELECT k1, s FROM (SELECT k1, f, SUM(v) AS s FROM t GROUP BY k1, f) WHERE f = 1",
        "SELECT k1, SUM(v) AS s FROM t WHERE f = 1 GROUP BY k1",
    );
    // a non-binary collation: 'x' and 'X' are one group under und:ci
    never_proves(
        "SELECT k1, SUM(v) AS s FROM ci WHERE k2 = 'x' GROUP BY k1, k2",
        "SELECT k1, SUM(v) AS s FROM ci WHERE k2 = 'x' GROUP BY k1",
    );
    never_proves(
        "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM ci GROUP BY k1, k2) WHERE k2 = 'x'",
        "SELECT k1, SUM(v) AS s FROM ci WHERE k2 = 'x' GROUP BY k1",
    );
}

#[test]
fn a_literal_of_another_kind_than_the_key_does_not_pin_it() {
    // INT64 compared with a FLOAT64 literal compares as FLOAT64: 2^53 and 2^53 + 1 both match
    never_proves(
        "SELECT SUM(v) AS s, k2 FROM t WHERE k1 = 9007199254740992.0 GROUP BY k1, k2",
        "SELECT SUM(v) AS s, k2 FROM t WHERE k1 = 9007199254740992.0 GROUP BY k2",
    );
}

#[test]
fn a_distinct_or_window_select_keeps_its_keys() {
    never_proves(
        "SELECT DISTINCT SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
        "SELECT DISTINCT SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1",
    );
}

/// Every pair of a family of grouped queries: a proof is never separated by the evaluator.
#[test]
fn proofs_among_grouped_variants_are_never_separated() {
    let variants = [
        FILTERED,
        CUBE,
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1",
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE k2 IN ('X', 'Y') GROUP BY k1",
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE k2 IS NULL GROUP BY k1",
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE k2 = 'X' GROUP BY k1, k2",
        "SELECT k1, s, c FROM (SELECT k1, k2, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1, k2) WHERE k2 IN ('X', 'Y')",
        "SELECT k1, s, c FROM (SELECT k1, k2, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1, k2) WHERE k2 IS NULL",
        "SELECT k1, s, c FROM (SELECT k1, k2, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1, k2) WHERE k2 = 'X' AND k1 > 1",
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE k2 = 'X' AND k1 > 1 GROUP BY k1",
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE k1 > 1 GROUP BY k1",
        "SELECT k1, s, c FROM (SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1) WHERE k1 > 1",
        "SELECT k1, s, c FROM (SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t GROUP BY k1) WHERE s > 1",
        "SELECT k1, SUM(v) AS s, COUNTIF(p) AS c FROM t WHERE v > 1 GROUP BY k1",
    ];
    let cfg = SearchConfig {
        trials: 600,
        seed: 5630,
        ..SearchConfig::default()
    };
    let mut proven = 0;
    for (i, a) in variants.iter().enumerate() {
        for b in &variants[i + 1..] {
            if status(a, b) == EquivalenceStatus::Proven {
                proven += 1;
                let qa = kumosql_sql::parse_query(a).unwrap();
                let qb = kumosql_sql::parse_query(b).unwrap();
                let found = find_counterexample(&qa, &qb, Some(&schema()), &cfg, Comparison::Equal);
                assert!(
                    found.is_none(),
                    "PROVEN BUT SEPARATED:\n {a}\n {b}\n{found:#?}"
                );
            }
        }
    }
    assert!(proven >= 5, "only {proven} pairs proven");
}
