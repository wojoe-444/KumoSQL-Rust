//! Constant folding with the reference evaluator (`kumosql-eval`): the value a constant
//! expression has, as SQL literal text. Used to decide branches and filters that can never
//! hold, to evaluate loop counters, and to build the text of `EXECUTE IMMEDIATE`.

use std::cell::RefCell;
use std::collections::HashMap;

use kumosql_eval::{evaluate, Database, EvalOptions, Value};

thread_local! {
    static CACHE: RefCell<HashMap<String, Option<String>>> = RefCell::new(HashMap::new());
}

/// The value of the constant expression `sql`, as a SQL literal; `None` when it cannot be
/// computed offline (an error, a type the evaluator does not compute with, a non-constant).
pub(crate) fn eval_constant(sql: &str) -> Option<String> {
    if let Some(hit) = CACHE.with(|c| c.borrow().get(sql).cloned()) {
        return hit;
    }
    let result = compute(sql);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 200_000 {
            c.clear();
        }
        c.insert(sql.to_string(), result.clone());
    });
    result
}

fn compute(sql: &str) -> Option<String> {
    let query = format!("SELECT ({sql}) AS v");
    let options = EvalOptions {
        now_micros: Some(0),
        ..EvalOptions::default()
    };
    let result = evaluate(&query, &Database::new(), &options).ok()?;
    if !result.deterministic {
        return None;
    }
    let v = result.rows.first()?.first()?;
    literal(v)
}

/// A SQL literal for a value, when there is one this crate can print.
pub(crate) fn literal(v: &Value) -> Option<String> {
    Some(match v {
        Value::Null => "NULL".to_string(),
        Value::Bool(true) => "TRUE".to_string(),
        Value::Bool(false) => "FALSE".to_string(),
        Value::Int64(i) => {
            if *i == i64::MIN {
                "-9223372036854775808".to_string()
            } else {
                i.to_string()
            }
        }
        Value::Float64(f) => {
            if f.is_finite() {
                let s = format!("{f:?}");
                format!("CAST('{s}' AS FLOAT64)")
            } else {
                let s = kumosql_eval::format_double(*f);
                format!("CAST('{s}' AS FLOAT64)")
            }
        }
        Value::Numeric(n) => format!("NUMERIC '{n}'"),
        Value::String(s) => string_literal(s),
        Value::Date(d) => format!("DATE '{}'", d.format("%Y-%m-%d")),
        Value::Datetime(d) => format!("DATETIME '{}'", d.format("%Y-%m-%d %H:%M:%S%.f")),
        Value::Time(t) => format!("TIME '{}'", t.format("%H:%M:%S%.f")),
        Value::Timestamp(m) => {
            let secs = m.div_euclid(1_000_000);
            let micros = m.rem_euclid(1_000_000);
            let dt = chrono_ts(secs, micros)?;
            format!("TIMESTAMP '{dt}'")
        }
        Value::Array(items) => {
            let parts: Option<Vec<String>> = items.iter().map(literal).collect();
            format!("[{}]", parts?.join(", "))
        }
        _ => return None,
    })
}

fn chrono_ts(secs: i64, micros: i64) -> Option<String> {
    // seconds since the epoch to `YYYY-MM-DD HH:MM:SS.ffffff+00`
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    Some(format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{micros:06}+00",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    ))
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub(crate) fn string_literal(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// The string a constant SQL literal holds (`'abc'`, `"abc"`, `r'...'`, `'''...'''`).
pub(crate) fn string_value(literal_sql: &str) -> Option<String> {
    let q = format!("SELECT {literal_sql} AS v");
    let result = evaluate(&q, &Database::new(), &EvalOptions::default()).ok()?;
    match result.rows.first()?.first()? {
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}
