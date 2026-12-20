use kumosql_duckdb::{sanitize_reason, translate_sql, SqlxBindings};
use kumosql_sql::sqlx::RefTarget;

fn bindings() -> SqlxBindings {
    let mut bindings = SqlxBindings::default();
    bindings.relations.insert(
        RefTarget {
            schema: None,
            name: "orders".into(),
            ..Default::default()
        },
        "analytics.orders".into(),
    );
    bindings
}

#[test]
fn timezone_current_functions_translate_via_translate_sql_and_sqlx() {
    assert_eq!(
        translate_sql("SELECT CURRENT_DATE('America/New_York')").unwrap(),
        "SELECT CAST((current_timestamp AT TIME ZONE 'America/New_York') AS DATE)"
    );
    assert_eq!(
        translate_sql("SELECT CURRENT_DATETIME('UTC')").unwrap(),
        "SELECT CAST((current_timestamp AT TIME ZONE 'UTC') AS TIMESTAMP)"
    );
    let sqlx = "config { type: 'view' }\nSELECT CURRENT_DATE('UTC') AS today FROM ${ref('orders')}";
    assert_eq!(
        bindings().translate(sqlx).unwrap(),
        "SELECT CAST((current_timestamp AT TIME ZONE 'UTC') AS DATE) AS \"today\" FROM \"analytics\".\"orders\""
    );
    let non_literal =
        translate_sql("config { type: 'view' }\nSELECT CURRENT_DATE(tz) FROM events").unwrap_err();
    assert!(
        non_literal.contains("non-literal time zone"),
        "{non_literal}"
    );
    let bad_arity =
        translate_sql("config { type: 'view' }\nSELECT CURRENT_DATETIME('UTC', 'x')").unwrap_err();
    assert!(bad_arity.contains("2 arguments"), "{bad_arity}");
}

#[test]
fn array_subscripts_and_unnest_translate_through_public_api() {
    assert_eq!(
        translate_sql(
            "SELECT items[SAFE_OFFSET(0)] AS a, items[SAFE_ORDINAL(1)] AS b FROM proj.ds.orders"
        )
        .unwrap(),
        "SELECT CASE WHEN 0 < 0 THEN NULL ELSE list_extract(\"items\", 0 + 1) END AS \"a\", CASE WHEN 1 < 1 THEN NULL ELSE list_extract(\"items\", 1) END AS \"b\" FROM \"proj\".\"ds\".\"orders\""
    );
    assert_eq!(
        translate_sql("SELECT items[OFFSET(0)], items[ORDINAL(1)], items[2] FROM orders").unwrap(),
        "SELECT CASE WHEN \"items\" IS NULL OR 0 IS NULL THEN NULL WHEN 0 < 0 OR 0 >= len(\"items\") THEN error('array subscript out of bounds') ELSE list_extract(\"items\", 0 + 1) END, CASE WHEN \"items\" IS NULL OR 1 IS NULL THEN NULL WHEN 1 < 1 OR 1 > len(\"items\") THEN error('array subscript out of bounds') ELSE list_extract(\"items\", 1) END, CASE WHEN \"items\" IS NULL OR 2 IS NULL THEN NULL WHEN 2 < 0 OR 2 >= len(\"items\") THEN error('array subscript out of bounds') ELSE list_extract(\"items\", 2 + 1) END FROM \"orders\""
    );
    assert_eq!(
        translate_sql(
            "SELECT o.id, item FROM orders AS o, UNNEST(o.items) AS item"
        )
        .unwrap(),
        "SELECT \"o\".\"id\", \"item\" FROM \"orders\" AS \"o\", UNNEST(\"o\".\"items\") AS \"kumo_unnest_item\"(\"item\")"
    );
    assert_eq!(
        translate_sql(
            "SELECT o.id, item FROM orders AS o LEFT JOIN UNNEST(o.items) AS item"
        )
        .unwrap(),
        "SELECT \"o\".\"id\", \"item\" FROM \"orders\" AS \"o\" LEFT JOIN UNNEST(\"o\".\"items\") AS \"kumo_unnest_item\"(\"item\") ON TRUE"
    );
    let sqlx = "config { type: 'view' }\nSELECT item FROM ${ref('orders')} AS o CROSS JOIN UNNEST(o.items) AS item";
    assert_eq!(
        bindings().translate(sqlx).unwrap(),
        "SELECT \"item\" FROM \"analytics\".\"orders\" AS \"o\" CROSS JOIN UNNEST(\"o\".\"items\") AS \"kumo_unnest_item\"(\"item\")"
    );
    for (sql, expected) in [
        (
            "config { type: 'view' }\nSELECT * FROM orders, UNNEST(items) AS item WITH OFFSET AS pos",
            "WITH OFFSET",
        ),
        (
            "config { type: 'view' }\nSELECT * FROM orders, UNNEST(items)",
            "UNNEST without an alias",
        ),
        (
            "config { type: 'view' }\nSELECT payload['key'] FROM events",
            "non-integer index",
        ),
    ] {
        let err = translate_sql(sql).expect_err(sql);
        assert!(err.contains(expected), "{sql}: {err}");
    }
}

#[test]
fn datetime_timestamp_arithmetic_diff_and_left_translate_through_public_api() {
    assert_eq!(
        translate_sql(
            "SELECT DATETIME_SUB(created_at, INTERVAL 2 HOUR), DATETIME_ADD(created_at, INTERVAL 15 MINUTE), TIMESTAMP_SUB(event_ts, INTERVAL 30 SECOND) FROM events"
        )
        .unwrap(),
        "SELECT CAST((CAST(\"created_at\" AS TIMESTAMP) - to_hours(CAST(2 AS BIGINT))) AS TIMESTAMP), CAST((CAST(\"created_at\" AS TIMESTAMP) + to_minutes(CAST(15 AS BIGINT))) AS TIMESTAMP), CAST((CAST(\"event_ts\" AS TIMESTAMPTZ) - to_seconds(CAST(30 AS BIGINT))) AS TIMESTAMPTZ) FROM \"events\""
    );
    assert_eq!(
        translate_sql("SELECT DATETIME_DIFF(ended_at, started_at, HOUR), LEFT(code, 4), LEFT(code, n) FROM events").unwrap(),
        "SELECT date_diff('hour', CAST(\"started_at\" AS TIMESTAMP), CAST(\"ended_at\" AS TIMESTAMP)), left(\"code\", 4), left(\"code\", CASE WHEN \"n\" < 0 THEN error('LEFT length cannot be negative') ELSE \"n\" END) FROM \"events\""
    );
    for (sql, expected) in [
        (
            "config { type: 'view' }\nSELECT DATE_SUB(d, INTERVAL 1 HOUR) FROM events",
            "DATE_SUB by HOUR",
        ),
        (
            "config { type: 'view' }\nSELECT TIMESTAMP_ADD(ts, INTERVAL 1 MONTH) FROM events",
            "TIMESTAMP_ADD by MONTH",
        ),
        (
            "config { type: 'view' }\nSELECT DATETIME_DIFF(a, b, WEEK) FROM events",
            "DATETIME_DIFF by WEEK",
        ),
        (
            "config { type: 'view' }\nSELECT LEFT(code, 1, 2) FROM events",
            "LEFT with 3 arguments",
        ),
    ] {
        let err = translate_sql(sql).expect_err(sql);
        assert!(err.contains(expected), "{sql}: {err}");
    }
    for builtin in [
        "the function DATETIME_DIFF",
        "the function DATETIME_SUB",
        "the function TIMESTAMP_ADD",
        "the function LEFT",
    ] {
        assert_eq!(sanitize_reason(builtin), builtin);
    }
}
