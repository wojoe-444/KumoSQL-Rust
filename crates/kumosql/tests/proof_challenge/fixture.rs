//! Replayable synthetic fixtures (`kumosql-proof-challenge-replay-1`).
//!
//! A fixture holds one shrunk database and everything needed to classify it again without the
//! prover: both queries, the comparison options, the generated table shapes, the schema the
//! prover received (for declared facts), the exact premise texts, the seed and bounds of the run
//! that found it and the index of the database it was shrunk from. Replay re-executes both
//! queries with `kumosql-eval`, re-checks every premise and requires the recorded outputs,
//! premise states and classification. It also regenerates the run from the seed and checks that
//! the database at `found_at` still has the recorded classification.
//!
//! What the prover and the gate answered is kept under `observed` with the commit it was seen
//! at. It is informational: a later fix to the prover or the gate changes it without making the
//! fixture wrong.

use std::path::{Path, PathBuf};

use kumosql::eval::datetime::{parse_date, parse_datetime};
use kumosql::eval::{EvalType, Value};
use kumosql::prover::ProverSchema;
use serde_json::{json, Map, Value as Json};

use crate::classify::{check, Question};
use crate::execute::{Output, Side};
use crate::generate::{databases, Bounds, Rows, Shape, GENERATOR};
use crate::premises::{premises, repair};

pub const FORMAT: &str = "kumosql-proof-challenge-replay-1";

pub fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proof_challenge/replay")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn encode(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Int64(i) => json!(i),
        Value::Float64(f) if f.is_nan() => json!("NaN"),
        Value::Float64(f) if f.is_infinite() => {
            json!(if *f > 0.0 { "Infinity" } else { "-Infinity" })
        }
        Value::Float64(f) => json!(f),
        Value::Numeric(n) => json!(n.to_string()),
        Value::BigNumeric(n) => json!(n.to_string()),
        Value::String(s) => json!(s),
        Value::Bytes(b) => json!(hex(b)),
        Value::Date(d) => json!(d.to_string()),
        Value::Datetime(d) => json!(d.to_string()),
        Value::Timestamp(m) => json!(m),
        Value::Array(items) => Json::Array(items.iter().map(encode).collect()),
        other => json!(format!("{other:?}")),
    }
}

pub fn decode(j: &Json, ty: &EvalType) -> Result<Value, String> {
    let bad = || format!("cell {j} does not fit {ty}");
    if j.is_null() {
        return Ok(Value::Null);
    }
    Ok(match ty {
        EvalType::Bool => Value::Bool(j.as_bool().ok_or_else(bad)?),
        EvalType::Int64 => Value::Int64(j.as_i64().ok_or_else(bad)?),
        EvalType::Float64 => match j {
            Json::String(s) if s == "NaN" => Value::Float64(f64::NAN),
            Json::String(s) if s == "Infinity" => Value::Float64(f64::INFINITY),
            Json::String(s) if s == "-Infinity" => Value::Float64(f64::NEG_INFINITY),
            Json::Number(n) => Value::Float64(n.as_f64().ok_or_else(bad)?),
            _ => return Err(bad()),
        },
        EvalType::Numeric => {
            Value::Numeric(j.as_str().ok_or_else(bad)?.parse().map_err(|_| bad())?)
        }
        EvalType::BigNumeric => {
            Value::BigNumeric(j.as_str().ok_or_else(bad)?.parse().map_err(|_| bad())?)
        }
        EvalType::String => Value::String(j.as_str().ok_or_else(bad)?.to_string()),
        EvalType::Bytes => {
            let s = j.as_str().ok_or_else(bad)?;
            if s.len() % 2 != 0 {
                return Err(bad());
            }
            Value::Bytes(
                (0..s.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| bad()))
                    .collect::<Result<_, _>>()?,
            )
        }
        EvalType::Date => Value::Date(parse_date(j.as_str().ok_or_else(bad)?).map_err(|_| bad())?),
        EvalType::Datetime => {
            Value::Datetime(parse_datetime(j.as_str().ok_or_else(bad)?).map_err(|_| bad())?)
        }
        EvalType::Timestamp => Value::Timestamp(j.as_i64().ok_or_else(bad)?),
        EvalType::Array(element) => Value::Array(
            j.as_array()
                .ok_or_else(bad)?
                .iter()
                .map(|x| decode(x, element))
                .collect::<Result<_, _>>()?,
        ),
        _ => return Err(format!("no fixture encoding for {ty}")),
    })
}

fn output_json(side: &Side) -> Json {
    match side {
        Side::Ok(Output { columns, rows, .. }) => {
            let mut rows: Vec<Json> = rows
                .iter()
                .map(|r| Json::Array(r.iter().map(encode).collect()))
                .collect();
            rows.sort_by_key(|r| r.to_string());
            json!({
                "kind": "ok",
                "columns": columns.iter().map(|(n, t)| json!([n, t.to_string()])).collect::<Vec<_>>(),
                "rows": rows,
            })
        }
        // messages are the evaluator's, about synthetic data; kept for triage
        Side::Error(m) => json!({"kind": "runtime_error", "message": m}),
        Side::Invalid(m) => json!({"kind": "analysis_error", "message": m}),
        Side::Unsupported(m) => json!({"kind": "unsupported", "message": m}),
    }
}

/// Everything a fixture records.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub id: String,
    pub origin: String,
    pub rule: String,
    pub mode: String,
    pub proof_path: String,
    /// `public` (the prover as shipped) or `planted` (a claim a test made up).
    pub prover: String,
    pub bounds: Bounds,
    pub found_at: (usize, String),
    /// The pair the run challenged, before SQL shrinking.
    pub shrunk_from: (String, String),
    pub left_sql: String,
    pub right_sql: String,
    pub ordered: bool,
    pub compare_names: bool,
    pub tables: Vec<(String, Vec<(String, String)>)>,
    pub declared: Option<ProverSchema>,
    pub premises: Vec<String>,
    pub discharged: Vec<String>,
    pub rows: Rows,
    pub classification: String,
    pub observed: Json,
    pub note: String,
}

impl Fixture {
    pub fn shapes(&self) -> Result<Vec<Shape>, String> {
        self.tables.iter().map(|(n, c)| Shape::new(n, c)).collect()
    }

    pub fn to_json(&self) -> Result<Json, String> {
        let shapes = self.shapes()?;
        let ps = premises(&self.premises, &self.discharged);
        let q = Question {
            left_sql: &self.left_sql,
            right_sql: &self.right_sql,
            ordered: self.ordered,
            compare_names: self.compare_names,
            premises: &ps,
            schema: self.declared.as_ref(),
            shapes: &shapes,
        };
        let checked = check(&q, &self.rows);
        let mut tables = Map::new();
        for (shape, rows) in shapes.iter().zip(&self.rows.0) {
            tables.insert(
                shape.name.clone(),
                Json::Array(
                    rows.iter()
                        .map(|r| Json::Array(r.iter().map(encode).collect()))
                        .collect(),
                ),
            );
        }
        Ok(json!({
            "format": FORMAT,
            "id": self.id,
            "origin": self.origin,
            "rule": self.rule,
            "mode": self.mode,
            "proof_path": self.proof_path,
            "prover": self.prover,
            "generator": GENERATOR,
            "seed": self.bounds.seed,
            "bounds": {
                "max_rows_per_table": self.bounds.max_rows_per_table,
                "max_databases": self.bounds.max_databases,
            },
            "found_at": {"index": self.found_at.0, "recipe": self.found_at.1},
            "shrunk_from": {"left_sql": self.shrunk_from.0, "right_sql": self.shrunk_from.1},
            "left_sql": self.left_sql,
            "right_sql": self.right_sql,
            "ordered": self.ordered,
            "compare_names": self.compare_names,
            "tables": self.tables.iter().map(|(n, cols)| json!({
                "name": n,
                "columns": cols.iter().map(|(c, t)| json!([c, t])).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "declared": self.declared,
            "premises": ps.iter().zip(&checked.states).map(|(p, s)| json!({
                "text": p.text,
                "source": p.source,
                "state": s.name(),
            })).collect::<Vec<_>>(),
            "discharged": self.discharged,
            "rows": tables,
            "left": output_json(&checked.left),
            "right": output_json(&checked.right),
            "classification": self.classification,
            "observed": self.observed,
            "note": self.note,
        }))
    }

    pub fn from_json(j: &Json) -> Result<Fixture, String> {
        let obj = j.as_object().ok_or("a fixture is a JSON object")?;
        const KEYS: &[&str] = &[
            "format",
            "id",
            "origin",
            "rule",
            "mode",
            "proof_path",
            "prover",
            "generator",
            "seed",
            "bounds",
            "found_at",
            "shrunk_from",
            "left_sql",
            "right_sql",
            "ordered",
            "compare_names",
            "tables",
            "declared",
            "premises",
            "discharged",
            "rows",
            "left",
            "right",
            "classification",
            "observed",
            "note",
        ];
        for k in obj.keys() {
            if !KEYS.contains(&k.as_str()) {
                return Err(format!("unknown key {k}"));
            }
        }
        for k in KEYS {
            if !obj.contains_key(*k) {
                return Err(format!("missing key {k}"));
            }
        }
        let s = |k: &str| -> Result<String, String> {
            obj[k]
                .as_str()
                .map(str::to_string)
                .ok_or(format!("{k} is not a string"))
        };
        let b = |k: &str| -> Result<bool, String> {
            obj[k].as_bool().ok_or(format!("{k} is not a boolean"))
        };
        if s("format")? != FORMAT {
            return Err(format!("format is not {FORMAT}"));
        }
        if s("generator")? != GENERATOR {
            return Err(format!(
                "generator is not {GENERATOR}: regenerate the fixture"
            ));
        }
        let n = |j: &Json, k: &str| -> Result<u64, String> {
            j.get(k)
                .and_then(Json::as_u64)
                .ok_or(format!("{k} is not an unsigned integer"))
        };
        let bounds = Bounds {
            seed: obj["seed"]
                .as_u64()
                .ok_or("seed is not an unsigned integer")?,
            max_rows_per_table: n(&obj["bounds"], "max_rows_per_table")? as usize,
            max_databases: n(&obj["bounds"], "max_databases")? as usize,
        };
        let found_at = (
            n(&obj["found_at"], "index")? as usize,
            obj["found_at"]["recipe"]
                .as_str()
                .ok_or("found_at.recipe")?
                .to_string(),
        );
        let mut tables = Vec::new();
        for t in obj["tables"].as_array().ok_or("tables is not an array")? {
            let name = t["name"].as_str().ok_or("table name")?.to_string();
            let mut cols = Vec::new();
            for c in t["columns"].as_array().ok_or("table columns")? {
                let pair = c
                    .as_array()
                    .filter(|p| p.len() == 2)
                    .ok_or("a column is [name, type]")?;
                cols.push((
                    pair[0].as_str().ok_or("column name")?.to_string(),
                    pair[1].as_str().ok_or("column type")?.to_string(),
                ));
            }
            tables.push((name, cols));
        }
        let declared: Option<ProverSchema> = if obj["declared"].is_null() {
            None
        } else {
            Some(
                serde_json::from_value(obj["declared"].clone())
                    .map_err(|e| format!("declared: {e}"))?,
            )
        };
        let texts = |k: &str| -> Result<Vec<String>, String> {
            obj[k]
                .as_array()
                .ok_or(format!("{k} is not an array"))?
                .iter()
                .map(|p| {
                    p.as_str()
                        .or_else(|| p.get("text").and_then(Json::as_str))
                        .map(str::to_string)
                        .ok_or(format!("{k} holds a non-text entry"))
                })
                .collect()
        };
        let shapes: Vec<Shape> = tables
            .iter()
            .map(|(n, c)| Shape::new(n, c))
            .collect::<Result<_, _>>()?;
        let rows_obj = obj["rows"].as_object().ok_or("rows is not an object")?;
        if rows_obj.len() != shapes.len() {
            return Err("rows must hold exactly the generated tables".into());
        }
        let mut rows = Vec::new();
        for shape in &shapes {
            let data = rows_obj
                .get(&shape.name)
                .and_then(Json::as_array)
                .ok_or(format!("rows of {} missing", shape.name))?;
            let mut table = Vec::new();
            for (r, row) in data.iter().enumerate() {
                let cells = row
                    .as_array()
                    .filter(|c| c.len() == shape.columns.len())
                    .ok_or(format!("row {r} of {} has the wrong width", shape.name))?;
                table.push(
                    cells
                        .iter()
                        .zip(&shape.columns)
                        .map(|(cell, (_, ty))| decode(cell, ty))
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            rows.push(table);
        }
        Ok(Fixture {
            id: s("id")?,
            origin: s("origin")?,
            rule: s("rule")?,
            mode: s("mode")?,
            proof_path: s("proof_path")?,
            prover: s("prover")?,
            bounds,
            found_at,
            shrunk_from: (
                obj["shrunk_from"]["left_sql"]
                    .as_str()
                    .ok_or("shrunk_from.left_sql")?
                    .to_string(),
                obj["shrunk_from"]["right_sql"]
                    .as_str()
                    .ok_or("shrunk_from.right_sql")?
                    .to_string(),
            ),
            left_sql: s("left_sql")?,
            right_sql: s("right_sql")?,
            ordered: b("ordered")?,
            compare_names: b("compare_names")?,
            tables,
            declared,
            premises: texts("premises")?,
            discharged: texts("discharged")?,
            rows: Rows(rows),
            classification: s("classification")?,
            observed: obj["observed"].clone(),
            note: s("note")?,
        })
    }

    /// Re-execute, re-check and compare with the stored record `stored`. Also regenerate the run
    /// from the seed: the database at `found_at` must exist and have the same classification.
    pub fn verify(&self, stored: &Json) -> Result<(), String> {
        let fresh = self.to_json()?;
        for key in ["left", "right", "premises"] {
            if fresh[key] != stored[key] {
                return Err(format!(
                    "{}: {key} changed on replay\n  stored: {}\n  now:    {}",
                    self.id, stored[key], fresh[key]
                ));
            }
        }
        let shapes = self.shapes()?;
        let ps = premises(&self.premises, &self.discharged);
        let q = Question {
            left_sql: &self.left_sql,
            right_sql: &self.right_sql,
            ordered: self.ordered,
            compare_names: self.compare_names,
            premises: &ps,
            schema: self.declared.as_ref(),
            shapes: &shapes,
        };
        let now = check(&q, &self.rows).class.signature();
        if now != self.classification {
            return Err(format!(
                "{}: classification {now}, recorded {}",
                self.id, self.classification
            ));
        }
        let schema = self.declared.as_ref();
        let regenerated = databases(&shapes, self.bounds, &|rows| {
            repair(&ps, schema, &shapes, rows)
        });
        let Some(found) = regenerated.get(self.found_at.0) else {
            return Err(format!(
                "{}: the seed no longer generates database {}",
                self.id, self.found_at.0
            ));
        };
        if found.recipe != self.found_at.1 {
            return Err(format!(
                "{}: database {} is now {}, recorded {}",
                self.id, self.found_at.0, found.recipe, self.found_at.1
            ));
        }
        let at = check(&q, &found.rows).class.signature();
        if at != self.classification {
            return Err(format!(
                "{}: the unshrunk database is now {at}, recorded {}",
                self.id, self.classification
            ));
        }
        Ok(())
    }
}

/// Every committed fixture: (file name, raw JSON).
pub fn committed() -> Vec<(String, Json)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        let json: Json =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        out.push((p.file_name().unwrap().to_string_lossy().into_owned(), json));
    }
    out
}

/// Pretty JSON with a trailing newline, as committed.
pub fn render(j: &Json) -> String {
    let mut s = serde_json::to_string_pretty(j).expect("fixture JSON");
    s.push('\n');
    s
}
