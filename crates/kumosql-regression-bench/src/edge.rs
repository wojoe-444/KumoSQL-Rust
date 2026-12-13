//! The BigQuery edge-case family: queries over two small tables from the archived behaviour eval,
//! checked against hand-written BigQuery results where the sample has them, then rewritten (as written
//! and as adapted variants) and run again.

use std::path::Path;

use kumosql_eval::Database;
use serde_json::Value as Json;

use crate::checks::{
    first_line, parse_check, rewrite_executed_check, run_eval, variants, Provenance, Verdict,
};
use crate::manifest::fixtures_dir;
use crate::report::{Evidence, Family, Outcome};
use crate::run::Sink;
use crate::values::{matches_json, table_from_json};

fn read_json(path: &Path) -> Result<Json, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// The transcribed setup tables `t` and `u`.
pub fn database() -> Result<Database, String> {
    let json = read_json(&fixtures_dir().join("behavior/bq-edge/tables.json"))?;
    let mut db = Database::new();
    for (name, table) in json["tables"].as_object().ok_or("tables.json: tables")? {
        db.add(
            name,
            table_from_json(table).map_err(|e| format!("{name}: {e}"))?,
        );
    }
    Ok(db)
}

/// Only the checked-in cases use the independent expectations and the adjudication IDs.
pub fn run(path: &Path, sink: &mut Sink) -> Result<(), String> {
    let file = read_json(path)?;
    let expectations = read_json(&fixtures_dir().join("expectations/bq-edge.json"))?;
    let db = database()?;
    let sample = path == fixtures_dir().join("behavior/bq-edge/cases.sample.json");
    for case in file["cases"].as_array().ok_or("cases")? {
        let name = case["id"].as_str().ok_or("case id")?;
        let sql = case["sql"].as_str().ok_or("case sql")?;
        let id = if sample {
            format!("bq_edge:{name}")
        } else {
            format!("bq_edge:local/{name}")
        };
        let split = crate::split::assign(&id);
        if !sink.wants(Family::BqEdge, &id, split) {
            continue;
        }
        let expected = if sample {
            Some(
                expectations["cases"]
                    .get(name)
                    .ok_or_else(|| format!("missing expectation for {id}"))?,
            )
        } else {
            None
        };
        let verdicts = checks(sql, &db, expected);
        sink.emit(Family::BqEdge, &id, split, verdicts);
    }
    Ok(())
}

fn checks(sql: &str, db: &Database, expected: Option<&Json>) -> Vec<Verdict> {
    let parse = parse_check(sql, Provenance::GoogleSql);
    if parse.outcome != Outcome::Pass {
        return vec![parse];
    }
    let mut out = vec![parse];
    let control = run_eval(sql, db);
    match expected {
        Some(expected) => out.push(expected_check(&control, expected)),
        // No hand-written result (an extended run): record only whether the evaluator ran it.
        None => out.push(match &control {
            Ok(Ok(r)) => Verdict::new(
                "evaluate",
                Evidence::Executed,
                Outcome::Pass,
                crate::values::shape(r),
            ),
            Ok(Err(e)) => Verdict::new(
                "evaluate",
                Evidence::Executed,
                Outcome::Unsupported,
                first_line(&e.to_string()),
            ),
            Err(p) => Verdict::new(
                "evaluate",
                Evidence::Executed,
                Outcome::Crash,
                format!("evaluator panic: {}", first_line(p)),
            ),
        }),
    }
    if let Ok(Ok(control)) = &control {
        for (variant, text) in variants(sql) {
            if let Some(text) = text {
                out.push(rewrite_executed_check(variant, &text, db, control));
            }
        }
    }
    out
}

/// Compare the evaluator's answer with the hand-written BigQuery result.
pub fn expected_check(
    actual: &Result<Result<kumosql_eval::EvalResult, kumosql_eval::EvalFailure>, String>,
    expected: &Json,
) -> Verdict {
    let v = |outcome, detail: String| Verdict::new("expected", Evidence::Executed, outcome, detail);
    let result = match actual {
        Err(p) => {
            return v(
                Outcome::Crash,
                format!("evaluator panic: {}", first_line(p)),
            )
        }
        Ok(r) => r,
    };
    let wants_error = expected.get("error").and_then(Json::as_str);
    match (result, wants_error) {
        (Err(e), _) if e.is_unsupported() => v(Outcome::Unsupported, first_line(&e.to_string())),
        (Err(e), Some(kind)) => {
            if (kind == "runtime" && e.is_runtime_error())
                || (kind == "analysis" && e.is_analysis_error())
            {
                v(Outcome::Pass, format!("{kind} error"))
            } else {
                v(
                    Outcome::Wrong,
                    format!(
                        "expected a {kind} error, got: {}",
                        first_line(&e.to_string())
                    ),
                )
            }
        }
        (Err(e), None) => v(
            Outcome::Wrong,
            format!("expected rows, got: {}", first_line(&e.to_string())),
        ),
        (Ok(r), Some(kind)) => v(
            Outcome::Wrong,
            format!("expected a {kind} error, got {}", crate::values::shape(r)),
        ),
        (Ok(r), None) => {
            let rows = expected["rows"].as_array().cloned().unwrap_or_default();
            if let Some(types) = expected.get("types").and_then(Json::as_array) {
                let actual: Vec<String> = r.columns.iter().map(|(_, t)| t.to_string()).collect();
                let wanted: Vec<String> = types
                    .iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect();
                if actual != wanted {
                    return v(
                        Outcome::Wrong,
                        format!(
                            "types ({}) expected ({})",
                            actual.join(", "),
                            wanted.join(", ")
                        ),
                    );
                }
            }
            let row_matches = |e: &Json, a: &Vec<kumosql_eval::Value>| {
                e.as_array().is_some_and(|e| {
                    e.len() == a.len() && e.iter().zip(a).all(|(x, y)| matches_json(x, y))
                })
            };
            let same = rows.len() == r.rows.len()
                && if r.ordered {
                    rows.iter().zip(&r.rows).all(|(e, a)| row_matches(e, a))
                } else {
                    let mut used = vec![false; r.rows.len()];
                    rows.iter().all(|e| {
                        let hit = r
                            .rows
                            .iter()
                            .enumerate()
                            .position(|(i, a)| !used[i] && row_matches(e, a));
                        hit.map(|i| used[i] = true).is_some()
                    })
                };
            if same {
                v(Outcome::Pass, format!("{} rows", rows.len()))
            } else {
                v(
                    Outcome::Wrong,
                    format!(
                        "{} expected rows; got {}",
                        rows.len(),
                        crate::values::shape(r)
                    ),
                )
            }
        }
    }
}
