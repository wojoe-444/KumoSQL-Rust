//! `reconciliation`: the generated SQL, run on the in-repo evaluator, must return exactly the
//! rows a direct reference model predicts, on every small pair of header and line bags. Amounts
//! are exact `NUMERIC` values; nothing here touches a warehouse.

use std::collections::{BTreeMap, HashMap};

use kumosql_checks::reconciliation::{
    AmountSource, InvoiceReconciliation, Tolerance, TypedCheckError,
};
use kumosql_checks::BusinessCheckSql;
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

const HEADERS: &str = "proj.billing.invoices";
const LINES: &str = "proj.billing.invoice_lines";

/// Exact NUMERIC values, produced by the evaluator itself so no decimal crate is needed.
struct Numerics(HashMap<i64, Sv>);

impl Numerics {
    fn new() -> Self {
        Self(HashMap::new())
    }

    /// `cents / 100` as NUMERIC.
    fn cents(&mut self, cents: i64) -> Sv {
        self.0
            .entry(cents)
            .or_insert_with(|| {
                let sign = if cents < 0 { "-" } else { "" };
                let text = format!("{sign}{}.{:02}", cents.abs() / 100, cents.abs() % 100);
                let db = Database::new();
                let rows = evaluate_sql(&format!("SELECT CAST('{text}' AS NUMERIC) AS v"), &db)
                    .unwrap()
                    .rows;
                rows[0][0].clone()
            })
            .clone()
    }

    fn opt(&mut self, cents: Option<i64>) -> Sv {
        cents.map_or(Sv::Null, |c| self.cents(c))
    }
}

fn int(v: Option<i64>) -> Sv {
    v.map_or(Sv::Null, Sv::Int)
}

fn check(tolerance: &str) -> BusinessCheckSql {
    InvoiceReconciliation::new(
        AmountSource::new(HEADERS, ["invoice_id"], "total_amount"),
        AmountSource::new(LINES, ["invoice_id"], "line_amount"),
        tolerance.parse().unwrap(),
    )
    .violation_sql()
    .unwrap()
}

fn run(
    check: &BusinessCheckSql,
    headers: (&[&str], Vec<Vec<Sv>>),
    lines: (&[&str], Vec<Vec<Sv>>),
) -> Vec<Vec<Sv>> {
    let mut db = Database::new();
    for (name, (columns, rows)) in [(HEADERS, headers), (LINES, lines)] {
        db.insert(
            name,
            Table {
                columns: columns.iter().map(|c| (*c).to_owned()).collect(),
                rows,
            },
        );
    }
    evaluate_sql(&check.sql, &db)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{}", check.sql))
        .rows
}

/// Bag equality without an ordering on values (`1.0` and `1.00` are equal NUMERICs).
fn same_bag(got: &[Vec<Sv>], want: &[Vec<Sv>]) -> bool {
    let mut rest: Vec<&Vec<Sv>> = got.iter().collect();
    for w in want {
        match rest.iter().position(|g| *g == w) {
            Some(i) => {
                rest.swap_remove(i);
            }
            None => return false,
        }
    }
    rest.is_empty()
}

/// One row: invoice key, amount in cents (`None` is `NULL`).
type Row = (Option<i64>, Option<i64>);

#[derive(Default, Clone)]
struct Side {
    rows: i64,
    null_amounts: i64,
    total: Option<i64>,
}

fn aggregate(rows: &[Row]) -> BTreeMap<Option<i64>, Side> {
    let mut out: BTreeMap<Option<i64>, Side> = BTreeMap::new();
    for &(k, a) in rows {
        let s = out.entry(k).or_default();
        s.rows += 1;
        match a {
            None => s.null_amounts += 1,
            Some(a) => s.total = Some(s.total.unwrap_or(0) + a),
        }
    }
    out
}

/// The reference semantics, written from the rule rather than from the query.
fn expected(n: &mut Numerics, headers: &[Row], lines: &[Row], tolerance: i64) -> Vec<Vec<Sv>> {
    let h = aggregate(headers);
    let l = aggregate(lines);
    let mut keys: Vec<Option<i64>> = h.keys().chain(l.keys()).copied().collect();
    keys.sort();
    keys.dedup();
    let mut out = Vec::new();
    let mut emit =
        |n: &mut Numerics, key: Option<i64>, label: &str, hs: Option<&Side>, ls: Option<&Side>| {
            let ht = hs.and_then(|s| s.total);
            let lt = ls.and_then(|s| s.total);
            out.push(vec![
                int(key),
                Sv::Str(label.into()),
                int(hs.map(|s| s.rows)),
                int(ls.map(|s| s.rows)),
                n.opt(ht),
                n.opt(lt),
                n.opt(ht.zip(lt).map(|(a, b)| a - b)),
            ]);
        };
    for key in keys {
        if key.is_none() {
            // NULL keys never match: each side is reported on its own, and only as a NULL key.
            if let Some(hs) = h.get(&key) {
                emit(n, key, "null_header_key", Some(hs), None);
            }
            if let Some(ls) = l.get(&key) {
                emit(n, key, "null_line_key", None, Some(ls));
            }
            continue;
        }
        let (hs, ls) = (h.get(&key), l.get(&key));
        match (hs, ls) {
            (Some(_), None) => emit(n, key, "missing_lines", hs, ls),
            (None, Some(_)) => emit(n, key, "missing_header", hs, ls),
            _ => {}
        }
        if hs.is_some_and(|s| s.rows > 1) {
            emit(n, key, "duplicate_header", hs, ls);
        }
        if hs.is_some_and(|s| s.null_amounts > 0) {
            emit(n, key, "null_header_amount", hs, ls);
        }
        if ls.is_some_and(|s| s.null_amounts > 0) {
            emit(n, key, "null_line_amount", hs, ls);
        }
        if let (Some(hv), Some(lv)) = (hs, ls) {
            if hv.rows == 1 && hv.null_amounts == 0 && lv.null_amounts == 0 {
                let diff = hv.total.unwrap() - lv.total.unwrap();
                if diff.abs() > tolerance {
                    emit(n, key, "total_mismatch", hs, ls);
                }
            }
        }
    }
    out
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

fn table(n: &mut Numerics, rows: &[Row]) -> Vec<Vec<Sv>> {
    rows.iter().map(|&(k, a)| vec![int(k), n.opt(a)]).collect()
}

#[test]
fn agrees_with_reference_on_every_small_instance() {
    let mut n = Numerics::new();
    let keys = [Some(1), None];
    let header_values: Vec<Row> = keys
        .iter()
        .flat_map(|&k| [None, Some(100), Some(250)].map(|a| (k, a)))
        .collect();
    let line_values: Vec<Row> = keys
        .iter()
        .flat_map(|&k| [None, Some(100), Some(150), Some(-50)].map(|a| (k, a)))
        .collect();
    let header_bags = bags(&header_values, 2);
    let line_bags = bags(&line_values, 3);
    let mut tried = 0;
    let mut mismatches = 0;
    // 0.50 is exactly reachable as a difference (1.00 header vs 1.50 line): equality passes
    for (tolerance, cents) in [("0", 0), ("0.5", 50)] {
        let check = check(tolerance);
        for hb in &header_bags {
            for lb in &line_bags {
                let want = expected(&mut n, hb, lb, cents);
                let got = run(
                    &check,
                    (&["invoice_id", "total_amount"], table(&mut n, hb)),
                    (&["invoice_id", "line_amount"], table(&mut n, lb)),
                );
                assert!(
                    same_bag(&got, &want),
                    "tolerance {tolerance}\nheaders {hb:?}\nlines {lb:?}\ngot  {got:?}\nwant {want:?}\n{}",
                    check.sql
                );
                tried += 1;
                mismatches += usize::from(
                    want.iter()
                        .any(|r| r[1] == Sv::Str("total_mismatch".into())),
                );
            }
        }
    }
    assert!(tried > 8_000, "{tried}");
    assert!(mismatches > 500, "{mismatches}");
}

fn violations(rows: &[Vec<Sv>]) -> Vec<String> {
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
fn difference_equal_to_tolerance_passes_and_one_cent_more_fails() {
    let mut n = Numerics::new();
    let headers = vec![(Some(1), Some(1000)), (Some(2), Some(1000))];
    // invoice 1 is off by exactly 0.01, invoice 2 by 0.02
    let lines = vec![
        (Some(1), Some(600)),
        (Some(1), Some(399)),
        (Some(2), Some(998)),
    ];
    let got = run(
        &check("0.01"),
        (&["invoice_id", "total_amount"], table(&mut n, &headers)),
        (&["invoice_id", "line_amount"], table(&mut n, &lines)),
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0][0], Sv::Int(2));
    assert_eq!(got[0][1], Sv::Str("total_mismatch".into()));
    assert_eq!(got[0][6], n.cents(2));
}

#[test]
fn credit_lines_with_negative_amounts_reconcile() {
    let mut n = Numerics::new();
    let headers = vec![(Some(7), Some(-2500)), (Some(8), Some(0))];
    let lines = vec![
        (Some(7), Some(-3000)),
        (Some(7), Some(500)),
        (Some(8), Some(1999)),
        (Some(8), Some(-1999)),
    ];
    let got = run(
        &check("0"),
        (&["invoice_id", "total_amount"], table(&mut n, &headers)),
        (&["invoice_id", "line_amount"], table(&mut n, &lines)),
    );
    assert!(got.is_empty(), "{got:?}");
}

#[test]
fn fanout_never_multiplies_the_header_total() {
    // a naive `JOIN lines USING (invoice_id)` then `SUM(header.total)` would read 3 x 30.00
    let mut n = Numerics::new();
    let headers = vec![(Some(1), Some(3000))];
    let lines = vec![
        (Some(1), Some(1000)),
        (Some(1), Some(1000)),
        (Some(1), Some(1000)),
    ];
    let got = run(
        &check("0"),
        (&["invoice_id", "total_amount"], table(&mut n, &headers)),
        (&["invoice_id", "line_amount"], table(&mut n, &lines)),
    );
    assert!(got.is_empty(), "{got:?}");
}

#[test]
fn duplicate_headers_withhold_the_total_comparison() {
    // two identical headers whose single total matches the lines: the duplicate is reported,
    // and no `total_mismatch` is drawn from a doubled header sum
    let mut n = Numerics::new();
    let headers = vec![(Some(1), Some(3000)), (Some(1), Some(3000))];
    let lines = vec![(Some(1), Some(3000))];
    let got = run(
        &check("0"),
        (&["invoice_id", "total_amount"], table(&mut n, &headers)),
        (&["invoice_id", "line_amount"], table(&mut n, &lines)),
    );
    assert_eq!(violations(&got), ["duplicate_header"]);
    assert_eq!(got[0][2], Sv::Int(2));
}

#[test]
fn null_amounts_and_missing_sides_are_never_read_as_zero() {
    let mut n = Numerics::new();
    let headers = vec![
        (Some(1), Some(1000)), // a NULL line that "should" be 0.00 still reports
        (Some(2), None),       // NULL header total with lines summing to 0.00
        (Some(3), Some(0)),    // empty invoice: no lines at all
    ];
    let lines = vec![
        (Some(1), Some(1000)),
        (Some(1), None),
        (Some(2), Some(0)),
        (Some(4), Some(0)), // orphan line
    ];
    let got = run(
        &check("0"),
        (&["invoice_id", "total_amount"], table(&mut n, &headers)),
        (&["invoice_id", "line_amount"], table(&mut n, &lines)),
    );
    assert_eq!(
        violations(&got),
        [
            "missing_header",
            "missing_lines",
            "null_header_amount",
            "null_line_amount"
        ]
    );
    assert!(!violations(&got).contains(&"total_mismatch".to_owned()));
}

#[test]
fn composite_keys_and_integer_amounts() {
    // invoice numbers repeat across companies: the key is (company_id, invoice_no)
    let check = InvoiceReconciliation::new(
        AmountSource::new(HEADERS, ["company_id", "invoice_no"], "total_cents"),
        AmountSource::new(LINES, ["company", "invoice"], "cents"),
        Tolerance::zero(),
    )
    .violation_sql()
    .unwrap();
    assert_eq!(
        check.columns,
        [
            "company_id",
            "invoice_no",
            "violation",
            "header_rows",
            "line_rows",
            "header_total",
            "line_total",
            "difference"
        ]
    );
    let i = |v: i64| Sv::Int(v);
    let got = run(
        &check,
        (
            &["company_id", "invoice_no", "total_cents"],
            vec![vec![i(1), i(10), i(500)], vec![i(2), i(10), i(700)]],
        ),
        (
            &["company", "invoice", "cents"],
            vec![
                vec![i(1), i(10), i(500)],
                vec![i(2), i(10), i(300)],
                vec![i(2), i(10), i(300)],
            ],
        ),
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        &got[0][..3],
        &[i(2), i(10), Sv::Str("total_mismatch".into())]
    );
    assert_eq!(got[0][7], i(100));
}

#[test]
fn tolerance_parsing_is_exact_and_strict() {
    for (text, canonical) in [
        ("0", "0"),
        ("000", "0"),
        ("0.0", "0"),
        ("0.010", "0.01"),
        ("12.5", "12.5"),
        ("0.000000001", "0.000000001"),
        (
            "99999999999999999999999999999.999999999",
            "99999999999999999999999999999.999999999",
        ),
    ] {
        assert_eq!(
            text.parse::<Tolerance>().unwrap().as_str(),
            canonical,
            "{text}"
        );
    }
    for bad in [
        "",
        "-0.01",
        "+1",
        "1e-2",
        ".5",
        "5.",
        " 1",
        "1 ",
        "0x1",
        "1,5",
        "NaN",
        "inf",
        "0.0000000001",                   // 10 fractional digits: NUMERIC would round
        "100000000000000000000000000000", // 30 integer digits
    ] {
        let err = bad.parse::<Tolerance>().unwrap_err();
        assert!(
            matches!(
                err,
                TypedCheckError::InvalidInput {
                    field: "tolerance",
                    ..
                }
            ),
            "{bad}"
        );
    }
}

#[test]
fn serde_is_strict() {
    let json = r#"{
        "headers": {"table": "p.b.invoices", "key": ["invoice_id"], "amount": "total"},
        "lines": {"table": "p.b.lines", "key": ["invoice_id"], "amount": "amount"},
        "tolerance": "0.01"
    }"#;
    let parsed: InvoiceReconciliation = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.tolerance.as_str(), "0.01");
    let round: InvoiceReconciliation =
        serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
    assert_eq!(round, parsed);

    for bad in [
        // a JSON number could carry a binary float: refused
        json.replace(r#""0.01""#, "0.01"),
        json.replace(r#""0.01""#, r#""-0.01""#),
        // tolerance may not be omitted
        json.replace(
            r#",
        "tolerance": "0.01""#,
            "",
        ),
        // unknown fields, at top level and in a side
        json.replace(r#""tolerance""#, r#""relative": "0.1", "tolerance""#),
        json.replace(
            r#""amount": "total""#,
            r#""amount": "total", "currency": "EUR""#,
        ),
    ] {
        assert!(
            serde_json::from_str::<InvoiceReconciliation>(&bad).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn invalid_inputs_are_refused_without_echoing_names() {
    let side = || AmountSource::new("p.d.secret_table", ["secret_key"], "secret_amount");
    let base = || InvoiceReconciliation::new(side(), side(), Tolerance::zero());
    let cases: Vec<(InvoiceReconciliation, &str)> = vec![
        (
            InvoiceReconciliation {
                headers: AmountSource {
                    table: String::new(),
                    ..side()
                },
                ..base()
            },
            "headers.table",
        ),
        (
            InvoiceReconciliation {
                lines: AmountSource {
                    key: vec![],
                    ..side()
                },
                ..base()
            },
            "lines.key",
        ),
        (
            InvoiceReconciliation {
                lines: AmountSource {
                    key: vec!["secret_key".into(), "other".into()],
                    ..side()
                },
                ..base()
            },
            "lines.key",
        ),
        (
            InvoiceReconciliation {
                headers: AmountSource {
                    amount: "secret_key".into(),
                    ..side()
                },
                ..base()
            },
            "headers.amount",
        ),
        (
            InvoiceReconciliation {
                headers: AmountSource {
                    key: vec!["k".into(), "k".into()],
                    ..side()
                },
                ..base()
            },
            "headers.key",
        ),
    ];
    for (input, field) in cases {
        let err = input.violation_sql().unwrap_err();
        let TypedCheckError::InvalidInput { field: f, .. } = &err else {
            panic!("{err:?}")
        };
        assert_eq!(*f, field);
        assert!(!err.to_string().contains("secret"), "{err}");
    }
}

#[test]
fn output_names_avoid_key_columns() {
    let check = InvoiceReconciliation::new(
        AmountSource::new("p.d.h", ["difference"], "a"),
        AmountSource::new("p.d.l", ["difference"], "a"),
        Tolerance::zero(),
    )
    .violation_sql()
    .unwrap();
    assert_eq!(check.columns[0], "difference");
    assert_eq!(check.columns.last().unwrap(), "difference_");
}
