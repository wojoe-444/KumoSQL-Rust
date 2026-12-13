//! Fixture values: typed JSON in, evaluator values out, and comparison against hand-written
//! expectations. Nothing here runs SQL, so building a table never uses the engine under test.

use kumosql_eval::{EvalResult, EvalType, Table, Value};
use serde_json::Value as Json;

/// Relative tolerance for FLOAT64 comparisons against an independent expectation.
pub const FLOAT_TOLERANCE: f64 = 1e-9;

/// A typed JSON value as an evaluator value.
pub fn from_json(ty: &EvalType, json: &Json) -> Result<Value, String> {
    if json.is_null() {
        return Ok(Value::Null);
    }
    Ok(match ty {
        EvalType::Int64 => Value::Int64(
            json.as_i64()
                .ok_or_else(|| format!("{json} is not INT64"))?,
        ),
        EvalType::Float64 => Value::Float64(float(json)?),
        EvalType::Bool => Value::Bool(
            json.as_bool()
                .ok_or_else(|| format!("{json} is not BOOL"))?,
        ),
        EvalType::String => Value::String(
            json.as_str()
                .ok_or_else(|| format!("{json} is not STRING"))?
                .to_string(),
        ),
        EvalType::Array(element) => Value::Array(
            json.as_array()
                .ok_or_else(|| format!("{json} is not an ARRAY"))?
                .iter()
                .map(|v| from_json(element, v))
                .collect::<Result<_, _>>()?,
        ),
        EvalType::Struct(fields) => {
            let object = json
                .as_object()
                .ok_or_else(|| format!("{json} is not a STRUCT"))?;
            Value::Struct(
                fields
                    .iter()
                    .map(|(name, t)| {
                        let v = name
                            .as_ref()
                            .and_then(|n| object.get(n))
                            .unwrap_or(&Json::Null);
                        Ok((name.clone(), from_json(t, v)?))
                    })
                    .collect::<Result<_, String>>()?,
            )
        }
        other => return Err(format!("fixture values of type {other} are not supported")),
    })
}

fn float(json: &Json) -> Result<f64, String> {
    match json {
        Json::Number(n) => n.as_f64().ok_or_else(|| format!("{json} is not FLOAT64")),
        Json::String(s) => match s.as_str() {
            "NaN" => Ok(f64::NAN),
            "Infinity" => Ok(f64::INFINITY),
            "-Infinity" => Ok(f64::NEG_INFINITY),
            "-0.0" => Ok(-0.0),
            _ => Err(format!("{json} is not FLOAT64")),
        },
        _ => Err(format!("{json} is not FLOAT64")),
    }
}

/// A table from `{"columns": [[name, type], ...], "rows": [[...], ...]}`.
pub fn table_from_json(json: &Json) -> Result<Table, String> {
    let columns = json["columns"]
        .as_array()
        .ok_or("a table needs columns")?
        .iter()
        .map(|c| {
            let name = c[0].as_str().ok_or("column name")?;
            let ty = c[1].as_str().ok_or("column type")?;
            let t = EvalType::parse(ty).ok_or_else(|| format!("unknown type {ty}"))?;
            Ok((name.to_string(), t))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let rows = json["rows"]
        .as_array()
        .ok_or("a table needs rows")?
        .iter()
        .map(|row| {
            let cells = row.as_array().ok_or("a row is an array")?;
            if cells.len() != columns.len() {
                return Err(format!("row {row} has {} values", cells.len()));
            }
            columns
                .iter()
                .zip(cells)
                .map(|((_, t), v)| from_json(t, v))
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, String>>()?;
    let table = Table::new(columns, rows);
    table.validate().map_err(|e| e.to_string())?;
    Ok(table)
}

/// Does `actual` equal the hand-written `expected`? Numbers compare across INT64, NUMERIC and FLOAT64
/// with [`FLOAT_TOLERANCE`]; NaN equals NaN and -0.0 equals 0.0 here, as in a result set.
pub fn matches_json(expected: &Json, actual: &Value) -> bool {
    match (expected, actual) {
        (Json::Null, Value::Null) => true,
        (Json::Null, _) | (_, Value::Null) => false,
        (Json::Bool(e), Value::Bool(a)) => e == a,
        (Json::Number(e), Value::Int64(a)) if e.is_i64() || e.is_u64() => e.as_i64() == Some(*a),
        (Json::String(e), Value::String(a)) => e == a,
        (Json::Array(e), Value::Array(a)) => {
            e.len() == a.len() && e.iter().zip(a).all(|(x, y)| matches_json(x, y))
        }
        (Json::Object(e), Value::Struct(a)) => {
            e.len() == a.len()
                && a.iter().all(|(name, v)| {
                    name.as_ref()
                        .and_then(|n| e.get(n))
                        .is_some_and(|x| matches_json(x, v))
                })
        }
        (e, a) => match (float(e).ok(), number(a)) {
            (Some(x), Some(y)) => close(x, y),
            _ => false,
        },
    }
}

/// The value as a double when it is a number.
pub fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Int64(i) => Some(*i as f64),
        Value::Float64(f) => Some(*f),
        Value::Numeric(n) => Some(n.to_f64()),
        Value::BigNumeric(n) => Some(n.to_f64()),
        _ => None,
    }
}

/// Equal within [`FLOAT_TOLERANCE`] (relative), NaN equal to NaN.
pub fn close(x: f64, y: f64) -> bool {
    if x.is_nan() || y.is_nan() {
        return x.is_nan() && y.is_nan();
    }
    if x == y {
        return true;
    }
    if !x.is_finite() || !y.is_finite() {
        return false;
    }
    (x - y).abs() <= FLOAT_TOLERANCE * x.abs().max(y.abs())
}

/// Two evaluator values equal as BigQuery result values, numbers within [`FLOAT_TOLERANCE`].
pub fn values_close(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int64(x), Value::Int64(y)) => x == y,
        (Value::Numeric(x), Value::Numeric(y)) => x == y,
        (Value::BigNumeric(x), Value::BigNumeric(y)) => x == y,
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_close(p, q))
        }
        (Value::Struct(x), Value::Struct(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((_, p), (_, q))| values_close(p, q))
        }
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => close(x, y),
            _ => a == b,
        },
    }
}

/// A short, data-free description of a result for diagnostics: its shape only.
pub fn shape(result: &EvalResult) -> String {
    let types: Vec<String> = result.columns.iter().map(|(_, t)| t.to_string()).collect();
    format!("{} rows of ({})", result.rows.len(), types.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_json_round_trips_through_tables() {
        let t = table_from_json(&json!({
            "columns": [["id", "INT64"], ["f", "FLOAT64"], ["arr", "ARRAY<INT64>"], ["st", "STRUCT<x INT64, y STRING>"]],
            "rows": [[1, "NaN", [1, 2], {"x": 1, "y": "p"}], [2, null, null, {"x": null, "y": "q"}]]
        }))
        .unwrap();
        assert_eq!(t.rows.len(), 2);
        assert!(matches!(t.rows[0][1], Value::Float64(f) if f.is_nan()));
        assert_eq!(t.rows[1][2], Value::Null);
    }

    #[test]
    fn expectations_compare_numbers_across_types() {
        assert!(!close(f64::INFINITY, 1.0));
        assert!(!close(f64::INFINITY, f64::NEG_INFINITY));
        let large = 1_i64 << 53;
        assert!(!matches_json(&json!(large), &Value::Int64(large + 1)));
        assert!(!values_close(
            &Value::Int64(large),
            &Value::Int64(large + 1)
        ));
        assert!(matches_json(&json!(2), &Value::Float64(2.0)));
        assert!(matches_json(&json!("NaN"), &Value::Float64(f64::NAN)));
        assert!(!matches_json(&json!(null), &Value::Int64(0)));
        assert!(!matches_json(&json!(0.5), &Value::Float64(0.25)));
        assert!(values_close(
            &Value::Float64(0.1 + 0.2),
            &Value::Float64(0.3)
        ));
    }
}
