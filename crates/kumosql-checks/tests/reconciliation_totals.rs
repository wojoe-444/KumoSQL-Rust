//! `reconciliation::exact_totals`: what a zero-row result establishes about invoice totals.
//!
//! The exact reading is checked against the generated SQL on the in-repo evaluator: on every
//! small instance, zero rows with tolerance `0` must coincide with the premises and exact
//! per-invoice and grand-total equality. Adversarial cases show a positive tolerance passing
//! unequal totals, the drift it allows across invoices, a rounding counterexample and inexact
//! `FLOAT64` sums. The same statements are proved in
//! `experiments/sql-foundations/behavior/InvoiceTotals.lean`.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_checks::reconciliation::{
    AmountSource, AmountType, InvoiceReconciliation, PremiseBasis, Side, TotalsPremise,
    TotalsReading, TypedCheckError, WithheldReason,
};
use kumosql_checks::BusinessCheckSql;
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

const HEADERS: &str = "proj.billing.invoices";
const LINES: &str = "proj.billing.invoice_lines";
const TYPES: [AmountType; 4] = [
    AmountType::Int64,
    AmountType::Numeric,
    AmountType::BigNumeric,
    AmountType::Float64,
];

fn rule(tolerance: &str) -> InvoiceReconciliation {
    InvoiceReconciliation::new(
        AmountSource::new(HEADERS, ["invoice_id"], "total_amount"),
        AmountSource::new(LINES, ["invoice_id"], "line_amount"),
        tolerance.parse().unwrap(),
    )
}

/// A NUMERIC value from decimal text, produced by the evaluator itself.
fn numeric(text: &str) -> Sv {
    one(&format!("SELECT CAST('{text}' AS NUMERIC) AS v"))
}

fn one(sql: &str) -> Sv {
    evaluate_sql(sql, &Database::new()).unwrap().rows[0][0].clone()
}

fn cents(c: i64) -> Sv {
    let sign = if c < 0 { "-" } else { "" };
    numeric(&format!("{sign}{}.{:02}", c.abs() / 100, c.abs() % 100))
}

fn run(check: &BusinessCheckSql, headers: Vec<Vec<Sv>>, lines: Vec<Vec<Sv>>) -> Vec<Vec<Sv>> {
    let mut db = Database::new();
    for (name, amount, rows) in [
        (HEADERS, "total_amount", headers),
        (LINES, "line_amount", lines),
    ] {
        db.insert(
            name,
            Table {
                columns: vec!["invoice_id".to_owned(), amount.to_owned()],
                rows,
            },
        );
    }
    evaluate_sql(&check.sql, &db)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{}", check.sql))
        .rows
}

fn labels(rows: &[Vec<Sv>]) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .map(|r| match &r[1] {
            Sv::Str(s) => s.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    v.sort();
    v
}

#[test]
fn exact_only_for_zero_tolerance_and_exact_types() {
    // Mirrors `InvoiceTotals.withheld` and `exact_reading_iff`.
    for tolerance in ["0", "0.000", "0.000000001", "0.01", "1"] {
        let rule = rule(tolerance);
        let zero = rule.tolerance.is_zero();
        assert_eq!(zero, matches!(tolerance, "0" | "0.000"));
        for headers in TYPES {
            for lines in TYPES {
                let reading = rule.exact_totals(headers, lines).unwrap();
                let mut want = Vec::new();
                if !zero {
                    want.push(WithheldReason::NonzeroTolerance);
                }
                if headers == AmountType::Float64 {
                    want.push(WithheldReason::InexactAmount {
                        side: Side::Headers,
                    });
                }
                if lines == AmountType::Float64 {
                    want.push(WithheldReason::InexactAmount { side: Side::Lines });
                }
                if want.is_empty() {
                    assert_eq!(
                        reading,
                        TotalsReading::Exact {
                            premises: TotalsPremise::ALL.to_vec()
                        }
                    );
                } else {
                    assert_eq!(reading, TotalsReading::Withheld { reasons: want });
                }
            }
        }
    }
}

#[test]
fn checked_premises_name_exactly_the_generated_violations() {
    let sql = rule("0").violation_sql().unwrap().sql;
    let parts: Vec<&str> = sql.split(" AS `violation`").collect();
    let generated: BTreeSet<&str> = parts[..parts.len() - 1]
        .iter()
        .filter_map(|part| part.rsplit_once('\'').map(|(head, _)| head))
        .filter_map(|head| head.rsplit_once('\'').map(|(_, label)| label))
        .collect();
    assert_eq!(generated.len(), 8, "{generated:?}");
    let mut discharged = BTreeSet::new();
    for premise in TotalsPremise::ALL {
        let labels = premise.violations();
        assert_eq!(
            premise.basis() == PremiseBasis::Checked,
            !labels.is_empty(),
            "{premise:?}"
        );
        assert!(!premise.description().is_empty());
        for label in labels {
            assert!(generated.contains(label), "{label}");
            assert!(discharged.insert(*label), "{label} listed twice");
        }
    }
    // Every violation except the comparison itself discharges a premise.
    let mut rest: Vec<_> = generated.difference(&discharged).collect();
    rest.sort();
    assert_eq!(rest, [&"total_mismatch"]);
    assert_eq!(
        TotalsPremise::ExactAmounts.basis(),
        PremiseBasis::Declared,
        "amount types are the caller's declaration"
    );
}

#[test]
fn reading_serializes_as_tagged_json() {
    let exact = rule("0")
        .exact_totals(AmountType::Int64, AmountType::BigNumeric)
        .unwrap();
    let json = serde_json::to_value(&exact).unwrap();
    assert_eq!(json["reading"], "exact");
    assert_eq!(json["premises"][0], "one_header_per_invoice");
    assert_eq!(json["premises"][7], "complete_run");
    let withheld = rule("0.01")
        .exact_totals(AmountType::Numeric, AmountType::Float64)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&withheld).unwrap(),
        serde_json::json!({
            "reading": "withheld",
            "reasons": [
                {"reason": "nonzero_tolerance"},
                {"reason": "inexact_amount", "side": "lines"}
            ]
        })
    );
    for reading in [exact, withheld] {
        let back: TotalsReading =
            serde_json::from_str(&serde_json::to_string(&reading).unwrap()).unwrap();
        assert_eq!(back, reading);
    }
    let types: Vec<AmountType> =
        serde_json::from_str(r#"["int64", "numeric", "bignumeric", "float64"]"#).unwrap();
    assert_eq!(types, TYPES);
    assert!(serde_json::from_str::<AmountType>(r#""FLOAT64""#).is_err());
    assert!(serde_json::from_str::<AmountType>(r#""decimal""#).is_err());
}

#[test]
fn invalid_rules_have_no_reading() {
    let mut bad = rule("0");
    bad.lines.key.push("company_id".into());
    assert!(matches!(
        bad.exact_totals(AmountType::Numeric, AmountType::Numeric),
        Err(TypedCheckError::InvalidInput {
            field: "lines.key",
            ..
        })
    ));
}

/// One row: invoice key, amount in cents (`None` is `NULL`).
type Row = (Option<i64>, Option<i64>);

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

/// Per key: row count, NULL amounts, exact sum of non-NULL amounts.
fn sides(rows: &[Row]) -> BTreeMap<Option<i64>, (usize, usize, i64)> {
    let mut out: BTreeMap<_, (usize, usize, i64)> = BTreeMap::new();
    for &(k, a) in rows {
        let s = out.entry(k).or_default();
        s.0 += 1;
        match a {
            None => s.1 += 1,
            Some(a) => s.2 += a,
        }
    }
    out
}

/// The premises and per-invoice exact agreement, read directly from the rows
/// (`InvoiceTotals.Grain`, `Coverage`, `NoNull` and `Agree`).
fn premises_hold(headers: &[Row], lines: &[Row]) -> bool {
    let (h, l) = (sides(headers), sides(lines));
    let no_null = |rows: &[Row]| rows.iter().all(|(k, a)| k.is_some() && a.is_some());
    no_null(headers)
        && no_null(lines)
        && h.keys().eq(l.keys())
        && h.iter().all(|(k, hs)| hs.0 == 1 && hs.2 == l[k].2)
}

fn grand(rows: &[Row]) -> i64 {
    rows.iter().filter_map(|r| r.1).sum()
}

fn table(rows: &[Row], amounts: &mut BTreeMap<i64, Sv>) -> Vec<Vec<Sv>> {
    rows.iter()
        .map(|&(k, a)| {
            vec![
                k.map_or(Sv::Null, Sv::Int),
                a.map_or(Sv::Null, |a| {
                    amounts.entry(a).or_insert_with(|| cents(a)).clone()
                }),
            ]
        })
        .collect()
}

#[test]
fn zero_rows_coincide_with_exact_totals_on_every_small_instance() {
    let check = rule("0").violation_sql().unwrap();
    assert!(rule("0")
        .exact_totals(AmountType::Numeric, AmountType::Numeric)
        .unwrap()
        .is_exact());
    let header_values: Vec<Row> = [Some(1), Some(2), None]
        .into_iter()
        .flat_map(|k| [None, Some(100), Some(250)].map(|a| (k, a)))
        .collect();
    let mut line_values: Vec<Row> = [Some(1), Some(2)]
        .into_iter()
        .flat_map(|k| [Some(100), Some(150), Some(-50)].map(|a| (k, a)))
        .collect();
    line_values.extend([(None, Some(100)), (Some(1), None)]);
    let mut amounts = BTreeMap::new();
    let (mut tried, mut clean, mut multi) = (0, 0, 0);
    for hb in bags(&header_values, 2) {
        for lb in bags(&line_values, 3) {
            let rows = run(&check, table(&hb, &mut amounts), table(&lb, &mut amounts));
            let holds = premises_hold(&hb, &lb);
            // `exact_premises` and `exact_complete`: zero rows exactly when the premises hold.
            assert_eq!(
                rows.is_empty(),
                holds,
                "headers {hb:?}\nlines {lb:?}\n{rows:?}"
            );
            if holds {
                // `exact_reconciliation`: the grand totals are equal.
                assert_eq!(grand(&hb), grand(&lb), "headers {hb:?}\nlines {lb:?}");
                clean += 1;
                multi += usize::from(sides(&hb).len() > 1);
            }
            tried += 1;
        }
    }
    assert!(tried > 9_000, "{tried}");
    assert!(clean >= 10, "{clean}");
    assert!(multi >= 1, "{multi}");
}

#[test]
fn positive_tolerance_passes_unequal_totals_and_drifts_across_invoices() {
    // `InvoiceTotals.drift`: three invoices, each line total one cent short.
    let headers: Vec<Vec<Sv>> = (1..=3).map(|k| vec![Sv::Int(k), cents(1000)]).collect();
    let lines: Vec<Vec<Sv>> = (1..=3).map(|k| vec![Sv::Int(k), cents(999)]).collect();
    let within = rule("0.01");
    assert!(run(
        &within.violation_sql().unwrap(),
        headers.clone(),
        lines.clone()
    )
    .is_empty());
    assert_eq!(
        within
            .exact_totals(AmountType::Numeric, AmountType::Numeric)
            .unwrap(),
        TotalsReading::Withheld {
            reasons: vec![WithheldReason::NonzeroTolerance]
        }
    );
    // The grand totals are 0.03 apart, three times the tolerance.
    let gap = one("SELECT CAST('30.00' AS NUMERIC) - CAST('29.97' AS NUMERIC) AS v");
    assert_eq!(gap, numeric("0.03"));
    let exact = run(&rule("0").violation_sql().unwrap(), headers, lines);
    assert_eq!(labels(&exact), ["total_mismatch"; 3]);
    assert!(exact.iter().all(|r| r[6] == cents(1)));
}

#[test]
fn rounding_lines_before_the_check_is_hidden_by_a_cent_of_tolerance() {
    // `InvoiceTotals.rounding_counterexample`: three thirds of 1.000, in mills.
    let mills = [333_i64, 333, 334];
    let line_rows = |values: Vec<Sv>| -> Vec<Vec<Sv>> {
        values.into_iter().map(|v| vec![Sv::Int(1), v]).collect()
    };
    let header = vec![vec![Sv::Int(1), numeric("1.00")]];
    let unrounded: Vec<Sv> = mills
        .iter()
        .map(|m| numeric(&format!("0.{m:03}")))
        .collect();
    let exact = rule("0").violation_sql().unwrap();
    assert!(run(&exact, header.clone(), line_rows(unrounded)).is_empty());

    // Rounding each line half up to cents (as an upstream load might) loses a cent, although
    // the rounded total, 1.00, still equals the header (`InvoiceTotals.toCents`).
    let to_cents = |m: i64| (m + 5) / 10;
    assert_eq!(to_cents(mills.iter().sum()), 100);
    let rounded: Vec<i64> = mills.iter().map(|&m| to_cents(m)).collect();
    assert_eq!(rounded, [33, 33, 33]);
    let rounded: Vec<Sv> = rounded.into_iter().map(cents).collect();
    let within = rule("0.01");
    assert!(run(
        &within.violation_sql().unwrap(),
        header.clone(),
        line_rows(rounded.clone())
    )
    .is_empty());
    assert!(!within
        .exact_totals(AmountType::Numeric, AmountType::Numeric)
        .unwrap()
        .is_exact());
    let reported = run(&exact, header, line_rows(rounded));
    assert_eq!(labels(&reported), ["total_mismatch"]);
    assert_eq!(reported[0][6], cents(1));
}

#[test]
fn float_sums_are_not_exact_and_withhold_the_reading() {
    // Absorption: 1e16 + 1 rounds back to 1e16, so a FLOAT64 comparison sees no difference
    // although the exact totals differ by one.
    let big = 1e16_f64;
    assert_eq!(big + 1.0, big);
    // Order dependence: SUM has no defined order, and the result depends on it.
    assert_ne!((0.1_f64 + 0.2) + 0.3, 0.1 + (0.2 + 0.3));
    let headers = vec![vec![Sv::Int(1), Sv::Float(big)]];
    let lines = vec![
        vec![Sv::Int(1), Sv::Float(big)],
        vec![Sv::Int(1), Sv::Float(1.0)],
    ];
    let rule = rule("0");
    assert!(run(&rule.violation_sql().unwrap(), headers, lines).is_empty());
    assert_eq!(
        rule.exact_totals(AmountType::Float64, AmountType::Float64)
            .unwrap(),
        TotalsReading::Withheld {
            reasons: vec![
                WithheldReason::InexactAmount {
                    side: Side::Headers
                },
                WithheldReason::InexactAmount { side: Side::Lines },
            ]
        }
    );
}
