//! Fixture witnesses checked by evaluation, independently of any prover verdict: both queries
//! run on the witness tables and must return exactly the recorded bags.

use kumosql::prover::eval::Table;
use kumosql::prover::value::parse_date;
use kumosql::prover::{evaluate_sql, Database, Value};
use rust_decimal::Decimal;
use serde_json::Value as Json;

use kumosql::prover::schema::normalize_table_key;

use crate::facts::{broken_contract, check_models, ModelCheck};
use crate::format::{canonical_bag, Case, Expected, Mode, Witness as FixtureWitness};

pub enum Check {
    Absent,
    Confirmed,
    Unevaluable(String),
    Mismatch(String),
}

/// Why a witness cannot become an evaluator database.
enum Unbuilt {
    /// The fixture is wrong: a value that does not fit its declared type.
    Malformed(String),
    /// The bounded evaluator has no value for it (arrays, structs). Not a fixture defect.
    Unrepresentable(String),
}

impl From<String> for Unbuilt {
    fn from(why: String) -> Self {
        Unbuilt::Malformed(why)
    }
}

fn value(json: &Json, ty: Option<&str>) -> Result<Value, Unbuilt> {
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
        (Json::Array(_) | Json::Object(_), _) => {
            return Err(Unbuilt::Unrepresentable(format!(
                "the evaluator has no value for {json}"
            )))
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
    })
}

fn database(case: &Case, witness: &FixtureWitness) -> Result<Database, Unbuilt> {
    let mut db = Database::new();
    for (name, rows) in &witness.tables {
        let key = normalize_table_key(name);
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
        (Mode::Contracts, _) => match broken_contract(case, &db) {
            Some(_) => {}
            None => {
                return Check::Mismatch(
                    "weakest_mode is contracts, but the below_mode_witness keeps every contract".into(),
                )
            }
        },
        _ => {}
    }
    if let Some(ModelCheck::Unevaluable(why)) = models {
        return Check::Unevaluable(why);
    }
    evaluate_bags(case, witness, &db)
}
