//! Malloy constructs the serving compiler reads: keyed (symmetric) aggregates over fanned-out
//! joins, `pick` without `else`, `?` with partial comparisons, `now` and temporal filter literals.
//! Each compiled run is pinned as SQL and, where the result is checkable, run on the reference
//! evaluator (`kumosql-eval`) against hand-computed answers.

use kumosql_analysis::malloy_serving::*;
use kumosql_eval::{Database, EvalOptions, Table, Value};
use kumosql_pipeline::{SchemaField, SchemaFile};

const MODEL: &str = r#"
source: customers is bigquery.table('proj.raw.customers') extend {
  primary_key: id
  measure: credit_total is credit.sum()
}
source: lines is bigquery.table('proj.raw.lines') extend {
  primary_key: id
}
source: regions is bigquery.table('proj.raw.regions') extend {
  primary_key: id
}
source: orders is bigquery.table('proj.raw.orders') extend {
  primary_key: id
  join_one: customers with customer_id
  join_many: lines on id = lines.order_id
  measure: revenue is amount.sum()
  measure: order_count is count()
}
source: orders_by_region is bigquery.table('proj.raw.orders') extend {
  primary_key: id
  join_cross: regions
  measure: revenue is amount.sum()
}
source: keyless is bigquery.table('proj.raw.orders') extend {
  join_many: lines on id = lines.order_id
}
source: events is bigquery.table('proj.raw.events') extend {
  primary_key: id
}
"#;

fn field(name: &str, ty: &str) -> SchemaField {
    SchemaField {
        name: name.into(),
        field_type: Some(ty.into()),
        mode: None,
        fields: Vec::new(),
        default: None,
    }
}

const TABLES: [(&str, &[(&str, &str)]); 5] = [
    (
        "proj.raw.customers",
        &[("id", "INT64"), ("tier", "STRING"), ("credit", "INT64")],
    ),
    (
        "proj.raw.orders",
        &[
            ("id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
            ("status", "STRING"),
        ],
    ),
    (
        "proj.raw.lines",
        &[
            ("id", "INT64"),
            ("order_id", "INT64"),
            ("qty", "INT64"),
            ("price", "FLOAT64"),
        ],
    ),
    ("proj.raw.regions", &[("id", "INT64"), ("name", "STRING")]),
    (
        "proj.raw.events",
        &[
            ("id", "INT64"),
            ("created_at", "TIMESTAMP"),
            ("day", "DATE"),
            ("label", "STRING"),
        ],
    ),
];

fn schema() -> SchemaFile {
    SchemaFile::from_tables(TABLES.iter().map(|(t, cols)| {
        (
            t.to_string(),
            cols.iter().map(|(c, ty)| field(c, ty)).collect::<Vec<_>>(),
        )
    }))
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
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    r.runs[0].reason.clone().unwrap_or_default()
}

fn i(v: i64) -> Value {
    Value::Int64(v)
}
fn s(v: &str) -> Value {
    Value::String(v.into())
}

/// 2024-03-14 12:00:00 UTC, a Thursday.
const NOW: i64 = 1_710_417_600_000_000;

fn database() -> Database {
    let ts = |text: &str| {
        let t = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
        Value::Timestamp(t.and_utc().timestamp_micros())
    };
    let d = |text: &str| Value::Date(chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap());
    let rows: [Vec<Vec<Value>>; 5] = [
        vec![
            vec![i(1), s("gold"), i(500)],
            vec![i(2), s("silver"), i(300)],
        ],
        vec![
            vec![i(10), i(1), i(100), s("new")],
            vec![i(11), i(1), i(50), s("paid")],
            vec![i(12), i(2), i(70), s("paid")],
            vec![i(13), i(2), Value::Null, s("void")],
        ],
        vec![
            vec![i(100), i(10), i(1), Value::Float64(1.5)],
            vec![i(101), i(10), i(2), Value::Float64(2.5)],
            vec![i(102), i(10), i(3), Value::Float64(1.0)],
            vec![i(103), i(11), i(4), Value::Float64(4.0)],
            vec![i(104), i(12), i(5), Value::Float64(0.5)],
            vec![i(105), i(12), i(6), Value::Float64(2.0)],
        ],
        vec![vec![i(1), s("north")], vec![i(2), s("south")]],
        vec![
            // today
            vec![i(1), ts("2024-03-14 08:00:00"), d("2024-03-14"), s("a")],
            // yesterday
            vec![i(2), ts("2024-03-13 23:59:59"), d("2024-03-13"), s("b")],
            // 7 days before today: inside `last 7 days`
            vec![i(3), ts("2024-03-07 00:00:00"), d("2024-03-07"), s("c")],
            // 8 days before today
            vec![i(4), ts("2024-03-06 23:00:00"), d("2024-03-06"), s("d")],
            // last month
            vec![i(5), ts("2024-02-29 10:00:00"), d("2024-02-29"), s("e")],
            // last year
            vec![i(6), ts("2023-12-31 23:00:00"), d("2023-12-31"), s("f")],
            vec![i(7), Value::Null, Value::Null, s("g")],
        ],
    ];
    let mut db = Database::new();
    for ((name, cols), rows) in TABLES.iter().zip(rows) {
        db.add(name, Table::with_types(cols, rows).unwrap());
    }
    db
}

/// Run `sql` on the fixture with the clock at [`NOW`]; rows sorted for comparison.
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

// ------------------------------------------------------------------- keyed (symmetric) aggregates

#[test]
fn join_many_fan_out_counts_each_order_once() {
    let sql = sql_of(
        "run: orders -> { group_by: customers.tier; aggregate: revenue, order_count, qty is lines.qty.sum(), line_count is lines.count(), avg_amount is amount.avg(), top is lines.qty.max() order_by: tier }",
    );
    // the orders' rows repeat per line: keyed on the primary key
    assert!(
        sql.contains("COALESCE(CAST(SUM(DISTINCT CAST(FARM_FINGERPRINT(CAST(base.id AS STRING)) AS BIGNUMERIC) * BIGNUMERIC '0.0000000000000000001' + CAST(COALESCE(base.amount, 0) AS BIGNUMERIC)) - SUM(DISTINCT CAST(FARM_FINGERPRINT(CAST(base.id AS STRING)) AS BIGNUMERIC) * BIGNUMERIC '0.0000000000000000001') AS INT64), 0) AS revenue"),
        "{sql}"
    );
    assert!(
        sql.contains("COUNT(DISTINCT base.id) AS order_count"),
        "{sql}"
    );
    // the lines are the leaf of the only fan-out: each appears once, plain aggregates are right
    assert!(sql.contains("COALESCE(SUM(lines.qty), 0) AS qty"), "{sql}");
    assert!(sql.contains("COUNT(lines.id) AS line_count"), "{sql}");
    assert!(sql.contains("MAX(lines.qty) AS top"), "{sql}");
    assert!(sql.contains("/ NULLIF(COUNT(DISTINCT CASE WHEN base.amount IS NOT NULL THEN base.id END), 0) AS FLOAT64) AS avg_amount"), "{sql}");
    assert!(sql.contains("LEFT JOIN `proj.raw.lines` AS lines ON base.id = lines.order_id"));

    let rows = execute(&sql);
    assert_eq!(
        rows,
        vec![
            vec![
                s("gold"),
                i(150),
                i(2),
                i(10),
                i(4),
                Value::Float64(75.0),
                i(4)
            ],
            vec![
                s("silver"),
                i(70),
                i(2),
                i(11),
                i(2),
                Value::Float64(70.0),
                i(6)
            ],
        ]
    );
    let r = compile("run: orders -> { aggregate: revenue }");
    assert!(
        !r.assumptions.iter().any(|a| a.contains("symmetric")),
        "{:?}",
        r.assumptions
    );
    let r = compile("run: orders -> { group_by: lines.qty; aggregate: revenue }");
    assert!(r
        .assumptions
        .iter()
        .any(|a| a.contains("keyed (symmetric)")));
    assert!(r
        .assumptions
        .iter()
        .any(|a| a.contains("join_many `lines`")));
}

#[test]
fn a_join_one_grain_counts_each_joined_row_once() {
    let sql = sql_of(
        "run: orders -> { aggregate: credit is customers.credit.sum(), credit_measure is customers.credit_total, n is count(), weighted is source.sum(customers.credit) }",
    );
    assert!(
        sql.contains("CAST(FARM_FINGERPRINT(CAST(customers.id AS STRING))"),
        "{sql}"
    );
    // no fan-out: the source's own aggregates stay plain
    assert!(sql.contains("COUNT(*) AS n"), "{sql}");
    assert!(
        sql.contains("COALESCE(SUM(customers.credit), 0) AS weighted"),
        "{sql}"
    );
    // two customers (500 + 300) under four orders; weighted by order: 500*2 + 300*2
    assert_eq!(execute(&sql), vec![vec![i(800), i(800), i(4), i(1600)]]);
}

#[test]
fn filtered_keyed_aggregates_and_having() {
    let sql = sql_of(
        "run: orders -> { group_by: customers.tier; aggregate: paid is revenue { where: status = 'paid' }, paid_orders is count() { where: status = 'paid' }, big_lines is lines.count() { where: lines.qty > 2 } having: order_count > 1 order_by: tier }",
    );
    assert!(
        sql.contains(
            "COUNT(DISTINCT CASE WHEN base.status = 'paid' THEN base.id END) AS paid_orders"
        ),
        "{sql}"
    );
    assert!(sql.contains("HAVING COUNT(DISTINCT base.id) > 1"), "{sql}");
    assert_eq!(
        execute(&sql),
        vec![
            vec![s("gold"), i(50), i(1), i(2)],
            vec![s("silver"), i(70), i(1), i(2)],
        ]
    );
}

#[test]
fn join_cross_repeats_both_sides_and_is_keyed() {
    let sql = sql_of(
        "run: orders_by_region -> { group_by: regions.name; aggregate: revenue, n is count(), region_rows is regions.count() order_by: name }",
    );
    assert!(
        sql.contains("LEFT JOIN `proj.raw.regions` AS regions ON TRUE"),
        "{sql}"
    );
    assert!(
        sql.contains("COUNT(DISTINCT regions.id) AS region_rows"),
        "{sql}"
    );
    assert_eq!(
        execute(&sql),
        vec![
            vec![s("north"), i(220), i(4), i(1)],
            vec![s("south"), i(220), i(4), i(1)],
        ]
    );
    let all =
        sql_of("run: orders_by_region -> { aggregate: revenue, regions_seen is regions.count() }");
    assert_eq!(execute(&all), vec![vec![i(220), i(2)]]);
}

#[test]
fn fan_out_without_the_needed_key_or_locality_is_refused_precisely() {
    // the source has no primary_key to count its repeated rows once
    let r = reason_of("run: keyless -> { group_by: lines.qty; aggregate: n is count() }");
    assert!(
        r.contains("join_many `lines`") && r.contains("primary_key on keyless"),
        "{r}"
    );
    // the function form reads a join_many: Malloy's own error
    let r = reason_of("run: orders -> { aggregate: q is sum(lines.qty) }");
    assert!(
        r.contains("cannot compute `sum` across `join_many` relationship `lines`; use `lines.<field>.sum()`"),
        "{r}"
    );
    let r = reason_of("run: orders -> { aggregate: q is source.avg(lines.qty) }");
    assert!(r.contains("across `join_many` relationship `lines`"), "{r}");
    // an explicit grain whose row does not determine the value
    let r = reason_of("run: orders -> { aggregate: q is customers.sum(lines.qty) }");
    assert!(
        r.contains("`sum` at the grain of join `customers` reads join `lines`"),
        "{r}"
    );
    let r = reason_of("run: orders -> { aggregate: q is customers.sum(amount) }");
    assert!(r.contains("reads source orders"), "{r}");
    // distinct counts and min/max are the same at any grain
    let sql =
        sql_of("run: orders -> { aggregate: skus is count(lines.qty), top is max(lines.price) }");
    assert!(sql.contains("COUNT(DISTINCT lines.qty) AS skus"), "{sql}");
    // `with` on a join_many is rejected by Malloy
    let text = "source: bad is bigquery.table('proj.raw.orders') extend {\n  primary_key: id\n  join_many: lines with id\n}\nrun: bad -> { aggregate: n is lines.count() }";
    let report = check_serving(&ServingInput::new(
        "m.malloy",
        format!("{MODEL}\n{text}"),
        "t",
    ));
    let reason = report.runs[0].reason.clone().unwrap_or_default();
    assert!(
        reason.contains("`join_many: lines` is written with `with`"),
        "{reason}"
    );
}

// ------------------------------------------------------------------- pick, `?`, now

#[test]
fn pick_without_else_and_chained_picks() {
    let sql = sql_of(
        "run: orders -> { group_by: size is pick 'big' when amount > 80 pick 'mid' when amount > 60; aggregate: order_count order_by: size }",
    );
    assert!(
        sql.contains(
            "CASE WHEN base.amount > 80 THEN 'big' WHEN base.amount > 60 THEN 'mid' END AS size"
        ),
        "{sql}"
    );
    assert_eq!(
        execute(&sql),
        vec![
            vec![Value::Null, i(2)],
            vec![s("big"), i(1)],
            vec![s("mid"), i(1)]
        ]
    );
}

#[test]
fn applied_pick_keeps_the_value_without_else() {
    let sql = sql_of(
        "run: orders -> { group_by: state is status ? pick 'open' when 'new' pick when 'paid' | 'void'; aggregate: order_count order_by: state }",
    );
    assert!(
        sql.contains("CASE WHEN base.status = 'new' THEN 'open' WHEN base.status IN ('paid', 'void') THEN base.status ELSE base.status END AS state"),
        "{sql}"
    );
    let sql = sql_of(
        "run: orders -> { group_by: band is amount ? pick 'low' when < 60 pick 'high' when >= 60 & < 1000 else 'none'; aggregate: order_count order_by: band }",
    );
    assert!(
        sql.contains("CASE WHEN base.amount < 60 THEN 'low' WHEN (base.amount >= 60) AND (base.amount < 1000) THEN 'high' ELSE 'none' END AS band"),
        "{sql}"
    );
    assert_eq!(
        execute(&sql),
        vec![
            vec![s("high"), i(2)],
            vec![s("low"), i(1)],
            vec![s("none"), i(1)],
        ]
    );
}

#[test]
fn multi_line_applied_picks_in_a_source() {
    let source = "source: banded is bigquery.table('proj.raw.orders') extend {\n  dimension: band is amount ?\n    pick 'low' when < 60\n    pick 'high' when >= 60 &\n      < 1000\n    ELSE\n  measure: n is count()\n}\nrun: banded -> { group_by: band; aggregate: n order_by: band }";
    let sql = sql_of(&source.replace("ELSE", "else 'none'"));
    assert!(
        sql.contains("CASE WHEN base.amount < 60 THEN 'low' WHEN (base.amount >= 60) AND (base.amount < 1000) THEN 'high' ELSE 'none' END AS band"),
        "{sql}"
    );
    // without `else`, unmatched amounts would be kept beside picked strings
    let reason = reason_of(&source.replace("    ELSE\n", ""));
    assert!(
        reason.contains("keeps unmatched INT64 values, but picks STRING values; add `else`"),
        "{reason}"
    );
}

#[test]
fn apply_with_alternations_partials_ranges_and_patterns() {
    let sql = sql_of(
        "run: orders -> { where: status ? 'new' | 'paid', amount ? > 60 & < 120 | null aggregate: order_count, mid is count() { where: amount ? 50 to 100 }, n_like is count() { where: status ? ~ 'p%' | != 'new' } }",
    );
    assert!(sql.contains("base.status IN ('new', 'paid')"), "{sql}");
    assert!(
        sql.contains("((base.amount > 60) AND (base.amount < 120)) OR (base.amount IS NULL)"),
        "{sql}"
    );
    assert!(
        sql.contains("CASE WHEN (base.amount >= 50) AND (base.amount < 100) THEN 1 END"),
        "{sql}"
    );
    assert!(
        sql.contains("(base.status LIKE 'p%') OR (COALESCE(base.status != 'new', TRUE))"),
        "{sql}"
    );
    // orders 10 (new, 100) and 12 (paid, 70) pass; 11 (paid, 50) fails the amount
    assert_eq!(execute(&sql), vec![vec![i(2), i(1), i(1)]]);
}

#[test]
fn now_and_its_casts() {
    let sql = sql_of(
        "run: events -> { group_by: label; aggregate: recent is count() { where: created_at > now }, today_rows is count() { where: day = now::date }, at is max(now) order_by: label }",
    );
    assert!(
        sql.contains("base.created_at > CURRENT_TIMESTAMP()"),
        "{sql}"
    );
    assert!(
        sql.contains("base.day = CAST(CURRENT_TIMESTAMP() AS DATE)"),
        "{sql}"
    );
    let r = compile("run: events -> { group_by: d is now::date; aggregate: n is count() }");
    assert_eq!(
        r.runs[0].output_columns[0].column_type.as_deref(),
        Some("DATE")
    );
    assert!(r
        .assumptions
        .iter()
        .any(|a| a.contains("CURRENT_TIMESTAMP()")));
    let tz = sql_of("run: events -> { timezone: 'America/Chicago' group_by: d is now::date; aggregate: n is count() }");
    assert!(
        tz.contains("DATE(CURRENT_TIMESTAMP(), 'America/Chicago') AS d"),
        "{tz}"
    );
    let rows = execute(&sql);
    assert_eq!(rows[0][2], i(1), "{rows:?}");
}

// ------------------------------------------------------------------- temporal filter literals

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

#[test]
fn temporal_filter_literals_on_timestamps_and_dates() {
    let (sql, n) = count_where("created_at ~ f'last 7 days'");
    assert!(
        sql.contains("(base.created_at >= TIMESTAMP(DATETIME_SUB(DATETIME_TRUNC(CURRENT_DATETIME(), DAY), INTERVAL 7 DAY))) AND (base.created_at < TIMESTAMP(DATETIME_TRUNC(CURRENT_DATETIME(), DAY)))"),
        "{sql}"
    );
    assert_eq!(n, 2, "yesterday and seven days ago, not today");
    let (sql, n) = count_where("day ~ f'last 7 days'");
    assert!(
        sql.contains("(base.day >= DATE_SUB(CURRENT_DATE(), INTERVAL 7 DAY)) AND (base.day < CURRENT_DATE())"),
        "{sql}"
    );
    assert_eq!(n, 2);
    for (filter, expected) in [
        ("created_at ~ f'today'", 1),
        ("day ~ f'yesterday'", 1),
        ("created_at ~ f'this month'", 4),
        ("day ~ f'last month'", 1),
        ("created_at ~ f'2024'", 5),
        ("day ~ f'2023-12'", 1),
        ("day ~ f'2024-Q1'", 5),
        ("created_at ~ f'before today'", 5),
        ("day ~ f'after yesterday'", 1),
        ("day ~ f'starting yesterday'", 2),
        ("day ~ f'through yesterday'", 5),
        ("created_at ~ f'not today'", 5),
        ("created_at ~ f'null'", 1),
        ("created_at ~ f'not null'", 6),
        ("day ~ f'2 days'", 2),
        ("day ~ f'8 days ago'", 1),
        ("day ~ f'2024-02-29 to 2024-03-13'", 3),
        ("day ~ f'2024-03-06 for 2 days'", 2),
        ("created_at ~ f'last week'", 2),
        ("day ~ f'wednesday'", 1),
        ("day ~ f'next monday'", 0),
        ("created_at ~ f'2024-03-13 23:59:59'", 1),
        ("created_at ~ f'yesterday or today'", 2),
        ("created_at ~ f'this year and not (today or yesterday)'", 3),
        ("created_at !~ f'today'", 6),
    ] {
        let (_, n) = count_where(filter);
        assert_eq!(n, expected, "{filter}");
    }
    // relative times read the clock: disclosed
    let r = compile("run: events -> { where: day ~ f'today' aggregate: n is count() }");
    assert!(r.assumptions.iter().any(|a| a.contains("current time")));
    let r = compile("run: events -> { where: day ~ f'2024' aggregate: n is count() }");
    assert!(!r.assumptions.iter().any(|a| a.contains("current time")));
}

#[test]
fn temporal_filter_literals_follow_the_query_timezone() {
    let sql = sql_of(
        "run: events -> { timezone: 'America/Chicago' where: created_at ~ f'today' aggregate: n is count() }",
    );
    assert!(
        sql.contains("base.created_at >= TIMESTAMP(DATETIME_TRUNC(CURRENT_DATETIME('America/Chicago'), DAY), 'America/Chicago')"),
        "{sql}"
    );
    let sql = sql_of(
        "run: events -> { timezone: 'America/Chicago' where: day ~ f'today' aggregate: n is count() }",
    );
    assert!(
        sql.contains("base.day >= CURRENT_DATE('America/Chicago')"),
        "{sql}"
    );
}

#[test]
fn unsupported_filter_literals_are_refused_precisely() {
    let r = reason_of("run: events -> { where: label ~ f'abc%' aggregate: n is count() }");
    assert!(r.contains("on a STRING value is not compiled"), "{r}");
    let r =
        reason_of("run: events -> { where: created_at ~ f'fortnight' aggregate: n is count() }");
    assert!(
        r.contains("a word this compiler does not read") && !r.contains("fortnight"),
        "{r}"
    );
    let r =
        reason_of("run: events -> { where: created_at ~ f'2024-02-30' aggregate: n is count() }");
    assert!(r.contains("time literal"), "{r}");
    let r = reason_of("run: events -> { where: created_at ? f'today' aggregate: n is count() }");
    assert!(r.contains("only compiled after `~`"), "{r}");
    // without a schema the value's type is unknown
    let text = format!(
        "{MODEL}\nrun: events -> {{ where: created_at ~ f'today' aggregate: n is count() }}"
    );
    let r = check_serving(&ServingInput::new("m.malloy", text, "t"));
    assert!(
        r.runs[0]
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("needs the matched value's type"),
        "{:?}",
        r.runs[0].reason
    );
}
