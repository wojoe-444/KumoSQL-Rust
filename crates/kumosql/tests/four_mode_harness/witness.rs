//! Fixture witnesses checked by evaluation, independently of any prover verdict: both queries
//! run on the witness tables and must return exactly the recorded bags.

use kumosql::prover::eval::Table;
use kumosql::prover::value::parse_date;
use kumosql::prover::{evaluate_sql, Database, Value};
use rust_decimal::Decimal;
use serde_json::Value as Json;

use crate::format::{canonical_bag, Case};

pub enum Check {
    Absent,
    Confirmed,
    Unevaluable(String),
    Mismatch(String),
}

fn value(json: &Json, ty: Option<&str>) -> Result<Value, String> {
    let base = ty.map(|t| {
        t.split(['<', '('])
            .next()
            .unwrap_or("")
            .trim()
            .to_uppercase()
    });
    Ok(match (json, base.as_deref()) {
        (Json::Null, _) => Value::Null,
        (Json::Bool(b), _) => Value::Bool(*b),
        (Json::String(s), Some("DATE")) => {
            Value::Date(parse_date(s).ok_or_else(|| format!("bad DATE {s:?}"))?)
        }
        (Json::String(s), Some("NUMERIC" | "BIGNUMERIC" | "DECIMAL")) => Value::Numeric(
            s.parse::<Decimal>()
                .map_err(|e| format!("bad NUMERIC {s:?}: {e}"))?,
        ),
        (Json::Number(n), Some("NUMERIC" | "BIGNUMERIC" | "DECIMAL")) => Value::Numeric(
            n.to_string()
                .parse::<Decimal>()
                .map_err(|e| format!("bad NUMERIC {n}: {e}"))?,
        ),
        (Json::Number(n), Some("FLOAT64" | "FLOAT")) => {
            Value::Float(n.as_f64().unwrap_or(f64::NAN))
        }
        (Json::Number(n), _) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        (Json::String(s), _) => Value::Str(s.clone()),
        (other, _) => return Err(format!("unsupported witness value {other}")),
    })
}

fn database(case: &Case) -> Result<Database, String> {
    let mut db = Database::new();
    let witness = case.witness.as_ref().ok_or("no witness")?;
    for (name, rows) in &witness.tables {
        let key = name.to_lowercase();
        let schema = case.schema.get(&key);
        let columns: Vec<String> = match schema {
            Some(s) => s.keys().cloned().collect(),
            None => rows
                .first()
                .map(|r| r.keys().map(|k| k.to_lowercase()).collect())
                .unwrap_or_default(),
        };
        let mut out = Vec::new();
        for row in rows {
            let lowered: std::collections::BTreeMap<String, &Json> =
                row.iter().map(|(k, v)| (k.to_lowercase(), v)).collect();
            let mut values = Vec::new();
            for column in &columns {
                let ty = schema.and_then(|s| s.get(column)).map(String::as_str);
                values.push(match lowered.get(column) {
                    Some(j) => value(j, ty)?,
                    None => Value::Null,
                });
            }
            out.push(values);
        }
        db.insert(&key, Table { columns, rows: out });
    }
    Ok(db)
}

/// Evaluate both queries on the witness tables and compare with the recorded bags.
pub fn check(case: &Case) -> Check {
    let Some(witness) = &case.witness else {
        return Check::Absent;
    };
    let db = match database(case) {
        Ok(db) => db,
        Err(e) => return Check::Mismatch(format!("witness tables: {e}")),
    };
    let mut got = Vec::new();
    for (side, sql, want) in [
        ("left", &case.left_sql, &witness.left_bag),
        ("right", &case.right_sql, &witness.right_bag),
    ] {
        match evaluate_sql(sql, &db) {
            Ok(rel) => {
                let rows: Vec<Vec<Json>> = rel
                    .rows
                    .iter()
                    .map(|r| r.iter().map(Value::to_json).collect())
                    .collect();
                if canonical_bag(&rows) != canonical_bag(want) {
                    return Check::Mismatch(format!(
                        "the {side} query returns {rows:?}, the fixture records {want:?}"
                    ));
                }
                got.push(rows);
            }
            Err(e) => return Check::Unevaluable(format!("{side}: {e}")),
        }
    }
    Check::Confirmed
}
