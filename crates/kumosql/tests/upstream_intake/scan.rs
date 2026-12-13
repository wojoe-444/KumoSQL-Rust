//! Duplicate detection against the existing tests, and the independent witness check.

use std::fs;
use std::path::{Path, PathBuf};

use kumosql::eval::datetime::parse_date;
use kumosql::eval::{evaluate, Database, EvalOptions, Table, Value};
use serde_json::Value as Json;

use crate::format::{canonical_bag, Case};

/// The form two texts are compared in: lower case, whitespace runs collapsed, backticks dropped.
/// It finds a pair copied into a Rust string, a JSON field or a SQL file. It does not see
/// through renamed tables or aliases, escapes, or SQL split across concatenated strings;
/// near duplicates are a reviewer's call, recorded under `related`.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() {
            gap = !out.is_empty();
        } else if c != '`' {
            if gap {
                out.push(' ');
                gap = false;
            }
            out.extend(c.to_lowercase());
        }
    }
    out
}

const EXTENSIONS: [&str; 8] = ["rs", "json", "sql", "sqlx", "test", "slt", "tsv", "yaml"];

/// Every test and fixture text file under `crates/`, except `skip` (the intake directory).
pub fn corpus_files(crates: &Path, skip: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![crates.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot scan {}: {e}", dir.display()));
        for entry in entries {
            let entry =
                entry.unwrap_or_else(|e| panic!("cannot read entry in {}: {e}", dir.display()));
            let path = entry.path();
            let kind = entry
                .file_type()
                .unwrap_or_else(|e| panic!("cannot inspect {}: {e}", path.display()));
            if kind.is_dir() {
                let name = entry.file_name();
                if name != "target" && !same(&path, skip) {
                    stack.push(path);
                }
            } else if kind.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| EXTENSIONS.contains(&e))
            {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// A normalized file: path and text.
pub struct Indexed {
    pub path: PathBuf,
    pub text: String,
}

pub fn index(files: &[PathBuf]) -> Vec<Indexed> {
    files
        .iter()
        .map(|p| {
            let t = fs::read_to_string(p)
                .unwrap_or_else(|e| panic!("cannot index {}: {e}", p.display()));
            Indexed {
                path: p.clone(),
                text: normalize(&t),
            }
        })
        .collect()
}

/// Files that hold both sides of the pair.
pub fn holding_pair<'a>(index: &'a [Indexed], left: &str, right: &str) -> Vec<&'a Path> {
    let (l, r) = (normalize(left), normalize(right));
    index
        .iter()
        .filter(|f| f.text.contains(&l) && f.text.contains(&r))
        .map(|f| f.path.as_path())
        .collect()
}

// ------------------------------------------------------------------------------------------
// independent witness check with kumosql-eval

/// Evaluate both sides on the witness tables with `kumosql-eval`, which shares no rule or
/// evaluator with the prover, and compare with the recorded bags.
pub fn eval_witness(case: &Case) -> Result<(), String> {
    let witness = case
        .witness
        .as_ref()
        .ok_or("an intake case needs a witness")?;
    let mut db = Database::new();
    for (table, columns) in &case.schema {
        let cols: Vec<(&str, &str)> = columns
            .iter()
            .map(|(c, t)| (c.as_str(), t.as_str()))
            .collect();
        let rows = witness
            .tables
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(table))
            .map(|(_, rows)| rows.as_slice())
            .unwrap_or_default();
        let mut values = Vec::new();
        for row in rows {
            let mut out = Vec::new();
            for (column, ty) in &cols {
                let cell = row
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(column))
                    .map(|(_, v)| v)
                    .ok_or_else(|| format!("{table}: a row has no {column}"))?;
                out.push(value(cell, ty)?);
            }
            values.push(out);
        }
        let t = Table::with_types(&cols, values).map_err(|e| format!("{table}: {e:?}"))?;
        t.validate().map_err(|e| format!("{table}: {e:?}"))?;
        db.add(table, t);
    }
    for (side, sql, want) in [
        ("left", &case.left_sql, &witness.left_bag),
        ("right", &case.right_sql, &witness.right_bag),
    ] {
        let got = evaluate(sql, &db, &EvalOptions::default())
            .map_err(|e| format!("kumosql-eval, {side}: {e:?}"))?;
        let rows: Vec<Vec<Json>> = got
            .rows
            .iter()
            .map(|r| r.iter().map(json).collect::<Result<_, _>>())
            .collect::<Result<_, _>>()?;
        if canonical_bag(&rows) != canonical_bag(want) {
            return Err(format!(
                "kumosql-eval: the {side} query returns {rows:?}, the case records {want:?}"
            ));
        }
    }
    Ok(())
}

fn value(cell: &Json, ty: &str) -> Result<Value, String> {
    Ok(match (cell, ty) {
        (Json::Null, _) => Value::Null,
        (Json::Bool(b), "BOOL") => Value::Bool(*b),
        (Json::Number(n), "INT64") if n.is_i64() => Value::Int64(n.as_i64().unwrap()),
        (Json::Number(n), "FLOAT64") => Value::Float64(n.as_f64().unwrap()),
        (Json::String(s), "STRING") => Value::String(s.clone()),
        (Json::String(s), "DATE") => {
            Value::Date(parse_date(s).map_err(|e| format!("date {s}: {e:?}"))?)
        }
        _ => return Err(format!("no kumosql-eval value for {cell} as {ty}")),
    })
}

fn json(v: &Value) -> Result<Json, String> {
    Ok(match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int64(i) => Json::from(*i),
        Value::Float64(f) if f.is_finite() => Json::from(*f),
        Value::Float64(_) => {
            return Err("a nonfinite FLOAT64 cannot be recorded as JSON NULL".into())
        }
        Value::String(s) => Json::String(s.clone()),
        Value::Date(d) => Json::String(d.to_string()),
        other => return Err(format!("no JSON form for {other:?}")),
    })
}
