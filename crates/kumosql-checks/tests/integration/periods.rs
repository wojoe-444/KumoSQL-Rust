//! `periods`: the generated SQL, run on the in-repo evaluator, must return exactly the rows a
//! direct reference model of half-open overlap predicts, on every small bag of rows. Nothing here
//! touches a warehouse.

use std::collections::BTreeMap;

use kumosql_checks::periods::{NullBound, PeriodOverlap, TypedCheckError};
use kumosql_checks::BusinessCheckSql;
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

const TABLE: &str = "proj.ds.prices";

fn run(check: &BusinessCheckSql, columns: &[&str], rows: &[Vec<Sv>]) -> Vec<Vec<Sv>> {
    let mut db = Database::new();
    db.insert(
        TABLE,
        Table {
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            rows: rows.to_vec(),
        },
    );
    let mut got = evaluate_sql(&check.sql, &db)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{}", check.sql))
        .rows;
    got.sort_by_key(|r| format!("{r:?}"));
    got
}

fn int(v: Option<i64>) -> Sv {
    v.map_or(Sv::Null, Sv::Int)
}

/// One period row: entity, start, end (`None` is `NULL`).
type Row = (Option<i64>, Option<i64>, Option<i64>);

/// The reference semantics, written directly from the definition rather than from the query.
fn expected(rows: &[Row], null_start: NullBound, null_end: NullBound) -> Vec<Vec<Sv>> {
    let mut invalid: BTreeMap<(Option<i64>, &str), i64> = BTreeMap::new();
    let mut valid: Vec<(i64, Option<i64>, Option<i64>)> = Vec::new();
    for &(e, s, t) in rows {
        let status = match (e, s, t) {
            (None, _, _) => Some("null_entity"),
            (_, None, _) if null_start == NullBound::Invalid => Some("null_start"),
            (_, _, None) if null_end == NullBound::Invalid => Some("null_end"),
            (_, Some(s), Some(t)) if s >= t => Some("invalid_bounds"),
            _ => None,
        };
        match status {
            Some(k) => *invalid.entry((e, k)).or_default() += 1,
            None => valid.push((e.unwrap(), s, t)),
        }
    }
    // a NULL start is -inf, a NULL end +inf (only reachable when unbounded)
    let lo = |s: Option<i64>| s.unwrap_or(i64::MIN);
    let hi = |t: Option<i64>| t.unwrap_or(i64::MAX);
    let mut pairs: BTreeMap<i64, i64> = BTreeMap::new();
    for i in 0..valid.len() {
        for j in i + 1..valid.len() {
            let (a, b) = (valid[i], valid[j]);
            if a.0 == b.0 && lo(a.1) < hi(b.2) && lo(b.1) < hi(a.2) {
                *pairs.entry(a.0).or_default() += 1;
            }
        }
    }
    let mut out: Vec<Vec<Sv>> = invalid
        .into_iter()
        .map(|((e, k), n)| vec![int(e), Sv::Str(k.into()), Sv::Int(n)])
        .chain(
            pairs
                .into_iter()
                .map(|(e, n)| vec![Sv::Int(e), Sv::Str("overlap".into()), Sv::Int(n)]),
        )
        .collect();
    out.sort_by_key(|r| format!("{r:?}"));
    out
}

fn bags(values: &[Row], max: usize) -> Vec<Vec<Row>> {
    // multisets as non-decreasing index sequences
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
fn agrees_with_reference_on_every_small_bag() {
    let entities = [Some(1), None];
    let bounds = [None, Some(1), Some(2), Some(3)];
    let mut values = Vec::new();
    for e in entities {
        for s in bounds {
            for t in bounds {
                values.push((e, s, t));
            }
        }
    }
    let all = bags(&values, 3);
    let mut tried = 0;
    let mut overlapping = 0;
    for null_start in [NullBound::Invalid, NullBound::Unbounded] {
        for null_end in [NullBound::Invalid, NullBound::Unbounded] {
            let check = PeriodOverlap::new(TABLE, ["product_id"], "valid_from", "valid_to")
                .null_start(null_start)
                .null_end(null_end)
                .violation_sql()
                .unwrap();
            for bag in &all {
                let rows: Vec<Vec<Sv>> = bag
                    .iter()
                    .map(|&(e, s, t)| vec![int(e), int(s), int(t)])
                    .collect();
                let want = expected(bag, null_start, null_end);
                let got = run(&check, &["product_id", "valid_from", "valid_to"], &rows);
                assert_eq!(
                    got, want,
                    "{null_start:?}/{null_end:?} on {bag:?}\n{}",
                    check.sql
                );
                tried += 1;
                overlapping += usize::from(want.iter().any(|r| r[1] == Sv::Str("overlap".into())));
            }
        }
    }
    assert!(tried > 20_000, "{tried}");
    assert!(overlapping > 1_000, "{overlapping}");
}

fn pricing_check() -> BusinessCheckSql {
    PeriodOverlap::new(TABLE, ["product_id", "region"], "valid_from", "valid_to")
        .violation_sql()
        .unwrap()
}

fn date(text: &str) -> Sv {
    Sv::Date(kumosql_prover::value::parse_date(text).unwrap())
}

fn price(product: i64, region: &str, from: &str, to: Option<&str>) -> Vec<Sv> {
    vec![
        Sv::Int(product),
        Sv::Str(region.into()),
        date(from),
        to.map_or(Sv::Null, date),
    ]
}

const PRICE_COLUMNS: [&str; 4] = ["product_id", "region", "valid_from", "valid_to"];

#[test]
fn pricing_history_with_adjacent_periods_and_an_open_current_price_holds() {
    let rows = vec![
        price(1, "EU", "2024-01-01", Some("2024-04-01")),
        price(1, "EU", "2024-04-01", Some("2024-07-01")), // adjacent: allowed
        price(1, "EU", "2024-07-01", None),               // current, open-ended
        price(1, "US", "2024-01-01", None),               // other region of same product
        price(2, "EU", "2024-01-01", None),
    ];
    assert!(run(&pricing_check(), &PRICE_COLUMNS, &rows).is_empty());
}

#[test]
fn nested_identical_and_open_overlaps_are_caught_per_composite_entity() {
    let rows = vec![
        // nested: a promotion inside the base price period
        price(1, "EU", "2024-01-01", Some("2024-12-31")),
        price(1, "EU", "2024-03-01", Some("2024-03-15")),
        // identical periods (a duplicated load)
        price(1, "US", "2024-01-01", Some("2024-02-01")),
        price(1, "US", "2024-01-01", Some("2024-02-01")),
        // two open-ended "current" prices
        price(2, "EU", "2024-01-01", None),
        price(2, "EU", "2024-06-01", None),
        // the same dates in a different region are fine
        price(2, "US", "2024-01-01", Some("2024-06-01")),
    ];
    let got = run(&pricing_check(), &PRICE_COLUMNS, &rows);
    let row = |p: i64, r: &str, n: i64| {
        vec![
            Sv::Int(p),
            Sv::Str(r.into()),
            Sv::Str("overlap".into()),
            Sv::Int(n),
        ]
    };
    let mut want = vec![row(1, "EU", 1), row(1, "US", 1), row(2, "EU", 1)];
    want.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(got, want);
}

#[test]
fn malformed_rows_are_reported_and_withheld_from_the_overlap_verdict() {
    let rows = vec![
        price(1, "EU", "2024-01-01", Some("2024-06-01")),
        // reversed: would "overlap" the row above if read as [2024-06-01, 2024-03-01)
        price(1, "EU", "2024-06-01", Some("2024-03-01")),
        // empty period [a, a)
        price(1, "EU", "2024-02-01", Some("2024-02-01")),
        vec![
            Sv::Int(1),
            Sv::Str("EU".into()),
            Sv::Null,
            date("2024-02-01"),
        ],
        vec![Sv::Null, Sv::Str("EU".into()), date("2024-01-01"), Sv::Null],
    ];
    let got = run(&pricing_check(), &PRICE_COLUMNS, &rows);
    let row = |p: Sv, k: &str, n: i64| vec![p, Sv::Str("EU".into()), Sv::Str(k.into()), Sv::Int(n)];
    let mut want = vec![
        row(Sv::Int(1), "invalid_bounds", 2),
        row(Sv::Int(1), "null_start", 1),
        row(Sv::Null, "null_entity", 1),
    ];
    want.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(got, want, "no overlap verdict is drawn from malformed rows");
}

#[test]
fn output_names_avoid_entity_columns_and_quote_identifiers() {
    let check = PeriodOverlap::new("p.d.t`x", ["violation", "a`b"], "s", "e")
        .violation_sql()
        .unwrap();
    assert_eq!(
        check.columns,
        ["violation", "a`b", "violation_", "violation_count"]
    );
    assert!(check.sql.contains("`p.d.t\\`x`"));
    assert!(check.sql.contains("`a\\`b`"));
    assert!(check.standalone().trim_end().ends_with(';'));
}

#[test]
fn output_names_avoid_entity_columns_in_any_case() {
    // BigQuery column names are case-insensitive, and a query result cannot repeat one.
    let check = PeriodOverlap::new("p.d.t", ["Violation", "VIOLATION_COUNT"], "s", "e")
        .violation_sql()
        .unwrap();
    assert_eq!(
        check.columns,
        [
            "Violation",
            "VIOLATION_COUNT",
            "violation_",
            "violation_count_"
        ]
    );
}

#[test]
fn entity_columns_named_like_internal_names_do_not_change_the_result() {
    let check = PeriodOverlap::new(TABLE, ["status", "k0"], "n", "period_start")
        .violation_sql()
        .unwrap();
    let rows = vec![
        vec![Sv::Str("valid".into()), Sv::Int(1), Sv::Int(1), Sv::Int(5)],
        vec![Sv::Str("valid".into()), Sv::Int(1), Sv::Int(4), Sv::Int(9)],
        vec![Sv::Str("valid".into()), Sv::Int(2), Sv::Int(9), Sv::Int(3)],
    ];
    let got = run(&check, &["status", "k0", "n", "period_start"], &rows);
    let mut want = vec![
        vec![
            Sv::Str("valid".into()),
            Sv::Int(1),
            Sv::Str("overlap".into()),
            Sv::Int(1),
        ],
        vec![
            Sv::Str("valid".into()),
            Sv::Int(2),
            Sv::Str("invalid_bounds".into()),
            Sv::Int(1),
        ],
    ];
    want.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(got, want, "{}", check.sql);
}

#[test]
fn invalid_inputs_are_refused_without_echoing_names() {
    let base = || PeriodOverlap::new("p.d.secret_table", ["secret_col"], "s", "e");
    let cases: Vec<(PeriodOverlap, &str)> = vec![
        (
            PeriodOverlap {
                table: " ".into(),
                ..base()
            },
            "table",
        ),
        (
            PeriodOverlap {
                entity: vec![],
                ..base()
            },
            "entity",
        ),
        (
            PeriodOverlap {
                entity: vec!["secret_col".into(), "secret_col".into()],
                ..base()
            },
            "entity",
        ),
        (
            PeriodOverlap {
                end: "s".into(),
                ..base()
            },
            "end",
        ),
        (
            PeriodOverlap {
                start: "secret_col".into(),
                ..base()
            },
            "start",
        ),
        (
            PeriodOverlap {
                end: "secret_col".into(),
                ..base()
            },
            "end",
        ),
        (
            PeriodOverlap {
                start: String::new(),
                ..base()
            },
            "start",
        ),
        (
            PeriodOverlap {
                end: "a\nb".into(),
                ..base()
            },
            "end",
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
fn serde_is_strict() {
    let json = r#"{"table":"p.d.t","entity":["id"],"start":"s","end":"e",
                   "null_start":"invalid","null_end":"unbounded"}"#;
    let parsed: PeriodOverlap = serde_json::from_str(json).unwrap();
    assert_eq!(parsed, PeriodOverlap::new("p.d.t", ["id"], "s", "e"));
    let round: PeriodOverlap =
        serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
    assert_eq!(round, parsed);

    for bad in [
        // a NULL convention may not be left implicit
        r#"{"table":"p.d.t","entity":["id"],"start":"s","end":"e","null_start":"invalid"}"#,
        // unknown field
        r#"{"table":"p.d.t","entity":["id"],"start":"s","end":"e","null_start":"invalid",
            "null_end":"unbounded","inclusive_end":true}"#,
        // unknown variant
        r#"{"table":"p.d.t","entity":["id"],"start":"s","end":"e","null_start":"open",
            "null_end":"unbounded"}"#,
    ] {
        assert!(serde_json::from_str::<PeriodOverlap>(bad).is_err(), "{bad}");
    }
}
