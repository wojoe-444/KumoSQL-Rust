//! `period_calendar` and `calendar_integrity`: the generated SQL, run on the in-repo BigQuery
//! evaluator over small invented tables, returns the rows the rule predicts. Nothing here touches
//! a warehouse. The evaluator's clock is pinned, because freshness reads `CURRENT_DATE()`.

use kumosql_api::{
    business_checks_json, generate_business_checks, BusinessChecksRequest, GeneratedCheck,
    NamedCheck,
};
use kumosql_checks::calendar::{
    CalendarIntegrity, CalendarSource, PeriodCalendar, PeriodValue, TypedCheckError,
};
use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
use kumosql_pipeline::sqlx_config::find_config;
use kumosql_sql::validate_readonly_query;

/// A calendar table row: key, first date, last date.
type Week = (&'static str, (i32, u32, u32), (i32, u32, u32));

const SALES: &str = "shop.weekly_sales";
const CALENDAR: &str = "shop.fiscal_calendar";

fn d(y: i32, m: u32, day: u32) -> Value {
    Value::date(y, m, day)
}

fn s(text: &str) -> Value {
    Value::str(text)
}

fn n(v: i64) -> Value {
    Value::Int64(v)
}

/// `YYYY-MM-DD` of a pinned "today", as microseconds since the epoch at midnight UTC.
fn now(y: i32, m: u32, day: u32) -> i64 {
    let date = chrono_free_days(y, m, day);
    date * 86_400 * 1_000_000
}

/// Days since the epoch (Howard Hinnant's algorithm), to avoid a direct chrono dependency.
fn chrono_free_days(y: i32, m: u32, d: u32) -> i64 {
    let (y, m, d) = (i64::from(y), i64::from(m), i64::from(d));
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn sales(rows: Vec<(Option<i64>, Option<Value>)>) -> Database {
    let mut db = Database::new();
    db.add(
        SALES,
        Table::new(
            vec![
                ("store_id".into(), EvalType::Int64),
                ("sales_date".into(), EvalType::Date),
            ],
            rows.into_iter()
                .map(|(store, date)| {
                    vec![
                        store.map_or(Value::Null, Value::Int64),
                        date.unwrap_or(Value::Null),
                    ]
                })
                .collect(),
        ),
    );
    db
}

fn run(sql: &str, db: &Database, today: (i32, u32, u32)) -> Vec<Vec<Value>> {
    let options = EvalOptions {
        now_micros: Some(now(today.0, today.1, today.2)),
        ..EvalOptions::default()
    };
    let mut rows = evaluate(sql, db, &options)
        .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{sql}"))
        .rows;
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

fn generate(check: impl Into<kumosql_api::BusinessCheck>) -> GeneratedCheck {
    let request = BusinessChecksRequest {
        checks: vec![NamedCheck::new("c1", check)],
    };
    let mut out = generate_business_checks(&request)
        .expect("generates")
        .report;
    out.checks.remove(0)
}

fn iso() -> CalendarSource {
    CalendarSource::IsoWeek
}

/// Three fiscal years: 52, 53 and 52 weeks. FY2024 (starting 2024-01-29) has a 53rd week that
/// starts 2025-01-27; FY2025 starts 2025-02-03.
fn fiscal() -> CalendarSource {
    CalendarSource::FiscalYearStarts {
        year_starts: ["2023-01-30", "2024-01-29", "2025-02-03", "2026-02-02"]
            .map(String::from)
            .to_vec(),
    }
}

fn table_calendar(value: PeriodValue) -> CalendarSource {
    CalendarSource::Table {
        table: CALENDAR.into(),
        key: "week_key".into(),
        start: "week_start".into(),
        end: "week_end".into(),
        period_value: value,
    }
}

/// The calendar table for the end of FY2024 and the start of FY2025, including week 53.
fn calendar_db(mut db: Database, weeks: &[Week]) -> Database {
    db.add(
        CALENDAR,
        Table::new(
            vec![
                ("week_key".into(), EvalType::String),
                ("week_start".into(), EvalType::Date),
                ("week_end".into(), EvalType::Date),
            ],
            weeks
                .iter()
                .map(|(k, a, b)| vec![s(k), d(a.0, a.1, a.2), d(b.0, b.1, b.2)])
                .collect(),
        ),
    );
    db
}

const FY_WEEKS: [Week; 4] = [
    ("2024-W52", (2025, 1, 20), (2025, 1, 26)),
    ("2024-W53", (2025, 1, 27), (2025, 2, 2)),
    ("2025-W01", (2025, 2, 3), (2025, 2, 9)),
    ("2025-W02", (2025, 2, 10), (2025, 2, 16)),
];

// ================================================================================ ISO weeks

#[test]
fn iso_year_with_week_53_is_continuous() {
    // 2020 has 53 ISO weeks: Monday 2020-12-28 is 2020-W53 and 2021-01-04 is 2021-W01.
    let db = sales(vec![
        (Some(1), Some(d(2020, 12, 14))),
        (Some(1), Some(d(2020, 12, 21))),
        (Some(1), Some(d(2020, 12, 30))), // a Wednesday inside week 53
        (Some(1), Some(d(2021, 1, 4))),
        (Some(1), Some(d(2021, 1, 11))),
    ]);
    let check = PeriodCalendar::continuity(SALES, "sales_date", ["store_id"], iso());
    let sql = generate(check).sql;
    assert!(run(&sql, &db, (2021, 1, 12)).is_empty());
}

#[test]
fn iso_missing_week_53_is_a_gap_labelled_by_iso_year_and_week() {
    let db = sales(vec![
        (Some(1), Some(d(2020, 12, 21))),
        (Some(1), Some(d(2021, 1, 4))),
        (Some(2), Some(d(2020, 12, 21))),
        (Some(2), Some(d(2020, 12, 28))),
        (Some(2), Some(d(2021, 1, 4))),
    ]);
    let check = PeriodCalendar::continuity(SALES, "sales_date", ["store_id"], iso());
    let rows = run(&generate(check).sql, &db, (2021, 1, 12));
    assert_eq!(
        rows,
        vec![vec![n(1), s("gap"), s("2020-W52"), s("2021-W01"), n(1)]]
    );
}

#[test]
fn iso_coverage_reports_every_missing_week_of_the_range() {
    // Weeks 2020-W51 .. 2021-W02 are required; W52 and W53 have no rows.
    let db = sales(vec![
        (Some(1), Some(d(2020, 12, 14))),
        (Some(1), Some(d(2021, 1, 4))),
        (Some(1), Some(d(2021, 1, 11))),
    ]);
    let check = PeriodCalendar::coverage(SALES, "sales_date", iso(), "2020-12-14", "2021-01-17");
    let rows = run(&generate(check).sql, &db, (2021, 1, 18));
    assert_eq!(
        rows,
        vec![
            vec![s("missing_period"), s("2020-W52"), d(2020, 12, 21)],
            vec![s("missing_period"), s("2020-W53"), d(2020, 12, 28)],
        ]
    );
}

#[test]
fn iso_coverage_passes_when_every_week_has_a_row_and_sees_outer_weeks() {
    let db = sales(vec![
        (Some(1), Some(d(2020, 12, 21))),
        (Some(1), Some(d(2020, 12, 28))),
        (Some(1), Some(d(2021, 1, 4))),
    ]);
    let pass = PeriodCalendar::coverage(SALES, "sales_date", iso(), "2020-12-21", "2021-01-10");
    assert!(run(&generate(pass).sql, &db, (2021, 1, 18)).is_empty());
    // The same range extended by a week at the end: the table has nothing for 2021-W02.
    let longer = PeriodCalendar::coverage(SALES, "sales_date", iso(), "2020-12-21", "2021-01-11");
    assert_eq!(
        run(&generate(longer).sql, &db, (2021, 1, 18)),
        vec![vec![s("missing_period"), s("2021-W02"), d(2021, 1, 11)]]
    );
}

#[test]
fn rows_with_a_null_or_unmapped_period_are_reported_by_continuity() {
    let calendar = table_calendar(PeriodValue::Date);
    let db = calendar_db(
        sales(vec![
            (Some(1), Some(d(2025, 1, 20))),
            (Some(1), None),
            (Some(1), None),
            (Some(1), Some(d(2030, 1, 1))), // beyond the calendar table
        ]),
        &FY_WEEKS,
    );
    let check = PeriodCalendar::continuity(SALES, "sales_date", ["store_id"], calendar);
    assert_eq!(
        run(&generate(check).sql, &db, (2025, 1, 21)),
        vec![
            vec![n(1), s("null_period"), Value::Null, Value::Null, n(2)],
            vec![n(1), s("outside_calendar"), Value::Null, Value::Null, n(1)],
        ]
    );
}

// ================================================================================ fiscal years

#[test]
fn fiscal_calendar_reads_week_counts_from_the_year_starts() {
    let years = fiscal().fiscal_years().unwrap();
    let weeks: Vec<u32> = years.iter().map(|y| y.weeks).collect();
    assert_eq!(weeks, vec![52, 53, 52]);
    assert_eq!(years[1].start, "2024-01-29");
}

#[test]
fn fiscal_53_week_year_is_continuous_across_the_year_boundary() {
    let db = sales(vec![
        (Some(7), Some(d(2025, 1, 20))), // FY2024 week 52
        (Some(7), Some(d(2025, 1, 29))), // FY2024 week 53, midweek
        (Some(7), Some(d(2025, 2, 3))),  // FY2025 week 1
    ]);
    let check = PeriodCalendar::continuity(SALES, "sales_date", ["store_id"], fiscal());
    assert!(run(&generate(check).sql, &db, (2025, 2, 4)).is_empty());
}

#[test]
fn fiscal_calendar_labels_week_53_and_does_not_assume_52_weeks() {
    // A calendar that assumed 52 weeks would call 2025-01-27 week 1 of the next year and report
    // no gap. Under the definition the week exists, and skipping it is a gap.
    let db = sales(vec![
        (Some(7), Some(d(2025, 1, 20))),
        (Some(7), Some(d(2025, 2, 3))),
    ]);
    let check = PeriodCalendar::continuity(SALES, "sales_date", ["store_id"], fiscal());
    assert_eq!(
        run(&generate(check).sql, &db, (2025, 2, 4)),
        vec![vec![n(7), s("gap"), s("2024-W52"), s("2025-W01"), n(1)]]
    );
    // The 52-week years have no week 53: 2024-01-22 and 2024-01-29 are the last week of FY2023
    // and the first of FY2024.
    let coverage =
        PeriodCalendar::coverage(SALES, "sales_date", fiscal(), "2024-01-22", "2024-02-04");
    let both = sales(vec![(Some(7), Some(d(2024, 1, 22)))]);
    assert_eq!(
        run(&generate(coverage).sql, &both, (2025, 2, 4)),
        vec![vec![s("missing_period"), s("2024-W01"), d(2024, 1, 29)]]
    );
}

#[test]
fn fiscal_coverage_flags_a_range_that_runs_past_the_calendar() {
    let db = sales(vec![(Some(7), Some(d(2026, 1, 26)))]);
    // The calendar ends on 2026-02-01; asking about February leaves weeks it cannot judge.
    let check = PeriodCalendar::coverage(SALES, "sales_date", fiscal(), "2026-01-26", "2026-02-15");
    assert_eq!(
        run(&generate(check).sql, &db, (2026, 2, 1)),
        vec![vec![s("range_outside_calendar"), Value::Null, Value::Null]]
    );
    let inside =
        PeriodCalendar::coverage(SALES, "sales_date", fiscal(), "2026-01-26", "2026-02-01");
    assert!(run(&generate(inside).sql, &db, (2026, 2, 1)).is_empty());
}

#[test]
fn fiscal_year_starts_must_be_whole_ascending_weeks() {
    let bad = |starts: &[&str]| {
        CalendarSource::FiscalYearStarts {
            year_starts: starts.iter().map(|s| (*s).to_owned()).collect(),
        }
        .fiscal_years()
    };
    assert!(bad(&["2024-01-29"]).is_err(), "needs a closing date");
    assert!(bad(&["2024-01-29", "2024-01-29"]).is_err(), "ascending");
    assert!(bad(&["2025-01-27", "2024-01-29"]).is_err(), "ascending");
    assert!(bad(&["2024-01-29", "2025-01-28"]).is_err(), "whole weeks");
    assert!(bad(&["2024-02-30", "2025-02-03"]).is_err(), "real dates");
    assert!(bad(&["2024-01-29", "2030-01-28"]).is_err(), "sanity limit");
    assert!(bad(&["2024-01-29", "2025-02-03"]).is_ok(), "a 53-week year");
}

// ================================================================================ calendar table

#[test]
fn calendar_table_with_week_53_and_a_missing_week() {
    let db = calendar_db(
        sales(vec![
            (Some(1), Some(d(2025, 1, 21))),
            (Some(1), Some(d(2025, 2, 11))), // skips W53 and 2025-W01
        ]),
        &FY_WEEKS,
    );
    let check = PeriodCalendar::continuity(
        SALES,
        "sales_date",
        ["store_id"],
        table_calendar(PeriodValue::Date),
    );
    assert_eq!(
        run(&generate(check).sql, &db, (2025, 2, 12)),
        vec![vec![n(1), s("gap"), s("2024-W52"), s("2025-W02"), n(2)]]
    );
}

#[test]
fn calendar_table_matched_by_key() {
    let mut db = Database::new();
    db.add(
        SALES,
        Table::new(
            vec![
                ("store_id".into(), EvalType::Int64),
                ("fiscal_week".into(), EvalType::String),
            ],
            vec![
                vec![n(1), s("2024-W52")],
                vec![n(1), s("2024-W53")],
                vec![n(1), s("2025-W01")],
                vec![n(2), s("2024-W52")],
                vec![n(2), s("2025-W01")],
                vec![n(2), s("2025-W9")], // not a calendar key
            ],
        ),
    );
    let db = calendar_db(db, &FY_WEEKS);
    let check = PeriodCalendar::continuity(
        SALES,
        "fiscal_week",
        ["store_id"],
        table_calendar(PeriodValue::Key),
    );
    assert_eq!(
        run(&generate(check).sql, &db, (2025, 2, 4)),
        vec![
            vec![n(2), s("gap"), s("2024-W52"), s("2025-W01"), n(1)],
            vec![n(2), s("outside_calendar"), Value::Null, Value::Null, n(1)],
        ]
    );
}

#[test]
fn calendar_integrity_finds_overlaps_gaps_duplicates_and_nulls() {
    let ok = calendar_db(Database::new(), &FY_WEEKS);
    let check = CalendarIntegrity::new(table_calendar(PeriodValue::Date));
    let sql = generate(check.clone()).sql;
    assert!(run(&sql, &ok, (2025, 2, 4)).is_empty());

    let weeks: [Week; 5] = [
        ("a", (2025, 1, 6), (2025, 1, 12)),
        ("b", (2025, 1, 13), (2025, 1, 19)),
        ("c", (2025, 1, 21), (2025, 1, 26)), // 2025-01-20 is in no period
        ("d", (2025, 1, 26), (2025, 2, 1)),  // starts on the previous end
        ("a", (2025, 2, 2), (2025, 2, 8)),   // key `a` again
    ];
    let bad = calendar_db(Database::new(), &weeks);
    let rows = run(&sql, &bad, (2025, 2, 4));
    let kinds: Vec<String> = rows
        .iter()
        .map(|r| match &r[0] {
            Value::String(s) => s.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "duplicate_key",
            "duplicate_key",
            "gap_before_period",
            "overlapping_period"
        ]
    );
}

// ================================================================================ duplicates

#[test]
fn duplicate_periods_per_entity() {
    let db = sales(vec![
        (Some(1), Some(d(2021, 1, 4))),
        (Some(1), Some(d(2021, 1, 6))), // the same ISO week
        (Some(1), Some(d(2021, 1, 7))), // and again
        (Some(2), Some(d(2021, 1, 4))), // a different entity: not a duplicate
        (Some(1), Some(d(2021, 1, 11))),
    ]);
    let check = PeriodCalendar::duplicates(SALES, "sales_date", ["store_id"], iso());
    let generated = generate(check);
    assert_eq!(
        generated.columns,
        [
            "store_id",
            "period_key",
            "period_start",
            "violation",
            "violation_count"
        ]
    );
    assert_eq!(
        run(&generated.sql, &db, (2021, 1, 12)),
        vec![vec![
            n(1),
            s("2021-W01"),
            d(2021, 1, 4),
            s("duplicate_period"),
            n(3)
        ]]
    );
    // Without an entity, the two stores' rows of the same week are duplicates too.
    let table_level = PeriodCalendar::duplicates(SALES, "sales_date", Vec::<String>::new(), iso());
    assert_eq!(
        run(&generate(table_level).sql, &db, (2021, 1, 12)),
        vec![vec![
            s("2021-W01"),
            d(2021, 1, 4),
            s("duplicate_period"),
            n(4)
        ]]
    );
}

#[test]
fn no_duplicates_passes() {
    let db = sales(vec![
        (Some(1), Some(d(2021, 1, 4))),
        (Some(1), Some(d(2021, 1, 11))),
        (Some(2), Some(d(2021, 1, 4))),
    ]);
    let check = PeriodCalendar::duplicates(SALES, "sales_date", ["store_id"], iso());
    assert!(run(&generate(check).sql, &db, (2021, 1, 12)).is_empty());
}

#[test]
fn an_entity_column_named_like_an_output_column_keeps_its_name() {
    let mut db = Database::new();
    db.add(
        SALES,
        Table::new(
            vec![
                ("violation".into(), EvalType::Int64),
                ("period_key".into(), EvalType::Int64),
                ("sales_date".into(), EvalType::Date),
            ],
            vec![
                vec![n(1), n(9), d(2021, 1, 4)],
                vec![n(1), n(9), d(2021, 1, 5)],
            ],
        ),
    );
    let check = PeriodCalendar::duplicates(SALES, "sales_date", ["violation", "period_key"], iso());
    let generated = generate(check);
    assert_eq!(
        generated.columns,
        [
            "violation",
            "period_key",
            "period_key_",
            "period_start",
            "violation_",
            "violation_count"
        ]
    );
    assert_eq!(
        run(&generated.sql, &db, (2021, 1, 12)),
        vec![vec![
            n(1),
            n(9),
            s("2021-W01"),
            d(2021, 1, 4),
            s("duplicate_period"),
            n(2)
        ]]
    );
}

// ================================================================================ freshness

#[test]
fn freshness_counts_periods_from_the_calendar_not_days() {
    // Today is in 2021-W02. The latest data is in 2020-W53, two periods behind.
    let db = sales(vec![
        (Some(1), Some(d(2020, 12, 21))),
        (Some(1), Some(d(2020, 12, 29))),
    ]);
    let today = (2021, 1, 14);
    let behind = |lag| {
        let check = PeriodCalendar::freshness(SALES, "sales_date", iso(), lag);
        run(&generate(check).sql, &db, today)
    };
    assert_eq!(
        behind(1),
        vec![vec![s("stale"), s("2020-W53"), s("2021-W02"), n(2), n(1)]]
    );
    assert!(behind(2).is_empty());
    assert!(behind(3).is_empty());
}

#[test]
fn freshness_follows_a_fiscal_53rd_week() {
    let db = sales(vec![(Some(1), Some(d(2025, 1, 21)))]); // FY2024 week 52
    let check = PeriodCalendar::freshness(SALES, "sales_date", fiscal(), 1);
    // On 2025-02-04 the current period is FY2025 week 1: two periods later, through week 53.
    assert_eq!(
        run(&generate(check.clone()).sql, &db, (2025, 2, 4)),
        vec![vec![s("stale"), s("2024-W52"), s("2025-W01"), n(2), n(1)]]
    );
    // One week earlier it is week 53, one period behind.
    assert!(run(&generate(check).sql, &db, (2025, 1, 28)).is_empty());
}

#[test]
fn freshness_reports_empty_tables_and_dates_beyond_the_calendar() {
    let empty = sales(vec![]);
    let check = PeriodCalendar::freshness(SALES, "sales_date", iso(), 0);
    assert_eq!(
        run(&generate(check).sql, &empty, (2021, 1, 14)),
        vec![vec![
            s("no_periods"),
            Value::Null,
            s("2021-W02"),
            Value::Null,
            n(0)
        ]]
    );
    let db = sales(vec![(Some(1), Some(d(2026, 1, 26)))]);
    let fiscal_check = PeriodCalendar::freshness(SALES, "sales_date", fiscal(), 0);
    let rows = run(&generate(fiscal_check).sql, &db, (2027, 1, 1));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], s("today_outside_calendar"));
}

#[test]
fn freshness_says_it_depends_on_today() {
    let generated = generate(PeriodCalendar::freshness(SALES, "sales_date", iso(), 1));
    assert!(generated.description.contains("CURRENT_DATE()"));
    assert!(generated.script.contains("CURRENT_DATE()"));
    let other = generate(PeriodCalendar::duplicates(
        SALES,
        "sales_date",
        ["store_id"],
        iso(),
    ));
    assert!(!other.script.contains("CURRENT_DATE"));
}

// ================================================================================ generated text

fn all_checks() -> Vec<PeriodCalendar> {
    let mut checks = Vec::new();
    for calendar in [
        iso(),
        fiscal(),
        table_calendar(PeriodValue::Date),
        table_calendar(PeriodValue::Key),
    ] {
        checks.push(PeriodCalendar::coverage(
            SALES,
            "sales_date",
            calendar.clone(),
            "2024-01-01",
            "2024-12-31",
        ));
        checks.push(PeriodCalendar::duplicates(
            SALES,
            "sales_date",
            ["store_id", "channel"],
            calendar.clone(),
        ));
        checks.push(PeriodCalendar::continuity(
            SALES,
            "sales_date",
            ["store_id"],
            calendar.clone(),
        ));
        checks.push(PeriodCalendar::continuity(
            SALES,
            "sales_date",
            Vec::<String>::new(),
            calendar.clone(),
        ));
        checks.push(PeriodCalendar::freshness(SALES, "sales_date", calendar, 2));
    }
    checks
}

#[test]
fn every_generated_statement_is_a_read_only_query() {
    for check in all_checks() {
        let generated = generate(check.clone());
        validate_readonly_query(&generated.sql)
            .unwrap_or_else(|e| panic!("{check:?}: {e}\n{}", generated.sql));
        validate_readonly_query(generated.script.trim_end().trim_end_matches(';'))
            .unwrap_or_else(|e| panic!("script of {check:?}: {e}"));
    }
    let integrity = generate(CalendarIntegrity::new(table_calendar(PeriodValue::Date)));
    validate_readonly_query(&integrity.sql).expect("integrity query is read-only");
}

#[test]
fn week_counts_are_never_written_into_the_sql() {
    for check in all_checks() {
        let sql = generate(check).sql;
        for forbidden in ["52", "53", "364", "371", "INTERVAL 52", "INTERVAL 364"] {
            assert!(!sql.contains(forbidden), "{forbidden} in\n{sql}");
        }
    }
    let iso_sql = generate(PeriodCalendar::continuity(
        SALES,
        "sales_date",
        ["store_id"],
        iso(),
    ))
    .sql;
    assert!(iso_sql.contains("EXTRACT(ISOYEAR FROM"));
    assert!(iso_sql.contains("EXTRACT(ISOWEEK FROM"));
    assert!(iso_sql.contains("DATE_TRUNC("));
    // Continuity compares calendar sequence numbers, never dates plus an interval.
    assert!(iso_sql.contains("next_seq - seq > 1"));
    assert!(!iso_sql.contains("INTERVAL 7 DAY)) <"));
}

#[test]
fn identifiers_and_literals_are_escaped() {
    let check = PeriodCalendar::duplicates(
        "shop.weekly`sales",
        "sales`date",
        ["store`id"],
        CalendarSource::Table {
            table: "shop.fiscal`calendar".into(),
            key: "k".into(),
            start: "s".into(),
            end: "e".into(),
            period_value: PeriodValue::Date,
        },
    );
    let sql = generate(check).sql;
    assert!(sql.contains("`shop.weekly\\`sales`"));
    assert!(sql.contains("`sales\\`date`"));
    assert!(sql.contains("`store\\`id`"));
    assert!(sql.contains("`shop.fiscal\\`calendar`"));
    validate_readonly_query(&sql).expect("still a query");
}

#[test]
fn invalid_inputs_are_refused_without_echoing_values() {
    let refuse = |check: PeriodCalendar| match check.violation_sql() {
        Err(TypedCheckError::InvalidInput { field, .. }) => field,
        other => panic!("expected a refusal: {other:?}"),
    };
    let ok = || PeriodCalendar::duplicates(SALES, "sales_date", ["store_id"], iso());
    assert_eq!(
        refuse(PeriodCalendar {
            table: " ".into(),
            ..ok()
        }),
        "table"
    );
    assert_eq!(
        refuse(PeriodCalendar {
            period: String::new(),
            ..ok()
        }),
        "period"
    );
    assert_eq!(
        refuse(PeriodCalendar {
            entity: vec!["a".into(), "a".into()],
            ..ok()
        }),
        "entity"
    );
    assert_eq!(
        refuse(PeriodCalendar {
            entity: vec!["sales_date".into()],
            ..ok()
        }),
        "entity"
    );
    // A rule takes only the fields it uses.
    assert_eq!(
        refuse(PeriodCalendar {
            max_lag: Some(1),
            ..ok()
        }),
        "max_lag"
    );
    assert_eq!(
        refuse(PeriodCalendar {
            from: Some("2024-01-01".into()),
            ..ok()
        }),
        "from"
    );
    let fresh = PeriodCalendar::freshness(SALES, "sales_date", iso(), 1);
    assert_eq!(
        refuse(PeriodCalendar {
            entity: vec!["store_id".into()],
            ..fresh.clone()
        }),
        "entity"
    );
    assert_eq!(
        refuse(PeriodCalendar {
            max_lag: None,
            ..fresh
        }),
        "max_lag"
    );
    let cover =
        |from: &str, to: &str| PeriodCalendar::coverage(SALES, "sales_date", iso(), from, to);
    assert_eq!(refuse(cover("2024-13-01", "2024-12-31")), "from");
    assert_eq!(refuse(cover("2024-12-31", "2024-01-01")), "from");
    assert_eq!(refuse(cover("2024-01-01'; DROP", "2024-12-31")), "from");
    assert_eq!(
        refuse(PeriodCalendar {
            to: None,
            ..cover("2024-01-01", "2024-12-31")
        }),
        "from"
    );
    let same_columns = CalendarSource::Table {
        table: CALENDAR.into(),
        key: "k".into(),
        start: "k".into(),
        end: "e".into(),
        period_value: PeriodValue::Key,
    };
    assert_eq!(
        refuse(PeriodCalendar::continuity(
            SALES,
            "sales_date",
            ["store_id"],
            same_columns
        )),
        "calendar"
    );
    let message = PeriodCalendar {
        table: "secret.dataset.t\u{7}".into(),
        ..ok()
    }
    .violation_sql()
    .unwrap_err()
    .to_string();
    assert!(!message.contains("secret"), "{message}");
    // Only a calendar table has an integrity check.
    assert!(CalendarIntegrity::new(iso()).violation_sql().is_err());
}

// ================================================================================ SQLX

#[test]
fn assertions_are_sqlx_files_with_an_assertion_config_block() {
    for check in all_checks() {
        let generated = generate(check.clone());
        let assertion = generated
            .assertion
            .expect("calendar checks carry an assertion");
        assert_eq!(assertion.name, "kumosql_c1");
        assert_eq!(assertion.file_name, "kumosql_c1.sqlx");
        let source = &assertion.source;
        assert!(source.starts_with("config {\n  type: \"assertion\",\n  name: \"kumosql_c1\","));
        assert!(
            source.ends_with(&format!("{}\n", generated.sql)),
            "the query ends the file"
        );
        assert!(!generated.sql.trim_end().ends_with(';'));
        assert!(source.contains("-- Zero rows"));
        if check.rule == kumosql_checks::calendar::CalendarRule::Freshness {
            assert!(
                source.contains("CURRENT_DATE()"),
                "time dependence is stated"
            );
        }
        // The config block is read by the project's own SQLX reader and names an assertion.
        let config = find_config(source)
            .expect("config parses")
            .expect("has a config block");
        let tree = kumosql_pipeline::sqlx_config::tree(&config.root, source);
        let get = |key: &str| tree.get(key).map(kumosql_pipeline::sqlx_config::show_value);
        assert_eq!(get("type").as_deref(), Some("\"assertion\""));
        assert_eq!(get("name").as_deref(), Some("\"kumosql_c1\""));
        // The SQL after the block is a read-only query.
        let query = &source[config.end()..];
        validate_readonly_query(query).unwrap_or_else(|e| panic!("{e}\n{query}"));
    }
}

#[test]
fn the_assertion_returns_the_same_rows_as_the_plain_query() {
    let db = sales(vec![
        (Some(1), Some(d(2020, 12, 21))),
        (Some(1), Some(d(2021, 1, 4))),
    ]);
    let check = PeriodCalendar::continuity(SALES, "sales_date", ["store_id"], iso());
    let generated = generate(check);
    let assertion = generated.assertion.unwrap();
    let options = EvalOptions::default();
    let plain = evaluate(&generated.sql, &db, &options).unwrap().rows;
    let sqlx = evaluate(&assertion.source, &db, &options).unwrap().rows;
    assert_eq!(plain, sqlx);
    assert_eq!(plain.len(), 1);
}

#[test]
fn text_sqlx_could_reinterpret_is_withheld_from_the_assertion_only() {
    let check = PeriodCalendar::duplicates("shop.weekly${x}", "sales_date", ["store_id"], iso());
    let generated = generate(check);
    assert!(generated.assertion.is_none());
    assert!(generated.assertion_error.unwrap().contains("SQLX"));
    assert!(
        generated.sql.contains("${x}"),
        "the plain query is still produced"
    );
}

// ================================================================================ the request

#[test]
fn a_json_request_names_the_calendar_and_returns_scripts_and_assertions() {
    let request = r#"{
      "request": "kumosql/business-checks-request/v1",
      "checks": [
        {"id": "weekly_sales_no_gaps", "check": "period_calendar", "rule": "continuity",
         "table": "shop.weekly_sales", "period": "sales_date", "entity": ["store_id"],
         "calendar": {"type": "fiscal_year_starts",
                      "year_starts": ["2023-01-30", "2024-01-29", "2025-02-03", "2026-02-02"]}},
        {"id": "weekly_sales_fresh", "check": "period_calendar", "rule": "freshness",
         "table": "shop.weekly_sales", "period": "sales_date", "entity": [],
         "calendar": {"type": "iso_week"}, "max_lag": 1},
        {"id": "weekly_sales_calendar", "check": "calendar_integrity",
         "calendar": {"type": "table", "table": "shop.fiscal_calendar", "key": "week_key",
                      "start": "week_start", "end": "week_end", "period_value": "date"}}
      ]
    }"#;
    let doc = business_checks_json(request).expect("generates").report;
    assert!(!doc.executed);
    let kinds: Vec<&str> = doc.checks.iter().map(|c| c.kind.as_str()).collect();
    assert_eq!(
        kinds,
        ["period_calendar", "period_calendar", "calendar_integrity"]
    );
    assert!(doc.checks.iter().all(|c| c.assertion.is_some()));
    assert_eq!(
        doc.checks[0].assertion.as_ref().unwrap().name,
        "kumosql_weekly_sales_no_gaps"
    );
}

#[test]
fn a_request_with_a_field_the_rule_does_not_use_or_an_unknown_field_is_refused() {
    let with = |extra: &str| {
        format!(
            r#"{{"request": "kumosql/business-checks-request/v1", "checks": [
            {{"id": "a", "check": "period_calendar", "rule": "duplicates",
              "table": "shop.weekly_sales", "period": "sales_date", "entity": ["store_id"],
              "calendar": {{"type": "iso_week"}}{extra}}}]}}"#
        )
    };
    assert!(business_checks_json(&with("")).is_ok());
    for extra in [r#", "max_lag": 2"#, r#", "tz": "UTC""#, r#", "from": null"#] {
        let err = business_checks_json(&with(extra)).unwrap_err().to_string();
        assert!(
            !err.contains("sales_date") && !err.contains("shop"),
            "{err}"
        );
    }
    let bad_calendar = with("").replace(
        r#"{"type": "iso_week"}"#,
        r#"{"type": "iso_week", "weeks": 52}"#,
    );
    assert!(business_checks_json(&bad_calendar).is_err());
}

#[test]
fn period_calendar_accepts_omitted_or_empty_entity_for_table_rules() {
    let coverage_omitted = r#"{
      "request": "kumosql/business-checks-request/v1",
      "checks": [{
        "id": "cov_omitted",
        "check": "period_calendar",
        "rule": "coverage",
        "table": "proj.ds.orders",
        "period": "order_date",
        "calendar": {"type": "iso_week"},
        "from": "2026-01-01",
        "to": "2026-01-31"
      }]
    }"#;
    let coverage_empty = r#"{
      "request": "kumosql/business-checks-request/v1",
      "checks": [{
        "id": "cov_empty",
        "check": "period_calendar",
        "rule": "coverage",
        "table": "proj.ds.orders",
        "period": "order_date",
        "entity": [],
        "calendar": {"type": "iso_week"},
        "from": "2026-01-01",
        "to": "2026-01-31"
      }]
    }"#;
    let freshness_omitted = r#"{
      "request": "kumosql/business-checks-request/v1",
      "checks": [{
        "id": "fresh_omitted",
        "check": "period_calendar",
        "rule": "freshness",
        "table": "proj.ds.orders",
        "period": "order_date",
        "calendar": {"type": "iso_week"},
        "max_lag": 1
      }]
    }"#;
    let freshness_empty = r#"{
      "request": "kumosql/business-checks-request/v1",
      "checks": [{
        "id": "fresh_empty",
        "check": "period_calendar",
        "rule": "freshness",
        "table": "proj.ds.orders",
        "period": "order_date",
        "entity": [],
        "calendar": {"type": "iso_week"},
        "max_lag": 1
      }]
    }"#;
    for req in [
        coverage_omitted,
        coverage_empty,
        freshness_omitted,
        freshness_empty,
    ] {
        let doc = business_checks_json(req).expect("accepted").report;
        assert_eq!(doc.checks.len(), 1);
        validate_readonly_query(&doc.checks[0].sql).unwrap();
    }

    // Continuity accepts omitted entity (single series), empty entity, and explicit entity columns.
    for entity_field in ["", r#", "entity": []"#, r#", "entity": ["store_id"]"#] {
        let req = format!(
            r#"{{"request": "kumosql/business-checks-request/v1", "checks": [{{
              "id": "cont", "check": "period_calendar", "rule": "continuity",
              "table": "proj.ds.orders", "period": "order_date",
              "calendar": {{"type": "iso_week"}}{entity_field}}}]}}"#
        );
        assert!(business_checks_json(&req).is_ok(), "{req}");
    }

    // Non-empty entity on coverage/freshness and explicit null entity are still refused.
    for bad in [
        r#"{"request": "kumosql/business-checks-request/v1", "checks": [{
          "id": "bad_cov", "check": "period_calendar", "rule": "coverage",
          "table": "proj.ds.orders", "period": "order_date", "entity": ["store_id"],
          "calendar": {"type": "iso_week"}, "from": "2026-01-01", "to": "2026-01-31"}]}"#,
        r#"{"request": "kumosql/business-checks-request/v1", "checks": [{
          "id": "bad_fresh", "check": "period_calendar", "rule": "freshness",
          "table": "proj.ds.orders", "period": "order_date", "entity": ["store_id"],
          "calendar": {"type": "iso_week"}, "max_lag": 1}]}"#,
        r#"{"request": "kumosql/business-checks-request/v1", "checks": [{
          "id": "null_entity", "check": "period_calendar", "rule": "freshness",
          "table": "proj.ds.orders", "period": "order_date", "entity": null,
          "calendar": {"type": "iso_week"}, "max_lag": 1}]}"#,
    ] {
        assert!(business_checks_json(bad).is_err(), "{bad}");
    }
}

#[test]
fn ids_that_give_one_assertion_name_are_refused() {
    let request = BusinessChecksRequest {
        checks: vec![
            NamedCheck::new(
                "a b",
                PeriodCalendar::freshness(SALES, "sales_date", iso(), 1),
            ),
            NamedCheck::new(
                "a_b",
                PeriodCalendar::freshness(SALES, "sales_date", iso(), 2),
            ),
        ],
    };
    let err = generate_business_checks(&request).unwrap_err().to_string();
    assert!(err.contains("assertion name"), "{err}");
}

#[test]
fn the_request_schema_and_the_output_schema_name_the_new_kinds() {
    for schema in [
        kumosql_api::BUSINESS_CHECKS_REQUEST_SCHEMA,
        include_str!("../../schemas/v1/business-checks.schema.json"),
    ] {
        assert!(schema.contains("period_calendar") && schema.contains("calendar_integrity"));
    }
    assert!(kumosql_api::BUSINESS_CHECK_KINDS.contains(&"period_calendar"));
}

#[test]
fn the_documented_example_request_generates_every_check() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/calendar-checks-request.json");
    let text = std::fs::read_to_string(path).unwrap();
    let doc = business_checks_json(&text)
        .expect("the example is valid")
        .report;
    assert_eq!(doc.checks.len(), 5);
    for check in &doc.checks {
        validate_readonly_query(&check.sql).unwrap();
        assert!(check.assertion.is_some(), "{}", check.id);
    }
}
