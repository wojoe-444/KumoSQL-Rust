//! `exact_arithmetic` and `timeout` of the constraint-based prover: what the options change, what
//! they leave alone, and that neither ever turns a doubtful pair into a proof or a refutation.

use std::time::{Duration, Instant};

use kumosql_prover::*;

fn run(
    a: &str,
    b: &str,
    exact: bool,
    timeout: Option<Duration>,
    schema: Option<&ProverSchema>,
) -> SmtEquivalenceResult {
    let options = SmtOptions {
        schema,
        exact_arithmetic: exact,
        timeout,
        ..SmtOptions::default()
    };
    prove_equivalent_smt(a, b, &options)
}

fn plain(a: &str, b: &str) -> SmtEquivalenceResult {
    run(a, b, false, None, None)
}

fn exact(a: &str, b: &str) -> SmtEquivalenceResult {
    run(a, b, true, None, None)
}

fn typed(types: &[(&str, &str)]) -> ProverSchema {
    ProverSchema::new().with_table(
        "t",
        TableSchema::new(types.iter().map(|(c, _)| *c)).with_types(types.iter().copied()),
    )
}

fn select(expr: &str) -> String {
    format!("SELECT {expr} AS s FROM t")
}

/// Proven by exact arithmetic and by nothing else.
fn needs_exact(a: &str, b: &str) {
    let (a, b) = (select(a), select(b));
    let default = plain(&a, &b);
    assert_ne!(default.status, SmtStatus::Proven, "{a} / {b}: {default:#?}");
    let r = exact(&a, &b);
    assert_eq!(r.status, SmtStatus::Proven, "{a} / {b}: {r:#?}");
    assert!(
        r.assumptions
            .contains(&EXACT_ARITHMETIC_ASSUMPTION.to_string()),
        "{:?}",
        r.assumptions
    );
}

/// Not proven with the option either (and, when `refuted`, refuted by a checked database).
fn stays_unproven(a: &str, b: &str, refuted: bool) {
    let (a, b) = (select(a), select(b));
    let r = exact(&a, &b);
    assert_ne!(r.status, SmtStatus::Proven, "{a} / {b}: {r:#?}");
    assert_ne!(
        r.status,
        SmtStatus::ProvenConditionally,
        "{a} / {b}: {r:#?}"
    );
    if refuted {
        assert_eq!(r.status, SmtStatus::NotEquivalent, "{a} / {b}: {r:#?}");
        assert!(r.counterexample.is_some());
    }
}

// ------------------------------------------------------------- exact arithmetic

#[test]
fn defaults_never_reorder_arithmetic() {
    for (a, b) in [
        ("(a + b) + c", "a + (b + c)"),
        ("a + b", "b + a"),
        ("a * (b + c)", "a * b + a * c"),
        ("a + 5 - 3", "a + 2"),
        ("a * b", "b * a"),
        ("-(a + b)", "-a - b"),
        ("a + a", "a * 2"),
    ] {
        let r = plain(&select(a), &select(b));
        assert_ne!(r.status, SmtStatus::Proven, "{a} / {b}: {r:#?}");
        assert!(r.assumptions.is_empty(), "{r:#?}");
        assert!(!r.timed_out);
    }
}

#[test]
fn exact_arithmetic_proves_reordered_sums_and_products() {
    for (a, b) in [
        ("(a + b) + c", "a + (b + c)"),
        ("a + b", "b + a"),
        ("a * b", "b * a"),
        ("(a * b) * c", "a * (c * b)"),
        ("a * (b + c)", "a * b + a * c"),
        ("(a + b) * (a - b)", "a * a - b * b"),
        ("a + 5 - 3", "a + 2"),
        ("2 * (a + 3)", "a * 2 + 6"),
        ("a + a", "a * 2"),
        ("-(a + b)", "-a - b"),
        ("a - (b - c)", "a - b + c"),
        ("a - b", "-b + a"),
        ("a + 0", "a"),
        ("a * 1", "a"),
        ("1 * a * 1", "a"),
        ("(a + b) - (b + a) + c", "c + a * 0 + b * 0"),
        // a column that cancels itself still decides whether the value is NULL
        ("a * a - a * a + a", "a"),
        ("a - a", "a * 0"),
        ("a * (b - b)", "a * b * 0"),
    ] {
        needs_exact(a, b);
    }
}

#[test]
fn exact_arithmetic_reaches_every_clause() {
    let r = exact(
        "SELECT SUM(a + b) AS s FROM t WHERE c + 1 > a + b GROUP BY a ORDER BY b + a",
        "SELECT SUM(b + a) AS s FROM t WHERE 1 + c > b + a GROUP BY a ORDER BY a + b",
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
    let r = exact(
        "SELECT a FROM t WHERE a + b > c AND a - b < 3",
        "SELECT a FROM t WHERE b + a > c AND -b + a < 3",
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
}

#[test]
fn the_assumptions_name_what_the_proof_rests_on() {
    let r = exact(&select("(a + b) + c"), &select("a + (b + c)"));
    assert_eq!(r.status, SmtStatus::Proven);
    for expected in [
        EXACT_ARITHMETIC_ASSUMPTION,
        OPERAND_ASSUMPTION,
        ORDER_ASSUMPTION,
    ] {
        assert!(
            r.assumptions.iter().any(|a| a == expected),
            "missing {expected:?} in {:?}",
            r.assumptions
        );
    }
    // columns declared INT64 need no operand assumption
    let schema = typed(&[("a", "INT64"), ("b", "INT64"), ("c", "INT64")]);
    let r = run(
        &select("(a + b) + c"),
        &select("a + (b + c)"),
        true,
        None,
        Some(&schema),
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
    assert!(!r.assumptions.iter().any(|a| a == OPERAND_ASSUMPTION));
    assert!(r.assumptions.iter().any(|a| a == ORDER_ASSUMPTION));
    // swapping two operands moves no intermediate result
    let r = exact(&select("a + b"), &select("b + a"));
    assert_eq!(r.status, SmtStatus::Proven);
    assert!(!r.assumptions.iter().any(|a| a == ORDER_ASSUMPTION));
    // a pair that is equal as written rests on none of it
    let r = exact(&select("a"), &select("a"));
    assert_eq!(r.status, SmtStatus::Proven);
    assert!(!r.assumptions.iter().any(|a| a == OPERAND_ASSUMPTION));
}

#[test]
fn exact_arithmetic_keeps_nulls() {
    // `b` cancels, but a NULL `b` still makes the left side NULL
    stays_unproven("a + b - b", "a", true);
    stays_unproven("a - a", "0", true);
    stays_unproven("a * 0", "0", true);
    stays_unproven("a * (b - b)", "a * 0", true);
    stays_unproven("a * b * 0 + c", "c", true);
    stays_unproven("(a + b) - b", "a", true);
}

#[test]
fn exact_arithmetic_never_proves_a_different_value() {
    stays_unproven("a + b", "a - b", true);
    stays_unproven("a * 2", "a + 2", true);
    stays_unproven("a * (b + c)", "a * b + c", true);
    stays_unproven("(a + b) * (a + b)", "a * a + b * b", true);
    stays_unproven("a + b + c", "a + b + d", true);
    stays_unproven("-a", "a", true);
    stays_unproven("a * a", "a + a", true);
    // aggregates are atoms: the sum of sums is not the sum of the sum
    let r = exact(
        "SELECT SUM(a) + SUM(b) AS s FROM t",
        "SELECT SUM(a + b) AS s FROM t",
    );
    assert_ne!(r.status, SmtStatus::Proven, "{r:#?}");
}

#[test]
fn cancelling_a_numeric_literal_preserves_the_numeric_type() {
    let result = exact(
        "SELECT TYPEOF(NUMERIC '1' - NUMERIC '1')",
        "SELECT TYPEOF(0)",
    );
    assert!(!result.proven(), "{result:#?}");
}

#[test]
fn visible_float64_is_not_rewritten() {
    // decimal and exponent literals are FLOAT64 in BigQuery: their sums round
    stays_unproven("f + 0.1 + 0.2", "f + (0.1 + 0.2)", false);
    stays_unproven("(f + 1e16) - 1e16", "f", false);
    stays_unproven("a * 1.0", "a", false);
    stays_unproven("a + 0.5 + b", "b + 0.5 + a", false);
    stays_unproven("1.5 * a", "a * 1.5 + a * 0", false);
    // a division returns FLOAT64
    stays_unproven("a / b + c + d", "a / b + (c + d)", false);
    // so does a cast to it, whatever the operand
    stays_unproven(
        "CAST(a AS FLOAT64) + b + c",
        "CAST(a AS FLOAT64) + (b + c)",
        false,
    );
    // columns declared FLOAT64, or anything but INT64/NUMERIC/BIGNUMERIC
    for declared in ["FLOAT64", "STRING", "DATE", "TIMESTAMP", "BOOL", "BYTES"] {
        let schema = typed(&[("a", "INT64"), ("b", declared), ("c", "INT64")]);
        let r = run(
            &select("(a + b) + c"),
            &select("a + (b + c)"),
            true,
            None,
            Some(&schema),
        );
        assert_ne!(r.status, SmtStatus::Proven, "{declared}: {r:#?}");
    }
    // the same columns declared exact are rewritten
    for declared in ["INT64", "NUMERIC", "BIGNUMERIC", "INT", "DECIMAL(10, 2)"] {
        let schema = typed(&[("a", "INT64"), ("b", declared), ("c", "INT64")]);
        let r = run(
            &select("(a + b) + c"),
            &select("a + (b + c)"),
            true,
            None,
            Some(&schema),
        );
        assert_eq!(r.status, SmtStatus::Proven, "{declared}: {r:#?}");
    }
}

#[test]
fn non_numeric_operands_are_not_rewritten() {
    stays_unproven("'x' + a + b", "'x' + (a + b)", false);
    stays_unproven(
        "DATE '2020-01-01' + a + b",
        "DATE '2020-01-01' + (a + b)",
        false,
    );
    stays_unproven("a + INTERVAL 1 DAY + b", "a + (INTERVAL 1 DAY + b)", false);
    stays_unproven("UPPER(a) + b + c", "UPPER(a) + (b + c)", false);
    stays_unproven("SQRT(a) + b + c", "SQRT(a) + (b + c)", false);
    stays_unproven("NULL + a + b", "NULL + (a + b)", false);
    // a function that returns an exact number is an atom
    let r = exact(
        "SELECT (COUNT(*) + SUM(a)) + MAX(b) AS s FROM t",
        "SELECT COUNT(*) + (MAX(b) + SUM(a)) AS s FROM t",
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
    let r = exact(
        "SELECT (ABS(a) + MOD(b, 3)) + c AS s FROM t",
        "SELECT MOD(b, 3) + (c + ABS(a)) AS s FROM t",
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
}

#[test]
fn integer_constants_stay_inside_int64() {
    // the folded constant would not fit INT64: the tree is left as written
    stays_unproven(
        "a + 9223372036854775807 + 1",
        "a + 9223372036854775808",
        false,
    );
    stays_unproven(
        "a * 4611686018427387904 * 4",
        "a * 18446744073709551616",
        false,
    );
    // a product that would expand past the term limit is left alone, quickly
    let big = "(a + b + c + d) * (a + b + c + d) * (a + b + c + d) * (a + b + c + d)";
    let started = Instant::now();
    let r = exact(&select(big), &select(big));
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn exact_arithmetic_combines_with_the_other_proofs() {
    // WHERE comparison reordering and exact sums together
    let r = exact(
        "SELECT a FROM t WHERE 5 < b + c AND a > 1",
        "SELECT a FROM t WHERE a > 1 AND c + b > 5",
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
    // the search for conditions reads the same arithmetic: they are found only once the
    // constants combine (the pair still differs when `o.cid` is NULL, so it is not proven)
    let (a, b) = (
        "SELECT o.id + 1 + 2 AS s FROM o JOIN c ON o.cid = c.id",
        "SELECT o.id + 3 AS s FROM o",
    );
    assert!(exact(a, b).conditions.is_empty());
    let schema = ProverSchema::new()
        .with_table(
            "o",
            TableSchema::new(["id", "cid"]).with_types([("cid", "INT64")]),
        )
        .with_table("c", TableSchema::new(["id"]).with_types([("id", "INT64")]));
    assert!(run(a, b, false, None, Some(&schema)).conditions.is_empty());
    let r = run(a, b, true, None, Some(&schema));
    assert_eq!(r.status, SmtStatus::NotEquivalent, "{r:#?}");
    assert!(r.counterexample.is_some());
    assert!(r
        .conditions
        .iter()
        .any(|c| c.kind == ConditionKind::ForeignKey));
    // the extended-syntax parser takes the same options
    let options = SmtOptions {
        exact_arithmetic: true,
        ..SmtOptions::default()
    };
    let r = prove_equivalent_smt_extended(
        "SELECT x + (y + 1) AS s FROM (VALUES (1, 2)) AS v(x, y)",
        "SELECT (1 + y) + x AS s FROM (VALUES (1, 2)) AS v(x, y)",
        &options,
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
}

#[test]
fn a_counterexample_still_beats_an_exact_proof_it_contradicts() {
    // exact arithmetic never hides a pair that differs for a reason it does not model
    let r = exact(
        "SELECT a + b AS s FROM t WHERE c > 1",
        "SELECT b + a AS s FROM t WHERE c >= 1",
    );
    assert_eq!(r.status, SmtStatus::NotEquivalent, "{r:#?}");
    let c = r.counterexample.expect("a checked database");
    assert!(!c.tables.is_empty());
}

// ------------------------------------------------------------- timeout

const FAST_PAIRS: &[(&str, &str)] = &[
    // proven
    (
        "SELECT a FROM t WHERE a > 1 AND b = 2",
        "SELECT a FROM t WHERE b = 2 AND a > 1",
    ),
    // refuted by a checked database
    ("SELECT a FROM t WHERE a > 1", "SELECT a FROM t WHERE a > 2"),
    // proven only with conditions
    (
        "SELECT o.id FROM o JOIN c ON o.cid = c.id",
        "SELECT o.id FROM o",
    ),
    // refuted by the column count
    ("SELECT a, b FROM t", "SELECT a FROM t"),
    // not decided
    (
        "SELECT a FROM t WHERE a % 7 = 3",
        "SELECT a FROM t WHERE a % 7 = 3 AND a > 0",
    ),
];

/// A pair the predicate search needs seconds for (in a debug build).
fn slow_pair() -> (String, String) {
    let clause: Vec<String> = (1..=14)
        .map(|i| format!("(c{i} < c{n} OR c{n} < c{i} OR c{i} = c{n})", n = i + 1))
        .collect();
    let w = clause.join(" AND ");
    (
        format!("SELECT x FROM t WHERE {w} AND x > 5"),
        format!("SELECT x FROM t WHERE x > 5 AND {w} AND x > 4"),
    )
}

#[test]
fn without_a_timeout_nothing_changes() {
    for (a, b) in FAST_PAIRS {
        let base = plain(a, b);
        let generous = run(a, b, false, Some(Duration::from_secs(60)), None);
        assert_eq!(generous.status, base.status, "{a} / {b}");
        assert_eq!(generous.reason, base.reason);
        assert_eq!(generous.method, base.method);
        assert_eq!(generous.assumptions, base.assumptions);
        assert_eq!(generous.conditions, base.conditions);
        assert!(!base.timed_out && !generous.timed_out);
    }
}

#[test]
fn an_expired_deadline_proves_and_refutes_nothing() {
    // a proof takes steps; with no time none completes
    let r = run(
        FAST_PAIRS[0].0,
        FAST_PAIRS[0].1,
        false,
        Some(Duration::ZERO),
        None,
    );
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.timed_out);
    assert!(r.reason.contains("timed out"), "{}", r.reason);
    assert!(r.assumptions.is_empty() && r.counterexample.is_none() && r.conditions.is_empty());
    // a pair the search would refute is not called refuted
    let r = run(
        FAST_PAIRS[1].0,
        FAST_PAIRS[1].1,
        false,
        Some(Duration::ZERO),
        None,
    );
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.timed_out && r.counterexample.is_none());
    // nor is a conditional proof found
    let r = run(
        FAST_PAIRS[2].0,
        FAST_PAIRS[2].1,
        false,
        Some(Duration::ZERO),
        None,
    );
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.conditions.is_empty());
    // exact arithmetic is no way around it
    let r = run(
        &select("(a + b) + c"),
        &select("a + (b + c)"),
        true,
        Some(Duration::ZERO),
        None,
    );
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.timed_out && r.assumptions.is_empty());
    // A whole-call deadline can expire before the queries have been parsed.
    let r = run(
        FAST_PAIRS[3].0,
        FAST_PAIRS[3].1,
        false,
        Some(Duration::ZERO),
        None,
    );
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.timed_out);
}

#[test]
fn a_deadline_that_falls_anywhere_gives_a_result_the_unbounded_run_agrees_with() {
    let schema = None;
    let mut pairs: Vec<(String, String, bool)> = FAST_PAIRS
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string(), false))
        .collect();
    pairs.push((select("(a + b) + c"), select("a + (b + c)"), true));
    pairs.push((select("a + b - b"), select("a"), true));
    for (a, b, exact_arithmetic) in &pairs {
        let base = run(a, b, *exact_arithmetic, None, schema);
        for micros in [0u64, 1, 20, 50, 100, 200, 500, 1_000, 2_000, 5_000, 20_000] {
            let r = run(
                a,
                b,
                *exact_arithmetic,
                Some(Duration::from_micros(micros)),
                schema,
            );
            let same = r.status == base.status
                && r.reason == base.reason
                && r.assumptions == base.assumptions
                && r.conditions == base.conditions;
            let cut = r.status == SmtStatus::Unknown && r.timed_out;
            // a refutation that survives a deadline is the unbounded one, with its database
            let refuted = r.status == SmtStatus::NotEquivalent
                && base.status == SmtStatus::NotEquivalent
                && r.counterexample.is_some();
            assert!(
                same || cut || refuted,
                "{a} / {b} at {micros} us:\nbounded {r:#?}\nunbounded {base:#?}"
            );
            if cut {
                assert!(r.counterexample.is_none() && r.conditions.is_empty());
            }
        }
    }
}

#[test]
fn the_deadline_bounds_a_search_that_takes_seconds() {
    let (a, b) = slow_pair();
    let started = Instant::now();
    let r = run(&a, &b, false, Some(Duration::from_millis(150)), None);
    let took = started.elapsed();
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.timed_out, "{r:#?}");
    assert!(r.reason.contains("150 ms"), "{}", r.reason);
    assert!(
        took < Duration::from_millis(6_000),
        "the limit was 150 ms and the run took {took:?}"
    );
    // a longer limit buys more search, not a different kind of answer
    let started = Instant::now();
    let r = run(&a, &b, false, Some(Duration::from_millis(600)), None);
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(started.elapsed() < Duration::from_millis(8_000));
}

#[test]
fn deadlines_nest_inside_a_caller_scope() {
    // an outer limit holds for a prover call that asks for none
    let (a, b) = slow_pair();
    let _outer = kumosql_prover::deadline::scope(Some(Duration::from_millis(100)));
    let started = Instant::now();
    let r = run(&a, &b, false, None, None);
    assert!(started.elapsed() < Duration::from_millis(6_000));
    assert_eq!(r.status, SmtStatus::Unknown, "{r:#?}");
    assert!(r.timed_out);
}

#[test]
fn the_limit_ends_with_the_call() {
    let _ = run(
        FAST_PAIRS[0].0,
        FAST_PAIRS[0].1,
        false,
        Some(Duration::ZERO),
        None,
    );
    assert!(!kumosql_prover::deadline::hit());
    let r = plain(FAST_PAIRS[0].0, FAST_PAIRS[0].1);
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
}

#[test]
fn unreasonable_limits_are_rejected_or_harmless() {
    use kumosql_prover::deadline::parse_timeout_ms;
    for bad in [
        "0",
        "-1",
        "1.5",
        "1e3",
        "",
        " 1",
        "0x10",
        "4294967296",
        "18446744073709551616",
    ] {
        assert!(parse_timeout_ms(bad).is_err(), "{bad:?}");
    }
    assert_eq!(parse_timeout_ms("4294967295"), Ok(4_294_967_295));
    // a limit too large to add to the clock is no limit
    let r = run(
        FAST_PAIRS[0].0,
        FAST_PAIRS[0].1,
        false,
        Some(Duration::MAX),
        None,
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
    let r = run(
        FAST_PAIRS[0].0,
        FAST_PAIRS[0].1,
        false,
        Some(Duration::from_millis(u64::from(u32::MAX))),
        None,
    );
    assert_eq!(r.status, SmtStatus::Proven, "{r:#?}");
}

#[test]
fn a_timeout_is_not_serialized_unless_it_happened() {
    let r = plain(FAST_PAIRS[0].0, FAST_PAIRS[0].1);
    let json = serde_json::to_value(&r).unwrap();
    assert!(json.get("timed_out").is_none(), "{json}");
    let r = run(
        FAST_PAIRS[0].0,
        FAST_PAIRS[0].1,
        false,
        Some(Duration::ZERO),
        None,
    );
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["timed_out"], true);
}

/// `ProveOptions::timeout` (what the refactor commands use) carries the limit to the prover and
/// reports `timed_out` the way `SmtOptions::timeout` does.
#[test]
fn prove_options_timeout_reaches_the_prover_and_never_decides() {
    let (a, b) = FAST_PAIRS[0];
    let free = prove_equivalent(a, b, &ProveOptions::default());
    assert_eq!(free.status, EquivalenceStatus::Proven);
    assert!(!free.timed_out);
    assert!(serde_json::to_value(&free)
        .unwrap()
        .get("timed_out")
        .is_none());

    let expired = ProveOptions {
        timeout: Some(Duration::ZERO),
        ..ProveOptions::default()
    };
    let cut = prove_equivalent(a, b, &expired);
    assert_eq!(cut.status, EquivalenceStatus::Unknown, "{cut:#?}");
    assert!(cut.timed_out);
    assert!(
        cut.reason.starts_with(deadline::TIMED_OUT_PREFIX),
        "{cut:#?}"
    );
    assert!(deadline::is_timeout_reason(&cut.reason));
    assert!(cut.proof_method.is_none() && cut.counterexample.is_none());
    assert_eq!(serde_json::to_value(&cut).unwrap()["timed_out"], true);

    // a pair that differs is not reported as refuted by a search that never ran
    let refuted = prove_equivalent(
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        &expired,
    );
    assert_eq!(refuted.status, EquivalenceStatus::Unknown);
    assert!(refuted.timed_out && refuted.counterexample.is_none());

    // a limit that is not reached changes nothing
    let roomy = ProveOptions {
        timeout: Some(Duration::from_secs(3600)),
        ..ProveOptions::default()
    };
    let same = prove_equivalent(a, b, &roomy);
    assert_eq!(same.status, EquivalenceStatus::Proven);
    assert!(!same.timed_out);
}

// ------------------------------------------------------------- the normal form against the evaluator

fn random_expression(rng: &mut impl rand::Rng, depth: u32) -> String {
    if depth == 0 || rng.gen_ratio(1, 5) {
        return match rng.gen_range(0..6) {
            0 => "a".to_string(),
            1 => "b".to_string(),
            2 => "c".to_string(),
            3 => rng.gen_range(0..4).to_string(),
            4 => format!("(-{})", rng.gen_range(1..4)),
            _ => ["a", "b", "c"][rng.gen_range(0..3)].to_string(),
        };
    }
    match rng.gen_range(0..5) {
        0 => format!(
            "({} + {})",
            random_expression(rng, depth - 1),
            random_expression(rng, depth - 1)
        ),
        1 => format!(
            "({} - {})",
            random_expression(rng, depth - 1),
            random_expression(rng, depth - 1)
        ),
        2 => format!(
            "({} * {})",
            random_expression(rng, depth - 1),
            random_expression(rng, depth - 1)
        ),
        3 => format!("(-({}))", random_expression(rng, depth - 1)),
        _ => format!(
            "({} + {} * {})",
            random_expression(rng, depth - 1),
            random_expression(rng, depth - 1),
            random_expression(rng, depth - 1)
        ),
    }
}

fn random_database(rng: &mut impl rand::Rng) -> Database {
    let rows = (0..6)
        .map(|_| {
            (0..3)
                .map(|_| {
                    if rng.gen_ratio(1, 4) {
                        Value::Null
                    } else {
                        Value::Int(rng.gen_range(-3..=3))
                    }
                })
                .collect()
        })
        .collect();
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into(), "c".into()],
            rows,
        },
    );
    db
}

fn rows_of(sql: &str, db: &Database) -> Vec<String> {
    let relation = evaluate_sql(sql, db).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut keys: Vec<String> = relation.rows.iter().map(|r| format!("{r:?}")).collect();
    keys.sort();
    keys
}

#[test]
fn the_exact_normal_form_evaluates_like_the_original_and_is_stable() {
    use rand::{rngs::StdRng, SeedableRng};
    let mut rng = StdRng::seed_from_u64(0x5eed_0001);
    let opts = CanonOptions {
        exact_arithmetic: true,
        ..CanonOptions::default()
    };
    let mut rewritten = 0;
    for _ in 0..500 {
        let expr = random_expression(&mut rng, 3);
        let sql = format!("SELECT {expr} AS s FROM t");
        let canon = canonicalize_sql(&sql, &opts).unwrap_or_else(|e| panic!("{sql}: {e}"));
        if canon.steps.iter().any(|s| s.contains("exact polynomials")) {
            rewritten += 1;
        }
        // the normal form is a fixed point (read it back with the one table named as written)
        let bare = |text: &str| text.replace("__t0.", "").replace(" AS __t0", "");
        let again = canonicalize_sql(&bare(&canon.text), &opts).unwrap();
        assert_eq!(bare(&again.text), bare(&canon.text), "{sql}");
        // the same bag on databases with NULLs, wherever the original evaluates
        for _ in 0..6 {
            let db = random_database(&mut rng);
            assert_eq!(
                rows_of(&sql, &db),
                rows_of(&canon.text, &db),
                "{sql}\n  became {}",
                canon.text
            );
        }
    }
    assert!(
        rewritten > 100,
        "only {rewritten} expressions were rewritten"
    );
}

#[test]
fn equal_normal_forms_are_equal_queries_on_every_sampled_database() {
    use rand::{rngs::StdRng, SeedableRng};
    let mut rng = StdRng::seed_from_u64(0x5eed_0002);
    let mut proven = 0;
    for _ in 0..600 {
        let (x, y) = random_pair(&mut rng);
        let (l, r) = (select(&x), select(&y));
        let verdict = exact(&l, &r);
        if verdict.status != SmtStatus::Proven {
            continue;
        }
        proven += 1;
        for _ in 0..10 {
            let db = random_database(&mut rng);
            assert_eq!(rows_of(&l, &db), rows_of(&r, &db), "{l} / {r}");
        }
    }
    assert!(proven > 150, "only {proven} pairs were proven");
}

/// Two expressions that are equal as polynomials, or only almost: the ones that look equal but
/// differ when a column is NULL are there for the evaluator to catch a wrong proof.
fn random_pair(rng: &mut impl rand::Rng) -> (String, String) {
    let e1 = random_expression(rng, 2);
    let e2 = random_expression(rng, 2);
    let e3 = random_expression(rng, 2);
    match rng.gen_range(0..11) {
        0 => (
            format!("(({e1}) + ({e2})) + ({e3})"),
            format!("({e1}) + (({e2}) + ({e3}))"),
        ),
        1 => (
            format!("({e1}) * (({e2}) + ({e3}))"),
            format!("({e1}) * ({e2}) + ({e1}) * ({e3})"),
        ),
        2 => (format!("({e1}) - ({e2})"), format!("-(({e2}) - ({e1}))")),
        3 => (
            format!("(({e1}) + ({e2})) * (({e1}) - ({e2}))"),
            format!("({e1}) * ({e1}) - ({e2}) * ({e2})"),
        ),
        4 => (
            format!("({e1}) * ({e2}) * ({e3})"),
            format!("({e3}) * (({e2}) * ({e1}))"),
        ),
        5 => (
            format!("({e1}) - ({e1}) + ({e2})"),
            format!("({e2}) + ({e1}) * 0"),
        ),
        // a cancelled term still decides whether the value is NULL
        6 => (format!("({e1}) + ({e2}) - ({e2})"), e1),
        7 => (format!("({e1}) - ({e1})"), "0".to_string()),
        8 => (format!("({e1}) * 0"), "0".to_string()),
        9 => (format!("({e1}) + ({e1})"), format!("({e1}) * 2")),
        _ => (format!("({e1}) + 5 - 3"), format!("({e1}) + 2")),
    }
}
