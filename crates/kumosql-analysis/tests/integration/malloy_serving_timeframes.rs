//! Malloy timeframes in `serve`: truncation (`x.month`), extraction (`month(x)`), offsets
//! (`x + 7 days`), interval measurement (`days(a to b)`), `? x.month` as a range and
//! `? a for N units`, on DATE and TIMESTAMP values, with and without a query timezone. Each form
//! is pinned as SQL and run on the reference evaluator (`kumosql-eval`) against hand-computed
//! answers.

use kumosql_analysis::malloy_serving::*;
use kumosql_eval::{Database, EvalOptions, Table, Value};
use kumosql_pipeline::{SchemaField, SchemaFile};

const MODEL: &str = r#"
source: events is bigquery.table('proj.raw.events') extend {
  primary_key: id
  dimension: event_month is event_date.month
  dimension: created_week is created_at.week
}
source: untyped is bigquery.table('proj.raw.untyped') extend {
  primary_key: id
}
"#;

const COLUMNS: &[(&str, &str)] = &[
    ("id", "INT64"),
    ("created_at", "TIMESTAMP"),
    ("ended_at", "TIMESTAMP"),
    ("event_date", "DATE"),
    ("end_date", "DATE"),
    ("local_at", "DATETIME"),
    ("label", "STRING"),
    ("ratio", "FLOAT64"),
];

fn schema() -> SchemaFile {
    SchemaFile::from_tables([(
        "proj.raw.events".to_string(),
        COLUMNS
            .iter()
            .map(|(c, ty)| SchemaField {
                name: c.to_string(),
                field_type: Some(ty.to_string()),
                mode: None,
                fields: Vec::new(),
                default: None,
            })
            .collect::<Vec<_>>(),
    )])
}

fn compile(runs: &str) -> ServingReport {
    let s = schema();
    let mut input = ServingInput::new("model.malloy", format!("{MODEL}\n{runs}"), "summary");
    input.schema = Some(&s);
    check_serving(&input)
}

fn sql_of(runs: &str) -> String {
    let r = compile(runs);
    let run = &r.runs[0];
    assert_eq!(run.status, RunStatus::Compiled, "{:?}", run.reason);
    run.compiled_sql.clone().unwrap()
}

fn reason_of(runs: &str) -> String {
    let r = compile(runs);
    assert_eq!(r.runs[0].status, RunStatus::Unknown, "{:?}", r.runs[0]);
    r.runs[0].reason.clone().unwrap_or_default()
}

/// 2024-03-14 12:00:00 UTC, a Thursday.
const NOW: i64 = 1_710_417_600_000_000;

fn ts(text: &str) -> Value {
    let t = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
    Value::Timestamp(t.and_utc().timestamp_micros())
}
fn d(text: &str) -> Value {
    Value::Date(chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap())
}
fn i(v: i64) -> Value {
    Value::Int64(v)
}
fn f(v: f64) -> Value {
    Value::Float64(v)
}

fn database() -> Database {
    let local = Value::Datetime(
        chrono::NaiveDateTime::parse_from_str("2024-03-14 08:30:15", "%Y-%m-%d %H:%M:%S").unwrap(),
    );
    let s = |v: &str| Value::String(v.into());
    let rows = vec![
        // a Thursday after the US switch to daylight time (2024-03-10)
        vec![
            i(1),
            ts("2024-03-14 08:30:15"),
            ts("2024-03-15 08:30:14"),
            d("2024-03-14"),
            d("2024-05-13"),
            local,
            s("a"),
            f(0.5),
        ],
        // 2024-02-29 18:30 in America/Chicago (UTC-6)
        vec![
            i(2),
            ts("2024-03-01 00:30:00"),
            ts("2024-03-01 02:00:00"),
            d("2024-02-29"),
            d("2024-03-31"),
            Value::Null,
            s("b"),
            f(1.0),
        ],
        // a Sunday
        vec![
            i(3),
            ts("2024-01-07 12:00:00"),
            ts("2024-01-06 12:00:00"),
            d("2024-01-07"),
            d("2024-01-01"),
            Value::Null,
            s("c"),
            f(1.0),
        ],
        // a Saturday (the date) and the Sunday after it (the time)
        vec![
            i(4),
            ts("2023-12-31 23:00:00"),
            ts("2024-01-01 00:00:00"),
            d("2023-12-30"),
            d("2024-12-30"),
            Value::Null,
            s("d"),
            f(1.0),
        ],
        vec![
            i(5),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            s("e"),
            f(1.0),
        ],
        // the day before the US switch to daylight time: 06:00 in America/Chicago
        vec![
            i(6),
            ts("2024-03-09 12:00:00"),
            ts("2024-03-10 12:00:00"),
            d("2024-03-09"),
            d("2024-03-10"),
            Value::Null,
            s("f"),
            f(1.0),
        ],
    ];
    let mut db = Database::new();
    db.add("proj.raw.events", Table::with_types(COLUMNS, rows).unwrap());
    db
}

/// Run `sql` with the clock at [`NOW`]; rows sorted for comparison.
fn execute(sql: &str) -> Vec<Vec<Value>> {
    let options = EvalOptions {
        now_micros: Some(NOW),
        ..EvalOptions::default()
    };
    let result =
        kumosql_eval::evaluate(sql, &database(), &options).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    let mut rows = result.rows;
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// The one row of a run filtered to one event.
fn one_row(run: &str) -> (String, Vec<Value>) {
    let sql = sql_of(run);
    let mut rows = execute(&sql);
    assert_eq!(rows.len(), 1, "{sql}");
    (sql, rows.remove(0))
}

fn count_where(filter: &str) -> (String, i64) {
    let sql = sql_of(&format!(
        "run: events -> {{ aggregate: n is count() {{ where: {filter} }} }}"
    ));
    let rows = execute(&sql);
    match rows[0][0] {
        Value::Int64(n) => (sql, n),
        ref other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------------------------- truncation

#[test]
fn timestamps_truncate_to_every_unit() {
    let (sql, row) = one_row(
        "run: events -> { where: id = 1 group_by: y is created_at.year, q is created_at.quarter, mo is created_at.month, w is created_at.week, dd is created_at.day, h is created_at.hour, mi is created_at.minute, s is created_at.second }",
    );
    for (unit, name) in [
        ("YEAR", "y"),
        ("QUARTER", "q"),
        ("MONTH", "mo"),
        ("WEEK", "w"),
        ("DAY", "dd"),
        ("HOUR", "h"),
        ("MINUTE", "mi"),
        ("SECOND", "s"),
    ] {
        assert!(
            sql.contains(&format!(
                "TIMESTAMP_TRUNC(base.created_at, {unit}) AS {name}"
            )),
            "{sql}"
        );
    }
    assert_eq!(
        row,
        vec![
            ts("2024-01-01 00:00:00"),
            ts("2024-01-01 00:00:00"),
            ts("2024-03-01 00:00:00"),
            // weeks start on Sunday
            ts("2024-03-10 00:00:00"),
            ts("2024-03-14 00:00:00"),
            ts("2024-03-14 08:00:00"),
            ts("2024-03-14 08:30:00"),
            ts("2024-03-14 08:30:15"),
        ]
    );
    let r = compile("run: events -> { group_by: mo is created_at.month; aggregate: n is count() }");
    assert_eq!(
        r.runs[0].output_columns[0].column_type.as_deref(),
        Some("TIMESTAMP")
    );
}

#[test]
fn dates_truncate_to_date_units_and_stay_dates() {
    let (sql, row) = one_row(
        "run: events -> { where: id = 4 group_by: y is event_date.year, q is event_date.quarter, mo is event_date.month, w is event_date.week, dd is event_date.day }",
    );
    assert!(
        sql.contains("DATE_TRUNC(base.event_date, WEEK) AS w"),
        "{sql}"
    );
    assert!(
        sql.contains("DATE_TRUNC(base.event_date, QUARTER) AS q"),
        "{sql}"
    );
    assert_eq!(
        row,
        vec![
            d("2023-01-01"),
            d("2023-10-01"),
            d("2023-12-01"),
            // 2023-12-30 is a Saturday: its week began on Sunday the 24th
            d("2023-12-24"),
            d("2023-12-30"),
        ]
    );
    // a Sunday is the start of its own week
    let (_, row) = one_row("run: events -> { where: id = 3 group_by: w is event_date.week }");
    assert_eq!(row, vec![d("2024-01-07")]);
    let r = compile("run: events -> { group_by: w is event_date.week; aggregate: n is count() }");
    assert_eq!(
        r.runs[0].output_columns[0].column_type.as_deref(),
        Some("DATE")
    );
}

#[test]
fn truncation_follows_the_query_timezone() {
    let (sql, row) = one_row(
        "run: events -> { timezone: 'America/Chicago' where: id = 2 group_by: mo is created_at.month, dd is created_at.day, w is created_week, dm is event_date.month }",
    );
    assert!(
        sql.contains("TIMESTAMP(DATETIME_TRUNC(DATETIME(base.created_at, 'America/Chicago'), MONTH), 'America/Chicago') AS mo"),
        "{sql}"
    );
    // a DATE has no timezone
    assert!(
        sql.contains("DATE_TRUNC(base.event_date, MONTH) AS dm"),
        "{sql}"
    );
    assert_eq!(
        row,
        vec![
            // 2024-03-01 00:30 UTC is still February in Chicago (UTC-6)
            ts("2024-02-01 06:00:00"),
            ts("2024-02-29 06:00:00"),
            // the Sunday before Thursday 2024-02-29, at midnight in Chicago
            ts("2024-02-25 06:00:00"),
            d("2024-02-01"),
        ]
    );
    // UTC is no timezone at all
    let sql = sql_of(
        "run: events -> { timezone: 'UTC' group_by: mo is created_at.month; aggregate: n is count() }",
    );
    assert!(
        sql.contains("TIMESTAMP_TRUNC(base.created_at, MONTH) AS mo"),
        "{sql}"
    );
}

#[test]
fn truncated_dimensions_and_unnamed_entries() {
    let sql = sql_of(
        "run: events -> { group_by: event_month, event_date.year, created_at.day; aggregate: n is count() }",
    );
    assert!(
        sql.contains("DATE_TRUNC(base.event_date, MONTH) AS event_month"),
        "{sql}"
    );
    // Malloy names `group_by: x.year` after the field
    assert!(
        sql.contains("DATE_TRUNC(base.event_date, YEAR) AS event_date"),
        "{sql}"
    );
    assert!(
        sql.contains("TIMESTAMP_TRUNC(base.created_at, DAY) AS created_at"),
        "{sql}"
    );
    let rows = execute(&sql_of(
        "run: events -> { group_by: event_month; aggregate: n is count() order_by: event_month }",
    ));
    assert_eq!(
        rows,
        vec![
            vec![d("2023-12-01"), i(1)],
            vec![d("2024-01-01"), i(1)],
            vec![d("2024-02-01"), i(1)],
            vec![d("2024-03-01"), i(2)],
            vec![Value::Null, i(1)],
        ]
    );
    // now, truncated
    let (sql, row) = one_row("run: events -> { where: id = 1 group_by: m is now.month }");
    assert!(
        sql.contains("TIMESTAMP_TRUNC(CURRENT_TIMESTAMP(), MONTH) AS m"),
        "{sql}"
    );
    assert_eq!(row, vec![ts("2024-03-01 00:00:00")]);
    // an expression truncates too
    let sql = sql_of(
        "run: events -> { group_by: m is (created_at + 20 days).month; aggregate: n is count() }",
    );
    assert!(
        sql.contains(
            "TIMESTAMP_TRUNC(TIMESTAMP_ADD(base.created_at, INTERVAL 20 DAY), MONTH) AS m"
        ),
        "{sql}"
    );
}

// ------------------------------------------------------------------------------- extraction

#[test]
fn extraction_on_timestamps_and_dates() {
    let (sql, row) = one_row(
        "run: events -> { where: id = 1 group_by: y is year(created_at), q is quarter(created_at), mo is month(created_at), w is week(created_at), dd is day(created_at), dw is day_of_week(created_at), dy is day_of_year(created_at), h is hour(created_at), mi is minute(created_at), s is second(created_at) }",
    );
    assert!(
        sql.contains("EXTRACT(DAYOFWEEK FROM base.created_at) AS dw"),
        "{sql}"
    );
    assert!(
        sql.contains("EXTRACT(DAYOFYEAR FROM base.created_at) AS dy"),
        "{sql}"
    );
    assert!(
        sql.contains("EXTRACT(WEEK FROM base.created_at) AS w"),
        "{sql}"
    );
    assert_eq!(
        row,
        vec![
            i(2024),
            i(1),
            i(3),
            // BigQuery's WEEK: weeks start on Sunday; 2024-01-07 begins week 1
            i(10),
            i(14),
            // Thursday; Sunday is 1
            i(5),
            i(74),
            i(8),
            i(30),
            i(15),
        ]
    );
    let (sql, row) = one_row(
        "run: events -> { where: id = 4 group_by: y is year(event_date), dw is day_of_week(event_date), w is weeks(event_date) }",
    );
    assert!(
        sql.contains("EXTRACT(YEAR FROM base.event_date) AS y"),
        "{sql}"
    );
    assert_eq!(row, vec![i(2023), i(7), i(52)]);
    let r = compile("run: events -> { group_by: y is year(event_date); aggregate: n is count() }");
    assert_eq!(
        r.runs[0].output_columns[0].column_type.as_deref(),
        Some("INT64")
    );
}

#[test]
fn extraction_follows_the_query_timezone() {
    let (sql, row) = one_row(
        "run: events -> { timezone: 'America/Chicago' where: id = 2 group_by: h is hour(created_at), dw is day_of_week(created_at), mo is month(created_at), dd is day(event_date) }",
    );
    assert!(
        sql.contains("EXTRACT(HOUR FROM DATETIME(base.created_at, 'America/Chicago')) AS h"),
        "{sql}"
    );
    assert!(
        sql.contains("EXTRACT(DAY FROM base.event_date) AS dd"),
        "{sql}"
    );
    // Thursday 2024-02-29 18:30 in Chicago
    assert_eq!(row, vec![i(18), i(5), i(2), i(29)]);
}

// ---------------------------------------------------------------------------------- offsets

#[test]
fn offsets_on_timestamps_and_dates() {
    let (sql, row) = one_row(
        "run: events -> { where: id = 1 group_by: a is created_at + 7 days, b is created_at - 1 month, c is created_at + 3 hours, e is created_at - 90 minutes, g is created_at + 2 quarters, h is event_date + 1 quarter, k is event_date - 2 weeks, m is event_date + 1 day }",
    );
    for pin in [
        "TIMESTAMP_ADD(base.created_at, INTERVAL 7 DAY) AS a",
        "TIMESTAMP(DATETIME_SUB(DATETIME(base.created_at), INTERVAL 1 MONTH)) AS b",
        "TIMESTAMP_ADD(base.created_at, INTERVAL 3 HOUR) AS c",
        "TIMESTAMP_SUB(base.created_at, INTERVAL 90 MINUTE) AS e",
        "TIMESTAMP(DATETIME_ADD(DATETIME(base.created_at), INTERVAL 2 QUARTER)) AS g",
        "DATE_ADD(base.event_date, INTERVAL 1 QUARTER) AS h",
        "DATE_SUB(base.event_date, INTERVAL 2 WEEK) AS k",
        "DATE_ADD(base.event_date, INTERVAL 1 DAY) AS m",
    ] {
        assert!(sql.contains(pin), "{pin}\n{sql}");
    }
    assert_eq!(
        row,
        vec![
            ts("2024-03-21 08:30:15"),
            ts("2024-02-14 08:30:15"),
            ts("2024-03-14 11:30:15"),
            ts("2024-03-14 07:00:15"),
            ts("2024-09-14 08:30:15"),
            d("2024-06-14"),
            d("2024-02-29"),
            d("2024-03-15"),
        ]
    );
    // a truncation then an offset is one computation
    let (sql, row) = one_row(
        "run: events -> { where: id = 1 group_by: next_month is created_at.month + 1 month, prior is event_date.month - 1 month }",
    );
    assert!(
        sql.contains("TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(DATETIME(base.created_at), MONTH), INTERVAL 1 MONTH)) AS next_month"),
        "{sql}"
    );
    assert!(
        sql.contains("DATE_SUB(DATE_TRUNC(base.event_date, MONTH), INTERVAL 1 MONTH) AS prior"),
        "{sql}"
    );
    assert_eq!(row, vec![ts("2024-04-01 00:00:00"), d("2024-02-01")]);
    // a whole-number expression counts too
    let sql = sql_of(
        "run: events -> { group_by: a is event_date + (id * 2) days; aggregate: n is count() }",
    );
    assert!(
        sql.contains("DATE_ADD(base.event_date, INTERVAL (base.id * 2) DAY) AS a"),
        "{sql}"
    );
}

#[test]
fn offsets_by_days_follow_the_query_timezone_and_hours_do_not() {
    // 2024-03-09 06:00 in Chicago; a day later is 06:00 on the 10th, after the switch to
    // daylight time: 23 hours later
    let (sql, row) = one_row(
        "run: events -> { timezone: 'America/Chicago' where: id = 6 group_by: a is created_at + 1 day, b is created_at + 24 hours, c is created_at.day + 3 hours }",
    );
    assert!(
        sql.contains("TIMESTAMP(DATETIME_ADD(DATETIME(base.created_at, 'America/Chicago'), INTERVAL 1 DAY), 'America/Chicago') AS a"),
        "{sql}"
    );
    assert!(
        sql.contains("TIMESTAMP_ADD(base.created_at, INTERVAL 24 HOUR) AS b"),
        "{sql}"
    );
    assert!(
        sql.contains("TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(DATETIME(base.created_at, 'America/Chicago'), DAY), INTERVAL 3 HOUR), 'America/Chicago') AS c"),
        "{sql}"
    );
    assert_eq!(
        row,
        vec![
            ts("2024-03-10 11:00:00"),
            ts("2024-03-10 12:00:00"),
            // 03:00 on the 9th in Chicago (UTC-6)
            ts("2024-03-09 09:00:00"),
        ]
    );
}

// ---------------------------------------------------------------------- interval measurement

#[test]
fn measuring_intervals() {
    let (sql, row) = one_row(
        "run: events -> { where: id = 1 group_by: dd is days(created_at to ended_at), h is hours(created_at to ended_at), mi is minutes(created_at to ended_at), s is seconds(created_at to ended_at), back is hours(ended_at to created_at), span is days(event_date to end_date), mo is months(event_date to end_date), mo_back is months(end_date to event_date), w is weeks(event_date to end_date) }",
    );
    assert!(
        sql.contains("FLOOR(TIMESTAMP_DIFF(base.ended_at, base.created_at, HOUR) / 24.0) AS dd"),
        "{sql}"
    );
    assert!(
        sql.contains("FLOOR(TIMESTAMP_DIFF(TIMESTAMP(base.end_date), TIMESTAMP(base.event_date), HOUR) / 24.0) AS span"),
        "{sql}"
    );
    assert!(
        sql.contains("DATE_DIFF(GREATEST(base.event_date, base.end_date), LEAST(base.event_date, base.end_date), MONTH)"),
        "{sql}"
    );
    assert_eq!(
        row,
        vec![
            // one second short of a day
            f(0.0),
            f(23.0),
            f(1439.0),
            f(86399.0),
            // rounded down
            f(-24.0),
            f(60.0),
            // 2024-03-14 to 2024-05-13: one whole month (the second ends on the 14th)
            i(1),
            i(-1),
            i(8),
        ]
    );
    let r = compile("run: events -> { group_by: mo is months(event_date to end_date), dd is days(created_at to ended_at); aggregate: n is count() }");
    let types: Vec<_> = r.runs[0]
        .output_columns
        .iter()
        .map(|c| c.column_type.clone())
        .collect();
    assert_eq!(
        types,
        vec![
            Some("INT64".into()),
            Some("FLOAT64".into()),
            Some("INT64".into())
        ]
    );
    // a NULL end measures NULL
    let (_, row) = one_row("run: events -> { where: id = 5 group_by: mo is months(event_date to end_date), dd is days(created_at to ended_at) }");
    assert_eq!(row, vec![Value::Null, Value::Null]);
    // from a truncation, and to now
    let (_, row) = one_row(
        "run: events -> { where: id = 1 group_by: dd is days(created_at.month to ended_at) }",
    );
    assert_eq!(row, vec![f(14.0)]);
    let sql = sql_of(
        "run: events -> { group_by: dd is days(created_at.month to now); aggregate: n is count() }",
    );
    assert!(
        sql.contains("FLOOR(TIMESTAMP_DIFF(CURRENT_TIMESTAMP(), TIMESTAMP_TRUNC(base.created_at, MONTH), HOUR) / 24.0) AS dd"),
        "{sql}"
    );
}

// ------------------------------------------------------------------------- ranges with `?`

#[test]
fn a_truncated_time_alone_after_apply_is_a_range() {
    let (sql, n) = count_where("created_at ? now.month");
    assert!(
        sql.contains("(base.created_at >= TIMESTAMP_TRUNC(CURRENT_TIMESTAMP(), MONTH)) AND (base.created_at < TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(DATETIME(CURRENT_TIMESTAMP()), MONTH), INTERVAL 1 MONTH)))"),
        "{sql}"
    );
    // ids 1, 2 and 6
    assert_eq!(n, 3);
    let (sql, n) = count_where("event_date ? @2024-03-01.month");
    assert!(
        sql.contains("(base.event_date >= DATE_TRUNC(DATE '2024-03-01', MONTH)) AND (base.event_date < DATE_ADD(DATE_TRUNC(DATE '2024-03-01', MONTH), INTERVAL 1 MONTH))"),
        "{sql}"
    );
    assert_eq!(n, 2);
    // a dimension that truncates is a range too
    let (_, n) = count_where("event_date ? event_month");
    assert_eq!(n, 5);
    // `=`, an explicit `? =` and alternations compare with the truncated value itself
    let (sql, n) = count_where("event_date = @2024-03-14.month");
    assert!(
        sql.contains("base.event_date = DATE_TRUNC(DATE '2024-03-14', MONTH)"),
        "{sql}"
    );
    assert_eq!(n, 0);
    let (_, n) = count_where("event_date ? = @2024-03-14.month");
    assert_eq!(n, 0);
    let (sql, n) = count_where("event_date ? @2024-02-14.month | @2024-01-14.week");
    assert!(
        sql.contains(
            " IN (DATE_TRUNC(DATE '2024-02-14', MONTH), DATE_TRUNC(DATE '2024-01-14', WEEK))"
        ),
        "{sql}"
    );
    assert_eq!(n, 0);
    // a plain value stays an equality
    let (sql, n) = count_where("event_date ? @2024-03-14");
    assert!(sql.contains("base.event_date = DATE '2024-03-14'"), "{sql}");
    assert_eq!(n, 1);
    // under a timezone the range is the month in that zone
    let sql = sql_of(
        "run: events -> { timezone: 'America/Chicago' where: created_at ? now.month aggregate: n is count() }",
    );
    assert!(
        sql.contains("base.created_at < TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(DATETIME(CURRENT_TIMESTAMP(), 'America/Chicago'), MONTH), INTERVAL 1 MONTH), 'America/Chicago')"),
        "{sql}"
    );
    assert_eq!(execute(&sql), vec![vec![i(2)]]);
}

#[test]
fn apply_for_a_duration() {
    let (sql, n) = count_where("event_date ? @2024-03-01 for 2 weeks");
    assert!(
        sql.contains("(base.event_date >= DATE '2024-03-01') AND (base.event_date < DATE_ADD(DATE '2024-03-01', INTERVAL 2 WEEK))"),
        "{sql}"
    );
    // ids 1 and 6
    assert_eq!(n, 2);
    let (_, n) = count_where("created_at ? @2024-03-01 00:00:00 for 10 days");
    // ids 2 and 6
    assert_eq!(n, 2);
    let (sql, n) = count_where("created_at ? now.day - 5 days for 4 days");
    assert!(sql.contains("INTERVAL 4 DAY"), "{sql}");
    // 2024-03-09 00:00 up to 2024-03-13: id 6
    assert_eq!(n, 1);
    let (_, n) = count_where("created_at ? now.week for 1 week | null");
    // id 1 (this week) and id 5 (null)
    assert_eq!(n, 2);
}

// ---------------------------------------------------------------------------------- refusals

#[test]
fn unsupported_timeframes_are_refused_precisely() {
    let cases = [
        // no column types without a schema entry
        (
            "run: untyped -> { group_by: m is created_at.month; aggregate: n is count() }",
            "time truncation (`.month`) needs the value's type (DATE or TIMESTAMP); pass `--schema`",
        ),
        (
            "run: untyped -> { group_by: y is year(created_at); aggregate: n is count() }",
            "`year()` needs the value's type",
        ),
        (
            "run: untyped -> { group_by: a is created_at + 1 day; aggregate: n is count() }",
            "a time offset (`+ N days`) needs the value's type",
        ),
        (
            "run: events -> { group_by: m is local_at.month; aggregate: n is count() }",
            "time truncation (`.month`) of a value of type DATETIME is not compiled",
        ),
        (
            "run: events -> { group_by: m is label.month; aggregate: n is count() }",
            "of a value of type STRING is not compiled",
        ),
        (
            "run: events -> { group_by: h is event_date.hour; aggregate: n is count() }",
            "Malloy truncates dates to day, week, month, quarter or year",
        ),
        (
            "run: events -> { group_by: h is hour(event_date); aggregate: n is count() }",
            "`hour()` of a DATE value: a date has no hour",
        ),
        (
            "run: events -> { group_by: h is event_date + 3 hours; aggregate: n is count() }",
            "Malloy offsets dates by days, weeks, months, quarters or years",
        ),
        (
            "run: events -> { group_by: h is created_at + 1.5 days; aggregate: n is count() }",
            "the count must be a whole number (INT64)",
        ),
        (
            "run: events -> { group_by: h is created_at + ratio days; aggregate: n is count() }",
            "the count must be a whole number (INT64)",
        ),
        (
            "run: events -> { group_by: h is 7 days; aggregate: n is count() }",
            "a duration (`N days`) is only compiled after `+` or `-`",
        ),
        (
            "run: events -> { group_by: h is created_at * 2 days; aggregate: n is count() }",
            "a duration (`N days`) is only compiled after `+` or `-`",
        ),
        (
            "run: events -> { group_by: m is months(created_at to ended_at); aggregate: n is count() }",
            "between TIMESTAMP values: Malloy measures weeks, months, quarters and years between DATE values only",
        ),
        (
            "run: events -> { group_by: m is days(event_date to created_at); aggregate: n is count() }",
            "between a DATE and a TIMESTAMP value is not compiled",
        ),
        (
            "run: events -> { group_by: m is day_of_week(event_date to end_date); aggregate: n is count() }",
            "`day_of_week()` of a range",
        ),
        (
            "run: events -> { group_by: m is year(event_date, end_date); aggregate: n is count() }",
            "`year()` takes one argument",
        ),
        (
            "run: events -> { where: event_date ? now.month aggregate: n is count() }",
            "a TIMESTAMP range applied to a DATE value is not compiled",
        ),
        (
            "run: events -> { where: created_at ? @2024-03-01 for 2 weeks aggregate: n is count() }",
            "a DATE range applied to a TIMESTAMP value is not compiled",
        ),
        (
            "run: events -> { where: created_at ? now for 2 aggregate: n is count() }",
            "`for` without a number and a unit",
        ),
        (
            "run: events -> { group_by: m is now.label; aggregate: n is count() }",
            "a `.` after an expression that is not a time truncation",
        ),
        (
            "run: events -> { group_by: (created_at + 1 day).month; aggregate: n is count() }",
            "an unnamed expression",
        ),
    ];
    for (run, expected) in cases {
        let reason = reason_of(run);
        assert!(reason.contains(expected), "{run}\n{reason}");
        // reasons never quote literals
        assert!(
            !reason.contains("1.5") && !reason.contains("2024"),
            "{reason}"
        );
    }
}

#[test]
fn a_quoted_unit_word_is_a_field_name() {
    let s = SchemaFile::from_tables([(
        "proj.raw.events".to_string(),
        vec![SchemaField {
            name: "period".into(),
            field_type: Some("RECORD".into()),
            mode: None,
            fields: vec![SchemaField {
                name: "month".into(),
                field_type: Some("INT64".into()),
                mode: None,
                fields: Vec::new(),
                default: None,
            }],
            default: None,
        }],
    )]);
    let mut input = ServingInput::new(
        "model.malloy",
        format!(
            "{MODEL}\nrun: events -> {{ group_by: m is period.`month`; aggregate: n is count() }}"
        ),
        "summary",
    );
    input.schema = Some(&s);
    let r = check_serving(&input);
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    assert!(r.runs[0]
        .compiled_sql
        .as_deref()
        .unwrap()
        .contains("base.period.month AS m"));
}
