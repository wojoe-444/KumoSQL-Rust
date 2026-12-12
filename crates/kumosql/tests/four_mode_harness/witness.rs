//! Fixture witnesses checked by evaluation, independently of any prover verdict: both queries
//! run on the witness tables and must return exactly the recorded bags.
//!
//! A witness database is built strictly. A row that leaves out a column, a value that does not
//! fit its declared type, duplicate table keys, and a row that repeats a column
//! under another case are fixture defects (`Mismatch`), never filled in or merged: a missing
//! cell is not NULL, and `7` is not the text `"7"`.

use std::collections::BTreeSet;

use kumosql::prover::schema::base_type;
use kumosql::prover::value::parse_date;
use kumosql::prover::{evaluate_sql, Database, Value};
use rust_decimal::Decimal;
use serde_json::Value as Json;

use crate::facts::{build_database, check_models, contract_check, ContractCheck, ModelCheck};
use crate::format::{canonical_bag, Case, Expected, Mode, Witness as FixtureWitness};

pub enum Check {
    Absent,
    Confirmed,
    Unevaluable(String),
    Mismatch(String),
}

/// Why a witness cannot become an evaluator database.
enum Unbuilt {
    /// The fixture is wrong: a value that does not fit its declared type, a missing cell.
    Malformed(String),
    /// The bounded evaluator has no value for it (arrays, structs, timestamps). Not a fixture
    /// defect.
    Unrepresentable(String),
}

impl From<String> for Unbuilt {
    fn from(why: String) -> Self {
        Unbuilt::Malformed(why)
    }
}

fn incompatible(json: &Json, ty: &str) -> Unbuilt {
    Unbuilt::Malformed(format!(
        "incompatible types: {json} does not fit the declared type {ty}"
    ))
}

/// A JSON cell as an evaluator value of the declared type. A cell that does not fit the type is
/// malformed, never coerced.
fn value(json: &Json, ty: Option<&str>) -> Result<Value, Unbuilt> {
    if let Json::Null = json {
        return Ok(Value::Null);
    }
    if let Json::Array(_) | Json::Object(_) = json {
        return Err(Unbuilt::Unrepresentable(format!(
            "the evaluator has no value for {json}"
        )));
    }
    let Some(ty) = ty else {
        // a table outside the schema has no declared types: read the cell as it is written
        return Ok(match json {
            Json::Bool(b) => Value::Bool(*b),
            Json::Number(n) => match n.as_i64() {
                Some(i) => Value::Int(i),
                None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            Json::String(s) => Value::Str(s.clone()),
            _ => unreachable!("null and composite cells are handled above"),
        });
    };
    let base = base_type(ty);
    match (base.as_str(), json) {
        ("INT64", Json::Number(n)) => n
            .as_i64()
            .map(Value::Int)
            .ok_or_else(|| incompatible(json, ty)),
        ("FLOAT64", Json::Number(n)) => Ok(Value::Float(n.as_f64().unwrap_or(f64::NAN))),
        ("FLOAT64", Json::String(s)) if matches!(s.as_str(), "NaN" | "Infinity" | "-Infinity") => {
            Ok(Value::Float(match s.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                _ => f64::NEG_INFINITY,
            }))
        }
        ("NUMERIC" | "BIGNUMERIC", Json::String(s)) => s
            .parse::<Decimal>()
            .map(Value::Numeric)
            .map_err(|e| Unbuilt::Malformed(format!("bad NUMERIC {s:?}: {e}"))),
        ("NUMERIC" | "BIGNUMERIC", Json::Number(n)) => n
            .to_string()
            .parse::<Decimal>()
            .map(Value::Numeric)
            .map_err(|e| Unbuilt::Malformed(format!("bad NUMERIC {n}: {e}"))),
        ("STRING", Json::String(s)) => Ok(Value::Str(s.clone())),
        ("BOOL", Json::Bool(b)) => Ok(Value::Bool(*b)),
        ("DATE", Json::String(s)) => parse_date(s)
            .map(Value::Date)
            .ok_or_else(|| Unbuilt::Malformed(format!("bad DATE {s:?}"))),
        ("INT64" | "FLOAT64" | "NUMERIC" | "BIGNUMERIC" | "STRING" | "BOOL" | "DATE", _) => {
            Err(incompatible(json, ty))
        }
        _ => Err(Unbuilt::Unrepresentable(format!(
            "the evaluator has no value of type {ty}"
        ))),
    }
}

fn database(case: &Case, witness: &FixtureWitness) -> Result<Database, Unbuilt> {
    let mut tables = Vec::new();
    for (name, rows) in &witness.tables {
        let key = crate::shape::table_key(name, case.schema.keys())?;
        let schema = case.schema.get(&key);
        let columns: Vec<String> = match schema {
            Some(s) => s.keys().cloned().collect(),
            None => rows
                .first()
                .map(|r| r.keys().map(|k| k.to_lowercase()).collect())
                .unwrap_or_default(),
        };
        let mut out = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let mut lowered = std::collections::BTreeMap::new();
            for (k, v) in row {
                if lowered.insert(k.to_lowercase(), v).is_some() {
                    return Err(Unbuilt::Malformed(format!(
                        "row {i} of {name} repeats the column {k} under another case"
                    )));
                }
            }
            let known: BTreeSet<&String> = columns.iter().collect();
            if let Some(extra) = lowered.keys().find(|k| !known.contains(*k)) {
                return Err(Unbuilt::Malformed(format!(
                    "row {i} of {name} has the column {extra}, which the table does not"
                )));
            }
            let mut values = Vec::new();
            for column in &columns {
                let ty = schema.and_then(|s| s.get(column)).map(String::as_str);
                let Some(cell) = lowered.get(column) else {
                    return Err(Unbuilt::Malformed(format!(
                        "row {i} of {name} has no value for {column}: write null for a NULL, a missing cell is not read as one"
                    )));
                };
                values.push(value(cell, ty)?);
            }
            out.push(values);
        }
        tables.push((key, columns, out));
    }
    let mut db = build_database(tables)?;
    for (key, columns) in &case.schema {
        db.tables
            .entry(key.clone())
            .or_insert_with(|| kumosql::prover::eval::Table {
                columns: columns.keys().cloned().collect(),
                rows: Vec::new(),
            });
    }
    Ok(db)
}

/// Evaluate both queries on the witness tables and compare with the recorded bags.
pub fn check(case: &Case) -> Check {
    let Some(witness) = &case.witness else {
        return Check::Absent;
    };
    match database(case, witness) {
        Ok(db) => evaluate_bags(case, witness, &db),
        Err(Unbuilt::Malformed(e)) => Check::Mismatch(format!("witness tables: {e}")),
        Err(Unbuilt::Unrepresentable(e)) => Check::Unevaluable(e),
    }
}

fn evaluate_bags(case: &Case, witness: &FixtureWitness, db: &Database) -> Check {
    for (side, sql, want) in [
        ("left", &case.left_sql, &witness.left_bag),
        ("right", &case.right_sql, &witness.right_bag),
    ] {
        match evaluate_sql(sql, db) {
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
            }
            Err(e) => return Check::Unevaluable(format!("{side}: {e}")),
        }
    }
    Check::Confirmed
}

/// The below-mode witness of a case: a database that keeps every fact of the modes below
/// `weakest_mode`, breaks a fact of `weakest_mode`, and on which the two bags differ. It shows
/// that a weaker mode must not claim the equivalence. Mismatch when the fixture contradicts
/// itself; unevaluable when the bounded evaluator cannot run the queries or a model.
pub fn check_below(case: &Case) -> Check {
    let Some(witness) = &case.below_mode_witness else {
        return Check::Absent;
    };
    if case.expected != Expected::Equivalent {
        return Check::Mismatch("a below-mode witness belongs to an equivalence".into());
    }
    let db = match database(case, witness) {
        Ok(db) => db,
        Err(Unbuilt::Malformed(e)) => {
            return Check::Mismatch(format!("below_mode_witness tables: {e}"))
        }
        Err(Unbuilt::Unrepresentable(e)) => return Check::Unevaluable(e),
    };
    // project facts hold below contracts, so the witness must keep them there, and break them
    // when project is the weakest sufficient mode
    let models = if case.project_models.is_empty() {
        None
    } else {
        Some(check_models(case, &db))
    };
    match (case.weakest_mode, &models) {
        (Mode::Project, Some(ModelCheck::Holds)) => {
            return Check::Mismatch(
                "weakest_mode is project, but the below_mode_witness keeps every model's definition".into(),
            )
        }
        (Mode::Project, None) => {
            return Check::Mismatch("weakest_mode is project, but the case defines no model".into())
        }
        (Mode::Contracts, Some(ModelCheck::Broken(why))) => {
            return Check::Mismatch(format!(
                "the below_mode_witness breaks a project model, a fact of the mode below contracts: {why}"
            ))
        }
        (Mode::Contracts, _) => match contract_check(case, &db) {
            ContractCheck::Broken(_) => {}
            ContractCheck::Holds => {
                return Check::Mismatch(
                    "weakest_mode is contracts, but the below_mode_witness keeps every contract".into(),
                )
            }
            // not shown to break a contract: that is no witness that one is needed
            ContractCheck::Unresolved(why) => {
                return Check::Mismatch(format!(
                    "the below_mode_witness cannot be shown to break a contract: {why}"
                ))
            }
        },
        _ => {}
    }
    if let Some(ModelCheck::Unevaluable(why)) = models {
        return Check::Unevaluable(why);
    }
    evaluate_bags(case, witness, &db)
}
