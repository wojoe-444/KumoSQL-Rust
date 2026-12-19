use kumosql_types::signatures::{
    arithmetic, binary_numeric_accepts, builtin_names, call_type, concat, extract, is_aggregate,
    is_binary_numeric, is_unary_numeric, negate, strip_safe,
};
use kumosql_types::{function_return_type, is_builtin, ExprType, GType, LiteralKind};

use super::common;
use common::ty;

fn ret(name: &str, args: &[&str]) -> Option<String> {
    let args: Vec<Option<GType>> = args.iter().map(|a| Some(ty(a))).collect();
    function_return_type(name, &args).map(|t| t.to_sql_string())
}

#[test]
fn covers_more_than_two_hundred_builtins() {
    let names = builtin_names();
    assert!(names.len() > 200, "{}", names.len());
    for name in [
        "COUNT",
        "SUM",
        "AVG",
        "ARRAY_AGG",
        "STRING_AGG",
        "ROW_NUMBER",
        "LAG",
        "UPPER",
        "REGEXP_EXTRACT",
        "DATE_TRUNC",
        "TIMESTAMP_DIFF",
        "PARSE_DATE",
        "FORMAT_TIMESTAMP",
        "JSON_VALUE",
        "TO_JSON",
        "ST_GEOGPOINT",
        "NET.HOST",
        "MD5",
        "SHA256",
        "FARM_FINGERPRINT",
        "COALESCE",
        "IFNULL",
        "NULLIF",
        "IF",
        "CAST",
        "SAFE_CAST",
        "GENERATE_ARRAY",
        "ARRAY_LENGTH",
        "APPROX_QUANTILES",
        "HLL_COUNT.INIT",
        "KEYS.NEW_KEYSET",
        "AEAD.ENCRYPT",
        "RANGE",
        "EXTRACT",
    ] {
        assert!(names.contains(name), "{name}");
    }
    assert!(is_builtin("safe.upper"));
    assert!(is_builtin("Net.Host"));
    assert!(!is_builtin("my_udf"));
    assert_eq!(strip_safe("SAFE.Divide"), ("DIVIDE".to_string(), true));
    assert_eq!(strip_safe("`upper`"), ("UPPER".to_string(), false));
}

#[test]
fn aggregate_signatures() {
    assert_eq!(ret("COUNT", &["STRING"]).as_deref(), Some("INT64"));
    assert_eq!(ret("SUM", &["INT64"]).as_deref(), Some("INT64"));
    assert_eq!(ret("SUM", &["INT32"]).as_deref(), Some("INT64"));
    assert_eq!(ret("SUM", &["UINT32"]).as_deref(), Some("UINT64"));
    assert_eq!(ret("SUM", &["FLOAT64"]).as_deref(), Some("FLOAT64"));
    assert_eq!(ret("SUM", &["NUMERIC"]).as_deref(), Some("NUMERIC"));
    assert_eq!(ret("SUM", &["INTERVAL"]).as_deref(), Some("INTERVAL"));
    assert_eq!(ret("SUM", &["STRING"]), None);
    assert_eq!(ret("AVG", &["INT64"]).as_deref(), Some("FLOAT64"));
    assert_eq!(ret("AVG", &["BIGNUMERIC"]).as_deref(), Some("BIGNUMERIC"));
    assert_eq!(ret("MAX", &["TIMESTAMP"]).as_deref(), Some("TIMESTAMP"));
    assert_eq!(
        ret("ANY_VALUE", &["STRUCT<a INT64>"]).as_deref(),
        Some("STRUCT<a INT64>")
    );
    assert_eq!(ret("ARRAY_AGG", &["DATE"]).as_deref(), Some("ARRAY<DATE>"));
    assert_eq!(
        ret("ARRAY_AGG", &["ARRAY<INT64>"]),
        None,
        "arrays of arrays are not allowed"
    );
    assert_eq!(
        ret("STRING_AGG", &["STRING", "STRING"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(ret("STRING_AGG", &["BYTES"]).as_deref(), Some("BYTES"));
    assert_eq!(
        ret("APPROX_QUANTILES", &["FLOAT64", "INT64"]).as_deref(),
        Some("ARRAY<FLOAT64>")
    );
    assert_eq!(
        ret("APPROX_TOP_COUNT", &["STRING", "INT64"]).as_deref(),
        Some("ARRAY<STRUCT<value STRING, count INT64>>")
    );
    assert_eq!(
        ret("APPROX_TOP_SUM", &["STRING", "FLOAT64", "INT64"]).as_deref(),
        Some("ARRAY<STRUCT<value STRING, sum FLOAT64>>")
    );
    assert_eq!(
        ret("PERCENTILE_CONT", &["INT64", "FLOAT64"]).as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(
        ret("PERCENTILE_CONT", &["NUMERIC", "NUMERIC"]).as_deref(),
        Some("NUMERIC")
    );
    assert_eq!(ret("LOGICAL_AND", &["BOOL"]).as_deref(), Some("BOOL"));
    assert_eq!(ret("STDDEV", &["INT64"]).as_deref(), Some("FLOAT64"));
    assert!(is_aggregate("count") && is_aggregate("SAFE.SUM") && !is_aggregate("UPPER"));
}

#[test]
fn window_functions() {
    assert_eq!(ret("ROW_NUMBER", &[]).as_deref(), Some("INT64"));
    assert_eq!(ret("RANK", &[]).as_deref(), Some("INT64"));
    assert_eq!(ret("PERCENT_RANK", &[]).as_deref(), Some("FLOAT64"));
    assert_eq!(ret("LAG", &["DATE", "INT64"]).as_deref(), Some("DATE"));
    assert_eq!(ret("FIRST_VALUE", &["STRING"]).as_deref(), Some("STRING"));
    assert_eq!(ret("NTILE", &["INT64"]).as_deref(), Some("INT64"));
}

#[test]
fn string_and_bytes_functions() {
    assert_eq!(ret("UPPER", &["STRING"]).as_deref(), Some("STRING"));
    assert_eq!(ret("LOWER", &["BYTES"]).as_deref(), Some("BYTES"));
    assert_eq!(ret("UPPER", &["INT64"]), None);
    assert_eq!(
        ret("SUBSTR", &["STRING", "INT64", "INT64"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("SAFE.SUBSTR", &["STRING", "INT64"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("REGEXP_EXTRACT", &["STRING", "STRING"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("REGEXP_CONTAINS", &["STRING", "STRING"]).as_deref(),
        Some("BOOL")
    );
    assert_eq!(
        ret("SPLIT", &["STRING", "STRING"]).as_deref(),
        Some("ARRAY<STRING>")
    );
    assert_eq!(
        ret("SPLIT", &["BYTES", "BYTES"]).as_deref(),
        Some("ARRAY<BYTES>")
    );
    assert_eq!(ret("LENGTH", &["STRING"]).as_deref(), Some("INT64"));
    assert_eq!(
        ret("STARTS_WITH", &["STRING", "STRING"]).as_deref(),
        Some("BOOL")
    );
    assert_eq!(
        ret("FORMAT", &["STRING", "INT64"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(ret("TO_HEX", &["BYTES"]).as_deref(), Some("STRING"));
    assert_eq!(ret("FROM_BASE64", &["STRING"]).as_deref(), Some("BYTES"));
    assert_eq!(
        ret("CONCAT", &["STRING", "INT64"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(ret("CONCAT", &["BYTES", "BYTES"]).as_deref(), Some("BYTES"));
    assert_eq!(ret("CONCAT", &["BYTES", "STRING"]), None);
    let null_first = call_type(
        "REPEAT",
        &[ExprType::null_literal(), ExprType::of(GType::Int64)],
    );
    assert_eq!(null_first.ty, Some(GType::String));
}

#[test]
fn math_functions() {
    assert_eq!(ret("ABS", &["INT32"]).as_deref(), Some("INT32"));
    assert_eq!(ret("ROUND", &["NUMERIC"]).as_deref(), Some("NUMERIC"));
    assert_eq!(ret("ROUND", &["INT64"]).as_deref(), Some("FLOAT64"));
    assert_eq!(ret("SQRT", &["FLOAT64"]).as_deref(), Some("FLOAT64"));
    assert_eq!(ret("MOD", &["INT64", "INT64"]).as_deref(), Some("INT64"));
    assert_eq!(ret("MOD", &["FLOAT64", "INT64"]), None);
    assert_eq!(
        ret("DIV", &["NUMERIC", "INT64"]).as_deref(),
        Some("NUMERIC")
    );
    assert_eq!(ret("POW", &["INT64", "INT64"]).as_deref(), Some("FLOAT64"));
    assert_eq!(
        ret("POWER", &["NUMERIC", "NUMERIC"]).as_deref(),
        Some("NUMERIC")
    );
    assert_eq!(ret("LOG", &["FLOAT64"]).as_deref(), Some("FLOAT64"));
    assert_eq!(
        ret("SAFE_DIVIDE", &["INT64", "INT64"]).as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(
        ret("SAFE_ADD", &["INT64", "NUMERIC"]).as_deref(),
        Some("NUMERIC")
    );
    assert_eq!(
        ret("IEEE_DIVIDE", &["INT64", "INT64"]).as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(
        ret("GREATEST", &["INT64", "NUMERIC"]).as_deref(),
        Some("NUMERIC")
    );
    assert_eq!(
        ret("LEAST", &["STRING", "STRING"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(ret("RAND", &[]).as_deref(), Some("FLOAT64"));
    assert!(is_unary_numeric("ABS") && is_binary_numeric("MOD") && !is_binary_numeric("ABS"));
    assert!(binary_numeric_accepts("MOD", "INT64", "INT64"));
    assert!(!binary_numeric_accepts("MOD", "FLOAT64", "INT64"));
}

#[test]
fn date_and_time_functions() {
    assert_eq!(ret("CURRENT_DATE", &[]).as_deref(), Some("DATE"));
    assert_eq!(ret("CURRENT_TIMESTAMP", &[]).as_deref(), Some("TIMESTAMP"));
    assert_eq!(
        ret("DATE_ADD", &["DATE", "INTERVAL"]).as_deref(),
        Some("DATE")
    );
    assert_eq!(
        ret("DATE_ADD", &["DATETIME", "INTERVAL"]).as_deref(),
        Some("DATETIME")
    );
    assert_eq!(ret("DATE_ADD", &["TIMESTAMP", "INTERVAL"]), None);
    assert_eq!(
        ret("TIMESTAMP_ADD", &["TIMESTAMP", "INTERVAL"]).as_deref(),
        Some("TIMESTAMP")
    );
    assert_eq!(
        ret("DATE_TRUNC", &["TIMESTAMP"]).as_deref(),
        Some("TIMESTAMP")
    );
    assert_eq!(
        ret("DATETIME_TRUNC", &["DATETIME"]).as_deref(),
        Some("DATETIME")
    );
    assert_eq!(ret("TIME_TRUNC", &["TIME"]).as_deref(), Some("TIME"));
    assert_eq!(
        ret("DATE_DIFF", &["DATE", "DATE"]).as_deref(),
        Some("INT64")
    );
    assert_eq!(
        ret("TIMESTAMP_DIFF", &["TIMESTAMP", "TIMESTAMP"]).as_deref(),
        Some("INT64")
    );
    assert_eq!(
        ret("PARSE_DATE", &["STRING", "STRING"]).as_deref(),
        Some("DATE")
    );
    assert_eq!(
        ret("PARSE_TIMESTAMP", &["STRING", "STRING"]).as_deref(),
        Some("TIMESTAMP")
    );
    assert_eq!(
        ret("FORMAT_DATE", &["STRING", "DATE"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("FORMAT_TIMESTAMP", &["STRING", "TIMESTAMP"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("UNIX_SECONDS", &["TIMESTAMP"]).as_deref(),
        Some("INT64")
    );
    assert_eq!(
        ret("TIMESTAMP_SECONDS", &["INT64"]).as_deref(),
        Some("TIMESTAMP")
    );
    assert_eq!(ret("LAST_DAY", &["DATE"]).as_deref(), Some("DATE"));
    assert_eq!(
        ret("GENERATE_DATE_ARRAY", &["DATE", "DATE"]).as_deref(),
        Some("ARRAY<DATE>")
    );
    let lit = ExprType::literal(GType::String, LiteralKind::String);
    assert_eq!(
        call_type("TIMESTAMP_TRUNC", &[lit]).ty,
        Some(GType::Timestamp)
    );
    assert_eq!(
        extract("YEAR", &ExprType::of(GType::Date), false).ty,
        Some(GType::Int64)
    );
    assert_eq!(
        extract("DATE", &ExprType::of(GType::Timestamp), false).ty,
        Some(GType::Date)
    );
    assert_eq!(extract("DATE", &ExprType::of(GType::Date), false).ty, None);
    assert_eq!(
        extract("WEEK(MONDAY)", &ExprType::of(GType::Date), false).ty,
        Some(GType::Int64)
    );
    assert_eq!(
        extract("HOUR", &ExprType::of(GType::Datetime), true).ty,
        None,
        "AT TIME ZONE needs a TIMESTAMP"
    );
    assert_eq!(
        extract("DAY", &ExprType::of(GType::Interval), false).ty,
        Some(GType::Int64)
    );
}

#[test]
fn json_geography_hash_and_net_functions() {
    assert_eq!(
        ret("TO_JSON", &["STRUCT<a INT64>"]).as_deref(),
        Some("JSON")
    );
    assert_eq!(ret("PARSE_JSON", &["STRING"]).as_deref(), Some("JSON"));
    assert_eq!(
        ret("JSON_VALUE", &["JSON", "STRING"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("JSON_QUERY", &["JSON", "STRING"]).as_deref(),
        Some("JSON")
    );
    assert_eq!(
        ret("JSON_QUERY", &["STRING", "STRING"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("JSON_EXTRACT_ARRAY", &["JSON"]).as_deref(),
        Some("ARRAY<JSON>")
    );
    assert_eq!(
        ret("JSON_KEYS", &["JSON"]).as_deref(),
        Some("ARRAY<STRING>")
    );
    assert_eq!(
        ret("ST_GEOGPOINT", &["FLOAT64", "FLOAT64"]).as_deref(),
        Some("GEOGRAPHY")
    );
    assert_eq!(
        ret("ST_DISTANCE", &["GEOGRAPHY", "GEOGRAPHY"]).as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(
        ret("ST_CONTAINS", &["GEOGRAPHY", "GEOGRAPHY"]).as_deref(),
        Some("BOOL")
    );
    assert_eq!(
        ret("ST_EXTENT", &["GEOGRAPHY"]).as_deref(),
        Some("STRUCT<xmin FLOAT64, ymin FLOAT64, xmax FLOAT64, ymax FLOAT64>")
    );
    assert_eq!(ret("MD5", &["STRING"]).as_deref(), Some("BYTES"));
    assert_eq!(ret("SHA256", &["BYTES"]).as_deref(), Some("BYTES"));
    assert_eq!(
        ret("FARM_FINGERPRINT", &["STRING"]).as_deref(),
        Some("INT64")
    );
    assert_eq!(ret("NET.HOST", &["STRING"]).as_deref(), Some("STRING"));
    assert_eq!(
        ret("NET.IP_FROM_STRING", &["STRING"]).as_deref(),
        Some("BYTES")
    );
    assert_eq!(
        ret("SAFE.NET.IPV4_TO_INT64", &["BYTES"]).as_deref(),
        Some("INT64")
    );
    assert_eq!(ret("GENERATE_UUID", &[]).as_deref(), Some("STRING"));
    assert_eq!(
        ret("KLL_QUANTILES.EXTRACT_INT64", &["BYTES", "INT64"]).as_deref(),
        Some("ARRAY<INT64>")
    );
}

#[test]
fn array_and_conditional_functions() {
    assert_eq!(
        ret("ARRAY_LENGTH", &["ARRAY<STRING>"]).as_deref(),
        Some("INT64")
    );
    assert_eq!(
        ret("ARRAY_REVERSE", &["ARRAY<INT64>"]).as_deref(),
        Some("ARRAY<INT64>")
    );
    assert_eq!(
        ret("ARRAY_FIRST", &["ARRAY<STRING>"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("ARRAY_CONCAT", &["ARRAY<INT64>", "ARRAY<INT64>"]).as_deref(),
        Some("ARRAY<INT64>")
    );
    assert_eq!(
        ret("ARRAY_CONCAT", &["ARRAY<INT64>", "ARRAY<STRING>"]),
        None
    );
    assert_eq!(
        ret("ARRAY_TO_STRING", &["ARRAY<STRING>", "STRING"]).as_deref(),
        Some("STRING")
    );
    assert_eq!(
        ret("GENERATE_ARRAY", &["INT64", "INT64"]).as_deref(),
        Some("ARRAY<INT64>")
    );
    assert_eq!(ret("GENERATE_ARRAY", &["STRING", "STRING"]), None);
    assert_eq!(
        ret("RANGE", &["DATE", "DATE"]).as_deref(),
        Some("RANGE<DATE>")
    );
    assert_eq!(
        ret("RANGE_START", &["RANGE<DATE>"]).as_deref(),
        Some("DATE")
    );
    assert_eq!(
        ret("GENERATE_RANGE_ARRAY", &["RANGE<DATE>", "INTERVAL"]).as_deref(),
        Some("ARRAY<RANGE<DATE>>")
    );
    assert_eq!(
        ret("COALESCE", &["INT64", "FLOAT64"]).as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(ret("COALESCE", &["STRING", "INT64"]), None);
    assert_eq!(
        ret("IFNULL", &["DATE", "DATETIME"]).as_deref(),
        Some("DATETIME")
    );
    assert_eq!(
        ret("NULLIF", &["STRING", "STRING"]).as_deref(),
        Some("STRING")
    );
    let coalesce = call_type(
        "COALESCE",
        &[
            ExprType::of(GType::Numeric),
            ExprType::literal(GType::Int64, LiteralKind::Int),
        ],
    );
    assert_eq!(coalesce.ty, Some(GType::Numeric));
    let all_null = call_type(
        "COALESCE",
        &[ExprType::null_literal(), ExprType::null_literal()],
    );
    assert_eq!(all_null.ty, Some(GType::Int64));
    assert!(call_type("ERROR", &[ExprType::of(GType::String)]).is_null_literal());
    assert_eq!(ret("NO_SUCH_FUNCTION", &["INT64"]), None);
    assert_eq!(
        ret("CAST", &["INT64"]),
        None,
        "CAST is syntax, typed by the inference"
    );
}

#[test]
fn operators() {
    let col = |t: GType| ExprType::of(t);
    let int = ExprType::literal(GType::Int64, LiteralKind::Int);
    let float = ExprType::literal(GType::Float64, LiteralKind::Float);
    let s = ExprType::literal(GType::String, LiteralKind::String);
    assert_eq!(
        arithmetic("+", &col(GType::Int64), &col(GType::Float64)).ty,
        Some(GType::Float64)
    );
    assert_eq!(
        arithmetic("+", &col(GType::Int64), &int).ty,
        Some(GType::Int64)
    );
    assert_eq!(
        arithmetic("*", &col(GType::Numeric), &int).ty,
        Some(GType::Numeric)
    );
    assert_eq!(
        arithmetic("+", &col(GType::Int64), &float).ty,
        Some(GType::Float64)
    );
    assert_eq!(
        arithmetic("/", &col(GType::Int64), &col(GType::Int64)).ty,
        Some(GType::Float64)
    );
    assert_eq!(
        arithmetic("+", &col(GType::Date), &col(GType::Int64)).ty,
        Some(GType::Date)
    );
    assert_eq!(
        arithmetic("-", &col(GType::Date), &col(GType::Date)).ty,
        Some(GType::Interval)
    );
    assert_eq!(
        arithmetic("-", &col(GType::Timestamp), &col(GType::Timestamp)).ty,
        Some(GType::Interval)
    );
    assert_eq!(
        arithmetic("+", &col(GType::Timestamp), &col(GType::Interval)).ty,
        Some(GType::Timestamp)
    );
    assert_eq!(
        arithmetic("*", &col(GType::Interval), &col(GType::Int64)).ty,
        Some(GType::Interval)
    );
    assert_eq!(
        arithmetic("+", &col(GType::String), &col(GType::Int64)).ty,
        None
    );
    assert_eq!(arithmetic("+", &col(GType::Int64), &s).ty, None);
    assert_eq!(
        arithmetic("+", &col(GType::Uint64), &col(GType::Int64)).ty,
        None
    );
    assert_eq!(
        arithmetic("+", &ExprType::null_literal(), &col(GType::Int64)).ty,
        Some(GType::Int64)
    );
    assert_eq!(negate(&int), int);
    assert_eq!(negate(&col(GType::Numeric)).ty, Some(GType::Numeric));
    assert_eq!(negate(&col(GType::String)).ty, None);
    assert_eq!(
        concat(&[col(GType::String), col(GType::String)]).ty,
        Some(GType::String)
    );
    assert_eq!(
        concat(&[col(ty("ARRAY<INT64>")), col(ty("ARRAY<INT64>"))]).ty,
        Some(ty("ARRAY<INT64>"))
    );
}
