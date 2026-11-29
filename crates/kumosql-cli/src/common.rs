//! What every command shares: exit codes, reading inputs (`-` for stdin, files or inline SQL),
//! writing outputs, loading pipelines and opening the opt-in BigQuery connection.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

/// Success: proven, verified, unchanged, every row explained, the gate passed.
pub const OK: u8 = 0;
/// An error (bad arguments, unreadable input, a parse error), or a proof that was not found:
/// disproven, a counterexample, or unknown.
pub const ERROR: u8 = 2;
/// A check the command ran did not pass: a release gate, an unproven rewrite or refactor, a
/// conditional proof, unexplained differences, stale rules, a byte cap.
pub const GATE: u8 = 3;
/// Running the rewrite rules on their own output changed it again.
pub const NOT_IDEMPOTENT: u8 = 4;

/// A command that stopped early: the message goes to stderr and the code is the exit status.
#[derive(Debug)]
pub struct Failure {
    pub code: u8,
    pub message: String,
}

impl Failure {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Failure {
            code,
            message: message.into(),
        }
    }
}

/// An error (exit 2).
pub fn fail(message: impl Into<String>) -> Failure {
    Failure::new(ERROR, message)
}

pub type Outcome = Result<u8, Failure>;

/// Any displayable error as a [`Failure`] with exit 2.
pub trait OrFail<T> {
    fn or_fail(self, context: &str) -> Result<T, Failure>;
}

impl<T, E: std::fmt::Display> OrFail<T> for Result<T, E> {
    fn or_fail(self, context: &str) -> Result<T, Failure> {
        self.map_err(|e| {
            if context.is_empty() {
                fail(e.to_string())
            } else {
                fail(format!("{context}: {e}"))
            }
        })
    }
}

// ---------------------------------------------------------------------------------- inputs

fn strip_bom(text: String) -> String {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// The text of a file, or of standard input for `-`.
pub fn read_text(path: &Path) -> Result<String, Failure> {
    if path.as_os_str() == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .or_fail("cannot read standard input")?;
        return Ok(strip_bom(text));
    }
    let bytes =
        std::fs::read(path).map_err(|e| fail(format!("cannot read {}: {e}", path.display())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| fail(format!("{} is not UTF-8 text", path.display())))?;
    Ok(strip_bom(text))
}

/// SQL given as a file path, `-` for standard input, or the SQL text itself.
pub fn read_sql(arg: &str) -> Result<String, Failure> {
    if arg == "-" {
        return read_text(Path::new("-"));
    }
    let path = Path::new(arg);
    if path.is_file() {
        return read_text(path);
    }
    if looks_like_sql(arg) {
        return Ok(arg.to_string());
    }
    Err(fail(format!(
        "{arg}: no such file (give a .sql/.sqlx file, - for standard input, or the SQL text)"
    )))
}

/// Inline SQL rather than a mistyped path: it starts with a query keyword, or has a space or a
/// line break and does not end in `.sql` / `.sqlx` (a missing file named with a space).
fn looks_like_sql(text: &str) -> bool {
    let trimmed = text
        .trim_start()
        .trim_start_matches('(')
        .to_ascii_lowercase();
    let keyword = [
        "select", "with", "from", "insert", "update", "delete", "merge", "create",
    ]
    .iter()
    .any(|k| trimmed.starts_with(k));
    let lower = text.trim_end().to_ascii_lowercase();
    let file_name = !text.contains('\n') && (lower.ends_with(".sql") || lower.ends_with(".sqlx"));
    keyword || (text.contains(char::is_whitespace) && !file_name)
}

/// A JSON file (or standard input for `-`).
pub fn read_json(path: &Path, what: &str) -> Result<Value, Failure> {
    let text = read_text(path)?;
    serde_json::from_str(&text)
        .map_err(|e| fail(format!("{what} {} is not valid JSON: {e}", path.display())))
}

/// `NAME=VALUE` pairs.
pub fn pairs(values: &[String], flag: &str) -> Result<Vec<(String, String)>, Failure> {
    values
        .iter()
        .map(|value| {
            value
                .split_once('=')
                .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
                .ok_or_else(|| fail(format!("{flag} expects NAME=VALUE, got {value:?}")))
        })
        .collect()
}

/// Comma-separated items, trimmed, empty ones dropped.
pub fn split_list(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------------------- outputs

/// Write `text` to `path` (the file the user named), or to standard output.
pub fn emit(text: &str, path: Option<&Path>) -> Result<(), Failure> {
    match path {
        Some(path) if path.as_os_str() != "-" => {
            std::fs::write(path, text)
                .map_err(|e| fail(format!("cannot write {}: {e}", path.display())))?;
            Ok(())
        }
        _ => {
            let mut out = std::io::stdout().lock();
            out.write_all(text.as_bytes())
                .and_then(|_| out.flush())
                .or_fail("cannot write standard output")
        }
    }
}

/// Pretty JSON with a final newline.
pub fn json_text(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into());
    text.push('\n');
    text
}

/// Print pretty JSON to standard output (or the file the user named).
pub fn emit_json(value: &Value, path: Option<&Path>) -> Result<(), Failure> {
    emit(&json_text(value), path)
}

/// SQL ending in a newline (none for empty text; one the SQL already ends with is kept).
pub fn sql_text(sql: &str) -> String {
    if sql.is_empty() || sql.ends_with('\n') {
        sql.to_string()
    } else {
        format!("{sql}\n")
    }
}

// ---------------------------------------------------------------------------------- projects

/// Declared source columns from a JSON or YAML file.
pub fn source_schema(
    path: Option<&Path>,
) -> Result<Option<kumosql_pipeline::SourceSchema>, Failure> {
    match path {
        None => Ok(None),
        Some(path) => kumosql_pipeline::loader::read_source_schema(path)
            .map(Some)
            .map_err(|e| fail(format!("source schema {}: {e}", path.display()))),
    }
}

/// A Dataform project folder, a folder of `.sql` files, or compiled graph JSON.
pub fn load_pipeline(
    root: &Path,
    schema: Option<&Path>,
) -> Result<kumosql_pipeline::Pipeline, Failure> {
    let schema = source_schema(schema)?;
    if !root.exists() {
        return Err(fail(format!("no such project: {}", root.display())));
    }
    let loaded = if root.is_file() {
        kumosql_pipeline::load_compiled_graph(root, schema)
    } else {
        kumosql_pipeline::load_sqlx_project(root, schema)
    };
    loaded.map_err(|e| fail(format!("cannot load {}: {e}", root.display())))
}

/// A project folder only (commands that read and patch the project's own files).
pub fn project_folder(root: &Path) -> Result<PathBuf, Failure> {
    if !root.is_dir() {
        return Err(fail(format!("{} is not a project folder", root.display())));
    }
    Ok(root.to_path_buf())
}

/// KumoSQL's own data folder (`KUMOSQL_HOME`, else the platform default): saved scopes,
/// equivalences, refactor choices and data profiles live here, never in a project.
pub fn data_dir() -> PathBuf {
    kumosql_core::paths::data_dir()
}

/// The saved settings and scopes.
pub fn workspace() -> kumosql_refactor::Workspace {
    kumosql_refactor::Workspace::default_location()
}

// ---------------------------------------------------------------------------------- BigQuery

/// `--max-bytes` of the data commands: a whole number of bytes above 0, refused when the command
/// line is read (even for local files), so a cap of 0 or less never reaches BigQuery.
pub fn positive_max_bytes(text: &str) -> Result<u64, String> {
    let n: i128 = text
        .trim()
        .parse()
        .map_err(|_| format!("--max-bytes must be a whole number of bytes, not {text:?}"))?;
    if n <= 0 {
        return Err("--max-bytes must be above 0".into());
    }
    u64::try_from(n).map_err(|_| "--max-bytes is too large".into())
}

/// The one door to BigQuery: built only for a command given an explicit `--project` (or
/// `--planner-project`), with the byte cap of Settings unless `--max-bytes` overrides it.
pub fn warehouse(max_bytes: Option<u64>) -> Result<kumosql_mcp::Warehouse, Failure> {
    let transport: Arc<dyn kumosql_bq::BqTransport> = Arc::new(
        kumosql_bq::ReqwestTransport::new()
            .map_err(|e| fail(format!("the BigQuery transport is unavailable: {e}")))?,
    );
    let auth = kumosql_bq::Authenticator::new(transport.clone());
    let state = kumosql_bq::StateStore::default_location();
    let cap = match max_bytes {
        Some(0) => return Err(fail("--max-bytes must be above 0")),
        Some(cap) => cap,
        None => kumosql_bq::settings::max_bytes_billed(&state),
    };
    let mut warehouse = kumosql_mcp::Warehouse::new(transport, Arc::new(auth), cap);
    let location = kumosql_bq::settings::execution_location(&state);
    if !location.trim().is_empty() {
        warehouse.location = Some(location);
    }
    Ok(warehouse)
}

/// A non-empty project id given on the command line.
pub fn explicit_project(project: Option<&str>, why: &str) -> Result<String, Failure> {
    match project.map(str::trim) {
        Some(p) if !p.is_empty() => Ok(p.to_string()),
        _ => Err(fail(format!(
            "{why} needs BigQuery: pass --project PROJECT to opt in (nothing is sent otherwise)"
        ))),
    }
}

// ---------------------------------------------------------------------------------- prover schemas

/// Declared table facts for the prover: `{"tables": {name: {columns, types, not_null,
/// unique_keys, foreign_keys}}}`, or the short forms `{name: [columns]}` and `{name: {column: type}}`.
pub fn prover_schema(path: &Path) -> Result<kumosql_prover::ProverSchema, Failure> {
    let text = read_text(path)?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| fail(format!("schema {} is not valid JSON: {e}", path.display())))?;
    if value.get("tables").is_some_and(Value::is_object) {
        return kumosql_prover::ProverSchema::from_json(&text)
            .map_err(|e| fail(format!("schema {}: {e}", path.display())));
    }
    let Some(map) = value.as_object() else {
        return Err(fail(format!(
            "schema {} must map table names to columns",
            path.display()
        )));
    };
    let mut schema = kumosql_prover::ProverSchema::new();
    for (table, columns) in map {
        let entry = match columns {
            Value::Array(items) => {
                let names: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                if names.len() != items.len() {
                    return Err(fail(format!(
                        "schema entry {table:?} must list column names"
                    )));
                }
                kumosql_prover::TableSchema::new(names)
            }
            Value::Object(types) => kumosql_prover::TableSchema::new(types.keys()).with_types(
                types
                    .iter()
                    .filter_map(|(c, t)| t.as_str().filter(|t| !t.is_empty()).map(|t| (c, t))),
            ),
            _ => {
                return Err(fail(format!(
                    "schema entry {table:?} must be a list of columns or an object of column types"
                )))
            }
        };
        schema.add_table(table, entry);
    }
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_sql_is_told_from_paths() {
        assert!(looks_like_sql("SELECT 1"));
        assert!(looks_like_sql("with t as (select 1) select * from t"));
        assert!(looks_like_sql("SELECT * FROM t\nWHERE x = 'a.sql'"));
        assert!(!looks_like_sql("missing.sql"));
        assert!(!looks_like_sql("my queries/missing file.SQL"));
    }

    #[test]
    fn pairs_need_an_equals_sign() {
        assert_eq!(
            pairs(&["a=ROUND({col}, 2)".into()], "--normalize").unwrap(),
            vec![("a".to_string(), "ROUND({col}, 2)".to_string())]
        );
        assert!(pairs(&["nothing".into()], "--normalize").is_err());
    }

    #[test]
    fn lists_split_on_commas() {
        assert_eq!(split_list(Some(" a, b,,c ")), vec!["a", "b", "c"]);
        assert!(split_list(None).is_empty());
    }
}
