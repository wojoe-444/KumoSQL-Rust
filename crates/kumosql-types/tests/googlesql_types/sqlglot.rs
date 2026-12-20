//! The optional SQLGlot comparison: the same eligible cases and the same catalog, exported for a
//! pinned SQLGlot run outside Cargo (`sqlglot_types.py`), whose answers are then scored here by the
//! same rules as KumoSQL's.

use std::collections::BTreeMap;

use kumosql_googlesql_fixtures::pin::PIN_COMMIT;
use kumosql_googlesql_fixtures::{Case, FixtureFile};
use kumosql_types::GType;
use serde_json::{json, Value as Json};

use super::bench::{file_inputs, select, Prediction, SCHEME};

/// The SQLGlot version the comparison is pinned to (also in `sqlglot_types.py`).
pub const SQLGLOT_VERSION: &str = "30.21.0";

/// The cases and catalogs of `files`, for `sqlglot_types.py`. Only scored cases are exported.
pub fn export(files: &[&FixtureFile], files_digest: &str) -> Json {
    let mut catalogs = BTreeMap::new();
    let mut cases = Vec::new();
    for file in files {
        let inputs = file_inputs(file);
        let schema: BTreeMap<String, BTreeMap<String, Option<String>>> = inputs
            .tables
            .iter()
            .map(|t| {
                (
                    t.name.clone(),
                    t.columns
                        .iter()
                        .map(|(c, ty)| {
                            let text = ty
                                .as_ref()
                                .filter(|t| t.is_complete())
                                .map(GType::to_sql_string);
                            (c.clone(), text)
                        })
                        .collect(),
                )
            })
            .collect();
        catalogs.insert(file.stem.as_str(), schema);
        let (scored, _) = select(file);
        for item in scored {
            cases.push(json!({
                "id": item.case.id.0,
                "file": file.stem,
                "sql": item.case.sql,
            }));
        }
    }
    json!({
        "fixtures": { "commit": PIN_COMMIT, "scheme": SCHEME.as_str(), "files_digest": files_digest },
        "sqlglot_version": SQLGLOT_VERSION,
        "schemas": catalogs,
        "cases": cases,
    })
}

/// SQLGlot's answers, read from `sqlglot_types.py` output.
pub struct Results {
    pub version: String,
    pub python: String,
    pub cases: BTreeMap<String, Json>,
    /// Type texts SQLGlot gave that `GType::parse` does not read, with counts (scored as unknown).
    pub unmapped: BTreeMap<String, usize>,
}

impl Results {
    pub fn read(text: &str) -> Results {
        let json: Json = serde_json::from_str(text).expect("sqlglot results are JSON");
        let cases = json["cases"]
            .as_object()
            .expect("cases")
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Results {
            version: json["sqlglot_version"].as_str().unwrap_or("?").to_string(),
            python: json["python"].as_str().unwrap_or("?").to_string(),
            cases,
            unmapped: BTreeMap::new(),
        }
    }

    /// The prediction for a case: `ok` gives columns, `unsupported` declines (a parse or
    /// qualification error), `failed` is a crash, and a case with no answer is missing.
    pub fn predict(&mut self, case: &Case) -> Prediction {
        let Some(answer) = self.cases.get(&case.id.0) else {
            return Prediction::Missing;
        };
        let error = || {
            format!(
                "{}: {}",
                answer["error_class"].as_str().unwrap_or("?"),
                answer["error"].as_str().unwrap_or("")
            )
        };
        match answer["status"].as_str() {
            Some("ok") => {
                let columns = answer["columns"].as_array().map(|cols| {
                    cols.iter()
                        .map(|c| {
                            let name = c["name"].as_str().map(str::to_string);
                            let ty = c["type"].as_str().and_then(|t| {
                                if t.to_ascii_uppercase().contains("UNKNOWN") {
                                    return None;
                                }
                                let parsed = GType::parse(t);
                                if parsed.is_none() {
                                    *self.unmapped.entry(t.to_string()).or_default() += 1;
                                }
                                parsed
                            });
                            (name, ty)
                        })
                        .collect()
                });
                Prediction::Columns(columns)
            }
            Some("unsupported") => Prediction::Declined(error()),
            Some("failed") => Prediction::Crashed(error()),
            _ => Prediction::Crashed(format!("unreadable answer: {answer}")),
        }
    }

    /// Exceptions by class and status, for the report.
    pub fn exceptions(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for answer in self.cases.values() {
            let status = answer["status"].as_str().unwrap_or("?");
            if status != "ok" {
                let class = answer["error_class"].as_str().unwrap_or("?");
                *out.entry(format!("{status}: {class}")).or_default() += 1;
            }
        }
        out
    }
}
