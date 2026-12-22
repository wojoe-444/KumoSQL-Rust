//! Producers and consumers outside the repository: who builds a source, who reads beyond the project.
//!
//! Mirrors `kumosql.boundary` and `kumosql.boundary_report`. A *boundary file* (YAML or JSON)
//! names them:
//!
//! ```yaml
//! producers:
//!   - table: warehouse.lookups.region          # a declared source of the project
//!     by: {kind: scheduled_query, id: "1234", url: "https://example.test/q/1234"}
//!     sql: external/region.sql                 # a file, or a list of files
//!   - table: warehouse.lookups.segment
//!     by: {kind: notebook, id: nb-7}
//!     sql_unavailable: the notebook code was not exported
//! consumers:
//!   - {name: sales_semantic_model, kind: semantic, path: "semantic/*.malloy"}   # read as Malloy
//!   - {name: legacy_report, kind: bi, path: "bi/*.lkml"}                        # scanned as text
//!   - {name: weekly_dashboard, kind: dashboard, sql: external/dashboard.sql}    # parsed: exact
//! ```
//!
//! Paths are relative to the file; nothing it names is contacted or written. A consumer's SQL is
//! traced against the project (exact column reads), Malloy files are read with [`crate::malloy`],
//! other files are scanned as text (a file naming `dataset.table` and the column as words). A
//! consumer whose files cannot be read is `unknown`, never "no reader". A malformed file, a table
//! the project does not have or a table the project builds is a [`PipelineError::Boundary`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{PipelineError, Result};
use crate::impact::ChangeKind;
use crate::pipeline::Pipeline;
use crate::types::ColumnRef;

pub mod reports;
use reports::ReportDependencies;

/// Bytes of one SQL or scanned file read at most.
pub const MAX_FILE_BYTES: u64 = 2_000_000;
/// Bytes of the boundary file itself.
pub const MAX_SPEC_BYTES: usize = 1_000_000;
/// Files scanned per consumer.
pub const MAX_FILES: usize = 200;
const MAX_PROBLEMS: usize = 5;
const PRODUCER_KEYS: &[&str] = &["table", "by", "sql", "sql_unavailable"];
const PRODUCER_KEYS_IN_MEMORY: &[&str] = &["table", "by", "sql", "inline_sql", "sql_unavailable"];
const CONSUMER_KEYS: &[&str] = &["name", "kind", "url", "path", "sql"];
const CONSUMER_KEYS_IN_MEMORY: &[&str] = &["name", "kind", "url", "path", "sql", "inline_sql"];
const BY_KEYS: &[&str] = &["kind", "id", "url"];

/// A SQL file named by the boundary file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlFile {
    /// As written, forward slashes.
    pub path: String,
    pub text: String,
}

/// A job outside the repository that builds a source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Producer {
    pub table: String,
    pub kind: String,
    pub id: String,
    pub url: String,
    pub sqls: Vec<SqlFile>,
    /// Why the SQL cannot be given.
    pub unavailable: String,
}

impl Producer {
    pub fn label(&self) -> String {
        format!("{} {}", self.kind, self.id).trim().to_string()
    }

    /// Why nothing can be followed through this producer.
    pub fn no_sql_reason(&self) -> String {
        if self.unavailable.is_empty() {
            "the boundary file gives no SQL for it".into()
        } else {
            format!("its SQL is not available ({})", self.unavailable)
        }
    }
}

/// Something outside the repository that reads project tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consumer {
    pub name: String,
    pub kind: String,
    pub url: String,
    pub patterns: Vec<String>,
    pub sql: Option<SqlFile>,
}

/// A read boundary file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundarySpec {
    pub base: PathBuf,
    pub producers: Vec<Producer>,
    pub consumers: Vec<Consumer>,
}

#[derive(Default)]
struct Problems(Vec<String>);

impl Problems {
    fn add(&mut self, text: impl Into<String>) {
        self.0.push(text.into());
    }

    fn check(&self, place: &str) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let shown: Vec<&String> = self.0.iter().take(MAX_PROBLEMS).collect();
        let more = if self.0.len() > shown.len() {
            format!(" (and {} more)", self.0.len() - shown.len())
        } else {
            String::new()
        };
        Err(PipelineError::Boundary(format!(
            "{place}: {}{more}",
            shown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )))
    }
}

fn similarity(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current.push(
                (previous[j] + cost)
                    .min(previous[j + 1] + 1)
                    .min(current[j] + 1),
            );
        }
        previous = current;
    }
    let longest = a.len().max(b.len()).max(1);
    1.0 - previous[b.len()] as f64 / longest as f64
}

fn close_matches<'a>(
    word: &str,
    options: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<String> {
    let tail = |s: &str| s.rsplit('.').next().unwrap_or(s).to_lowercase();
    let mut scored: Vec<(f64, &str)> = options
        .into_iter()
        .map(|o| {
            let whole = similarity(&word.to_lowercase(), &o.to_lowercase());
            let last = if word.contains('.') || o.contains('.') {
                similarity(&tail(word), &tail(o))
            } else {
                0.0
            };
            (whole.max(last), o)
        })
        .filter(|(s, _)| *s >= 0.6)
        .collect();
    scored.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap_or(std::cmp::Ordering::Equal));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, o)| o.to_string())
        .collect()
}

fn keys(
    entry: &serde_json::Map<String, Value>,
    allowed: &[&str],
    what: &str,
    problems: &mut Problems,
) {
    for key in entry.keys() {
        if !allowed.contains(&key.as_str()) {
            let close = close_matches(key, allowed.iter().copied(), 1);
            let hint = match close.first() {
                Some(c) => format!("; did you mean {c}?"),
                None => format!("; allowed: {}", allowed.join(", ")),
            };
            problems.add(format!(
                "{what} has an unknown key {:?}{hint}",
                key.chars().take(40).collect::<String>()
            ));
        }
    }
}

fn text(
    value: Option<&Value>,
    what: &str,
    problems: &mut Problems,
    required: bool,
    limit: usize,
) -> String {
    match value {
        None | Some(Value::Null) => {
            if required {
                problems.add(format!("{what} is missing"));
            }
            String::new()
        }
        Some(Value::String(s)) if s.trim().is_empty() => {
            if required {
                problems.add(format!("{what} is missing"));
            }
            String::new()
        }
        Some(Value::String(s)) if s.trim().len() > limit => {
            problems.add(format!("{what} is longer than {limit} characters"));
            String::new()
        }
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(_) => {
            problems.add(format!("{what} must be text"));
            String::new()
        }
    }
}

fn relative(value: &str, what: &str, problems: &mut Problems) -> bool {
    let absolute = value.starts_with(['/', '~', '\\'])
        || (value.len() > 1
            && value.as_bytes()[1] == b':'
            && value.as_bytes()[0].is_ascii_alphabetic());
    if absolute {
        problems.add(format!(
            "{what} must be relative to the boundary file, not absolute"
        ));
    }
    !absolute
}

fn validate_sql_text(
    sql: &str,
    path: &str,
    what: &str,
    problems: &mut Problems,
) -> Option<SqlFile> {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    if sql.len() as u64 > MAX_FILE_BYTES {
        problems.add(format!(
            "{what} sql {path} is larger than {} MB",
            MAX_FILE_BYTES / 1_000_000
        ));
        return None;
    }
    if sql.trim().is_empty() {
        problems.add(format!("{what} sql {path} is empty"));
        return None;
    }
    if let Err(e) = kumosql_sql::parse_statements(sql) {
        let first: String = e
            .to_string()
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        problems.add(format!("{what} sql {path} does not parse: {first}"));
        return None;
    }
    Some(SqlFile {
        path: path.replace('\\', "/"),
        text: sql.to_string(),
    })
}

fn read_sql(
    base: &Path,
    value: Option<&Value>,
    what: &str,
    problems: &mut Problems,
) -> Option<SqlFile> {
    let rel = text(value, &format!("{what} sql"), problems, false, 300);
    if rel.is_empty() || !relative(&rel, &format!("{what} sql"), problems) {
        return None;
    }
    let path = base.join(&rel);
    let meta = match kumosql_core::fs_paths::metadata(&path) {
        Ok(m) if m.is_file() => m,
        _ => {
            problems.add(format!("{what} sql {rel} is not a file"));
            return None;
        }
    };
    if meta.len() > MAX_FILE_BYTES {
        problems.add(format!(
            "{what} sql {rel} is larger than {} MB",
            MAX_FILE_BYTES / 1_000_000
        ));
        return None;
    }
    let Ok(bytes) = kumosql_core::fs_paths::read(&path) else {
        problems.add(format!("{what} sql {rel} cannot be read"));
        return None;
    };
    let Ok(sql) = String::from_utf8(
        bytes
            .strip_prefix(&[0xEF, 0xBB, 0xBF])
            .unwrap_or(&bytes)
            .to_vec(),
    ) else {
        problems.add(format!("{what} sql {rel} is not UTF-8 text"));
        return None;
    };
    validate_sql_text(&sql, &rel, what, problems)
}

fn read_sql_in_memory(
    files: &BTreeMap<String, String>,
    value: Option<&Value>,
    what: &str,
    problems: &mut Problems,
) -> Option<SqlFile> {
    let raw = match value {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s.trim().is_empty() => {
            problems.add(format!("{what} sql is empty"));
            return None;
        }
        Some(Value::String(s)) => s.trim(),
        Some(_) => {
            problems.add(format!("{what} sql must be text"));
            return None;
        }
    };
    let normalized = raw.replace('\\', "/");
    let stripped = normalized.trim_start_matches("./");
    if let Some((path, sql)) = files
        .get_key_value(raw)
        .or_else(|| files.get_key_value(&normalized))
        .or_else(|| files.get_key_value(stripped))
        .or_else(|| {
            files.iter().find(|(k, _)| {
                let k_norm = k.replace('\\', "/");
                k_norm.trim_start_matches("./") == stripped
            })
        })
    {
        return validate_sql_text(sql, path, what, problems);
    }
    if kumosql_sql::parse_statements(raw).is_ok() {
        return validate_sql_text(raw, "<inline>", what, problems);
    }
    if raw.chars().any(char::is_whitespace) || raw.contains(';') {
        problems.add(format!(
            "{what} sql could not be parsed as SQL and was not provided in files"
        ));
        return None;
    }
    if !relative(raw, &format!("{what} sql"), problems) {
        return None;
    }
    let shown: String = raw.chars().take(120).collect();
    problems.add(format!("{what} sql {shown} was not provided in files"));
    None
}

/// Read a boundary specification from text (`json` or YAML), with SQL paths relative to `base`.
pub fn parse_boundary(source: &str, json: bool, base: &Path, place: &str) -> Result<BoundarySpec> {
    parse_boundary_with(
        source,
        json,
        base,
        place,
        false,
        &mut |value, what, problems| read_sql(base, value, what, problems),
    )
}

/// Parse a boundary specification YAML or JSON in memory, resolving `sql:` entries from `files`
/// (or inline SQL text via `inline_sql` or direct SQL in `sql:`) with zero filesystem I/O.
pub fn parse_boundary_in_memory(
    text: &str,
    files: &BTreeMap<String, String>,
) -> Result<BoundarySpec> {
    let stripped = text.trim_start_matches('\u{feff}');
    let is_json = stripped.trim_start().starts_with('{');
    parse_boundary_with(
        stripped,
        is_json,
        Path::new(""),
        "boundary spec",
        true,
        &mut |value, what, problems| read_sql_in_memory(files, value, what, problems),
    )
}

type SqlResolver<'a> = dyn FnMut(Option<&Value>, &str, &mut Problems) -> Option<SqlFile> + 'a;

fn parse_boundary_with(
    source: &str,
    json: bool,
    base: &Path,
    place: &str,
    in_memory: bool,
    resolve_sql: &mut SqlResolver<'_>,
) -> Result<BoundarySpec> {
    if source.len() > MAX_SPEC_BYTES {
        return Err(PipelineError::Boundary(format!(
            "{place} is larger than {} MB",
            MAX_SPEC_BYTES / 1_000_000
        )));
    }
    let data: Value = if json {
        match serde_json::from_str(source) {
            Ok(v) => v,
            Err(json_err) => {
                if in_memory {
                    let yaml: serde_yaml::Value = serde_yaml::from_str(source).map_err(|_| {
                        PipelineError::Boundary(format!(
                            "{place} is not valid YAML or JSON: {json_err}"
                        ))
                    })?;
                    serde_json::to_value(yaml)?
                } else {
                    return Err(PipelineError::Boundary(format!(
                        "{place} is not valid YAML or JSON: {json_err}"
                    )));
                }
            }
        }
    } else {
        let yaml: serde_yaml::Value = serde_yaml::from_str(source).map_err(|e| {
            PipelineError::Boundary(format!("{place} is not valid YAML or JSON: {e}"))
        })?;
        serde_json::to_value(yaml)?
    };
    let Some(map) = data.as_object() else {
        return Err(PipelineError::Boundary(format!(
            "{place} must be a mapping with `producers` and/or `consumers` lists"
        )));
    };
    let mut problems = Problems::default();
    keys(map, &["producers", "consumers"], place, &mut problems);
    let entries = |key: &str, problems: &mut Problems| -> Vec<Value> {
        match map.get(key) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => {
                problems.add(format!("{place}: `{key}` must be a list"));
                Vec::new()
            }
        }
    };
    let producer_keys = if in_memory {
        PRODUCER_KEYS_IN_MEMORY
    } else {
        PRODUCER_KEYS
    };
    let consumer_keys = if in_memory {
        CONSUMER_KEYS_IN_MEMORY
    } else {
        CONSUMER_KEYS
    };
    let mut producers = Vec::new();
    for (index, entry) in entries("producers", &mut problems).iter().enumerate() {
        let label = format!("producers[{}]", index + 1);
        let Some(entry) = entry.as_object() else {
            problems.add(format!("{label} must be a mapping"));
            continue;
        };
        keys(entry, producer_keys, &label, &mut problems);
        let table = text(
            entry.get("table"),
            &format!("{label} table"),
            &mut problems,
            true,
            300,
        );
        let empty = serde_json::Map::new();
        let by = match entry.get("by") {
            Some(Value::Object(by)) => by,
            _ => {
                problems.add(format!(
                    "{label} by must be a mapping with a kind, an id and a url"
                ));
                &empty
            }
        };
        keys(by, BY_KEYS, &format!("{label} by"), &mut problems);
        let kind = text(
            by.get("kind"),
            &format!("{label} by.kind"),
            &mut problems,
            true,
            300,
        );
        let id = text(
            by.get("id"),
            &format!("{label} by.id"),
            &mut problems,
            false,
            300,
        );
        let url = text(
            by.get("url"),
            &format!("{label} by.url"),
            &mut problems,
            false,
            500,
        );
        let written: Vec<Value> = match entry.get("sql") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(other) => vec![other.clone()],
        };
        if written.is_empty() && entry.get("sql").is_some_and(|v| !v.is_null()) {
            problems.add(format!("{label} sql must be a file or a list of files"));
        }
        let mut sqls: Vec<SqlFile> = written
            .iter()
            .filter_map(|w| resolve_sql(Some(w), &label, &mut problems))
            .collect();
        let mut has_inline = false;
        if in_memory {
            let inline_written: Vec<Value> = match entry.get("inline_sql") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => items.clone(),
                Some(other) => vec![other.clone()],
            };
            has_inline = !inline_written.is_empty();
            for item in &inline_written {
                match item.as_str() {
                    Some(sql) => {
                        if let Some(parsed) =
                            validate_sql_text(sql, "<inline>", &label, &mut problems)
                        {
                            sqls.push(parsed);
                        }
                    }
                    None => problems.add(format!("{label} inline_sql must be text")),
                }
            }
        }
        let unavailable = text(
            entry.get("sql_unavailable"),
            &format!("{label} sql_unavailable"),
            &mut problems,
            false,
            160,
        );
        if !unavailable.is_empty() && (!written.is_empty() || has_inline) {
            problems.add(format!("{label} gives both sql and sql_unavailable"));
        }
        if !table.is_empty() && !kind.is_empty() {
            producers.push(Producer {
                table,
                kind,
                id,
                url,
                sqls,
                unavailable,
            });
        }
    }
    let mut consumers: Vec<Consumer> = Vec::new();
    for (index, entry) in entries("consumers", &mut problems).iter().enumerate() {
        let label = format!("consumers[{}]", index + 1);
        let Some(entry) = entry.as_object() else {
            problems.add(format!("{label} must be a mapping"));
            continue;
        };
        keys(entry, consumer_keys, &label, &mut problems);
        let name = text(
            entry.get("name"),
            &format!("{label} name"),
            &mut problems,
            true,
            300,
        );
        let kind = text(
            entry.get("kind"),
            &format!("{label} kind"),
            &mut problems,
            false,
            300,
        );
        let kind = if kind.is_empty() {
            "other".to_string()
        } else {
            kind
        };
        let url = text(
            entry.get("url"),
            &format!("{label} url"),
            &mut problems,
            false,
            500,
        );
        let mut patterns = Vec::new();
        match entry.get("path") {
            None | Some(Value::Null) => {}
            Some(Value::String(p)) if !p.trim().is_empty() => patterns.push(p.trim().to_string()),
            Some(Value::Array(items))
                if items
                    .iter()
                    .all(|i| i.as_str().is_some_and(|s| !s.trim().is_empty())) =>
            {
                patterns.extend(
                    items
                        .iter()
                        .filter_map(|i| i.as_str())
                        .map(|s| s.trim().to_string()),
                );
            }
            Some(_) => problems.add(format!(
                "{label} path must be a path or glob, or a list of them"
            )),
        }
        patterns.retain(|p| relative(p, &format!("{label} path"), &mut problems));
        let has_sql = entry.get("sql").is_some_and(|v| !v.is_null());
        let has_inline_sql = in_memory && entry.get("inline_sql").is_some_and(|v| !v.is_null());
        if has_sql && has_inline_sql {
            problems.add(format!("{label} gives both sql and inline_sql"));
        }
        let sql = if has_sql {
            resolve_sql(entry.get("sql"), &label, &mut problems)
        } else if has_inline_sql {
            match entry.get("inline_sql").and_then(Value::as_str) {
                Some(s) => validate_sql_text(s, "<inline>", &label, &mut problems),
                None => {
                    problems.add(format!("{label} inline_sql must be text"));
                    None
                }
            }
        } else {
            None
        };
        if !name.is_empty() && patterns.is_empty() && !has_sql && !has_inline_sql {
            problems.add(format!(
                "{label} ({name}) needs a path (files scanned as text) or a sql file"
            ));
        }
        if !name.is_empty() {
            if consumers.iter().any(|c| c.name.eq_ignore_ascii_case(&name)) {
                problems.add(format!("consumer {name:?} is listed twice"));
            }
            consumers.push(Consumer {
                name,
                kind,
                url,
                patterns,
                sql,
            });
        }
    }
    if producers.is_empty() && consumers.is_empty() && problems.0.is_empty() {
        problems.add("it names no producers and no consumers");
    }
    problems.check(place)?;
    Ok(BoundarySpec {
        base: base.to_path_buf(),
        producers,
        consumers,
    })
}

/// Read a boundary file (`.json`, or YAML otherwise).
pub fn read_boundary_file(path: &Path) -> Result<BoundarySpec> {
    let place = format!(
        "boundary file {}",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    );
    let meta = kumosql_core::fs_paths::metadata(path)
        .map_err(|_| PipelineError::Boundary(format!("{place} not found")))?;
    if !meta.is_file() {
        return Err(PipelineError::Boundary(format!("{place} not found")));
    }
    let bytes = kumosql_core::fs_paths::read(path)
        .map_err(|_| PipelineError::Boundary(format!("{place} cannot be read")))?;
    let source = String::from_utf8(
        bytes
            .strip_prefix(&[0xEF, 0xBB, 0xBF])
            .unwrap_or(&bytes)
            .to_vec(),
    )
    .map_err(|_| PipelineError::Boundary(format!("{place} is not UTF-8 text")))?;
    let json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let base = std::fs::canonicalize(path)
        .ok()
        .map(|p| kumosql_core::fs_paths::user_path(&p))
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| path.parent().map(Path::to_path_buf).unwrap_or_default());
    parse_boundary(&source, json, &base, &place)
}

/// How a consumer was found to read a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideReader {
    pub consumer: String,
    pub kind: String,
    /// `reads (SQL)`, `reads (Malloy)` or `reads (by text)`.
    pub how: String,
    /// Evidence: the file and, for SQL, the columns read.
    pub evidence: String,
    pub columns: Vec<String>,
}

/// The outside readers of one change, and what could not be decided.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readers {
    pub items: Vec<OutsideReader>,
    pub unknown: Vec<(String, String)>,
}

/// A boundary checked against a project.
#[derive(Debug, Clone)]
pub struct Boundary {
    pub spec: BoundarySpec,
    /// Producers by the source key they build.
    pub producers: BTreeMap<String, Producer>,
    /// Structured reporting dependencies attached by the caller.
    pub report_dependencies: ReportDependencies,
}

/// Check the spec against the project: every producer table is a source the project does not build.
pub fn build_boundary(spec: BoundarySpec, pipeline: &Pipeline) -> Result<Boundary> {
    let mut problems = Problems::default();
    let mut producers = BTreeMap::new();
    let known: Vec<&str> = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .map(String::as_str)
        .collect();
    for producer in &spec.producers {
        match pipeline.resolve(&producer.table) {
            None => {
                let close = close_matches(&producer.table, known.iter().copied(), 3);
                let hint = if close.is_empty() { String::new() } else { format!(" (close: {})", close.join(", ")) };
                problems.add(format!("producer table {:?} is not a table of the project{hint}", producer.table));
            }
            Some(key) if pipeline.models.contains_key(&key) => problems.add(format!(
                "producer table {:?} is built by the project (model {key}); an outside producer must be a source",
                producer.table
            )),
            Some(key) if producers.contains_key(&key) => problems.add(format!("table {key} has two producers")),
            Some(key) => {
                producers.insert(key, producer.clone());
            }
        }
    }
    problems.check("boundary file")?;
    Ok(Boundary {
        spec,
        producers,
        report_dependencies: ReportDependencies::default(),
    })
}

fn matches_table(written: &str, key: &str) -> bool {
    let w: Vec<String> = written
        .trim_matches('`')
        .to_lowercase()
        .split('.')
        .map(str::to_string)
        .collect();
    let k: Vec<String> = key.to_lowercase().split('.').map(str::to_string).collect();
    let depth = w.len().min(k.len());
    depth >= 1 && w[w.len() - depth..] == k[k.len() - depth..] && (depth >= 2 || w.len() == 1)
}

impl Boundary {
    /// Attach structured declarations to use alongside this boundary.
    pub fn with_report_dependencies(mut self, reports: ReportDependencies) -> Self {
        self.report_dependencies.extend(reports);
        self
    }

    /// Run the pipeline's change-impact analysis with the attached report declarations.
    pub fn assess_change(
        &self,
        pipeline: &Pipeline,
        kind: ChangeKind,
        table: &str,
        column: Option<&str>,
        observed: &[crate::graph::ObservedRead],
        options: &crate::impact::ImpactOptions,
    ) -> Result<crate::impact::ChangeImpact> {
        crate::impact::assess_change_with_reports(
            pipeline,
            kind,
            table,
            column,
            observed,
            options,
            &self.report_dependencies,
        )
    }

    /// The producer of a source, if the boundary names one.
    pub fn producer_of(&self, key: &str) -> Option<&Producer> {
        self.producers.get(key)
    }

    /// The files of a consumer, and whether there are more than the [`MAX_FILES`] read.
    #[allow(clippy::type_complexity)]
    fn consumer_files(
        &self,
        consumer: &Consumer,
    ) -> std::result::Result<(Vec<(String, String)>, bool), String> {
        let mut files = Vec::new();
        let mut more = false;
        for pattern in &consumer.patterns {
            let full = self
                .spec
                .base
                .join(pattern)
                .to_string_lossy()
                .replace('\\', "/");
            let Ok(paths) = glob::glob(&full) else {
                return Err(format!("path {pattern} is not a valid glob"));
            };
            for path in paths.flatten() {
                let Ok(meta) = kumosql_core::fs_paths::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || meta.file_type().is_symlink() {
                    continue;
                }
                if files.len() >= MAX_FILES {
                    more = true;
                    break;
                }
                if meta.len() > MAX_FILE_BYTES {
                    return Err(format!(
                        "{} is larger than {} MB",
                        kumosql_core::fs_paths::display_path(&path),
                        MAX_FILE_BYTES / 1_000_000
                    ));
                }
                let bytes = kumosql_core::fs_paths::read(&path).map_err(|_| {
                    format!(
                        "{} cannot be read",
                        kumosql_core::fs_paths::display_path(&path)
                    )
                })?;
                let Ok(text) = String::from_utf8(bytes) else {
                    return Err(format!(
                        "{} is not text",
                        kumosql_core::fs_paths::display_path(&path)
                    ));
                };
                let rel = path
                    .strip_prefix(&self.spec.base)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                files.push((rel, text));
            }
        }
        if files.is_empty() && !consumer.patterns.is_empty() {
            return Err("no file matched its path".into());
        }
        Ok((files, more))
    }

    /// The consumers that read `key` (and `column`, when given).
    pub fn readers(&self, pipeline: &Pipeline, key: &str, column: Option<&str>) -> Readers {
        let mut out = Readers::default();
        for producer in self.producers.values() {
            for sql in &producer.sqls {
                let script = kumosql_sql::analyse_script(&sql.text);
                let query = script
                    .final_query_with_temps()
                    .map(|query| kumosql_sql::query_to_sql(&query));
                let reads = query
                    .as_deref()
                    .ok_or(())
                    .and_then(|text| sql_reads(pipeline, text, key, column));
                match reads {
                    Ok(Some(columns)) => {
                        out.items.push(OutsideReader {
                            consumer: producer.label(),
                            kind: producer.kind.clone(),
                            how: "reads (SQL)".into(),
                            evidence: sql.path.clone(),
                            columns,
                        });
                        break;
                    }
                    Ok(None) => {}
                    Err(()) => out.unknown.push((
                        producer.label(),
                        format!("its SQL {} could not be traced", sql.path),
                    )),
                }
            }
        }
        let short: String = key
            .split('.')
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(".");
        let word = |text: &str, w: &str| -> bool {
            regex::Regex::new(&format!(
                r"(?i)(^|[^A-Za-z0-9_]){}([^A-Za-z0-9_]|$)",
                regex::escape(w)
            ))
            .is_ok_and(|r| r.is_match(text))
        };
        for consumer in &self.spec.consumers {
            let mut found = false;
            if let Some(sql) = &consumer.sql {
                match sql_reads(pipeline, &sql.text, key, column) {
                    Ok(Some(columns)) => {
                        found = true;
                        out.items.push(OutsideReader {
                            consumer: consumer.name.clone(),
                            kind: consumer.kind.clone(),
                            how: "reads (SQL)".into(),
                            evidence: sql.path.clone(),
                            columns,
                        });
                    }
                    Ok(None) => {}
                    Err(()) => out.unknown.push((
                        consumer.name.clone(),
                        format!("its SQL {} could not be traced", sql.path),
                    )),
                }
            }
            if found || consumer.patterns.is_empty() {
                continue;
            }
            let (files, more) = match self.consumer_files(consumer) {
                Ok(f) => f,
                Err(reason) => {
                    out.unknown.push((consumer.name.clone(), reason));
                    continue;
                }
            };
            for (path, text) in files {
                if path.to_lowercase().ends_with(".malloy") {
                    let read = crate::malloy::read_malloy(&text, &BTreeMap::new());
                    let hit = read.sources.iter().find(|s| {
                        s.table.as_deref().is_some_and(|t| matches_table(t, key))
                            && column
                                .is_none_or(|c| s.columns.iter().any(|x| x.eq_ignore_ascii_case(c)))
                    });
                    if let Some(source) = hit {
                        out.items.push(OutsideReader {
                            consumer: consumer.name.clone(),
                            kind: consumer.kind.clone(),
                            how: "reads (Malloy)".into(),
                            evidence: format!("{path} (source {})", source.name),
                            columns: column.map(|c| vec![c.to_string()]).unwrap_or_default(),
                        });
                        found = true;
                        break;
                    }
                    if read.sources.iter().any(|s| s.table.is_none()) || !read.unknown.is_empty() {
                        out.unknown.push((
                            consumer.name.clone(),
                            format!("{path}: a Malloy source's table could not be determined"),
                        ));
                    }
                    continue;
                }
                if word(&text, &short) && column.is_none_or(|c| word(&text, c)) {
                    out.items.push(OutsideReader {
                        consumer: consumer.name.clone(),
                        kind: consumer.kind.clone(),
                        how: "reads (by text)".into(),
                        evidence: path.clone(),
                        columns: column.map(|c| vec![c.to_string()]).unwrap_or_default(),
                    });
                    found = true;
                    break;
                }
            }
            if more && !found {
                out.unknown.push((
                    consumer.name.clone(),
                    format!("more than {MAX_FILES} files match its path; the others were not read"),
                ));
            }
        }
        out
    }

    /// The columns a producer's SQL builds, traced into the tables it reads:
    /// `(column of the source, its sources, producer label)`.
    pub fn trace_producer(
        &self,
        pipeline: &Pipeline,
        key: &str,
    ) -> Vec<(ColumnRef, BTreeSet<ColumnRef>, String)> {
        let Some(producer) = self.producers.get(key) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for sql in &producer.sqls {
            let analysis = kumosql_sql::analyse_script(&sql.text);
            let Some(query) = analysis.final_query_with_temps() else {
                continue;
            };
            let text = kumosql_sql::query_to_sql(&query);
            let Ok(draft) = pipeline.trace_sql(&text) else {
                continue;
            };
            for column in draft.traced.columns {
                out.push((
                    ColumnRef::new(key, column.name),
                    column.sources,
                    producer.label(),
                ));
            }
        }
        out
    }

    /// The `boundary` section of a pipeline report.
    pub fn report_section(&self, pipeline: &Pipeline) -> Value {
        let producers: Vec<Value> = self
            .producers
            .iter()
            .map(|(key, p)| {
                let traced = self.trace_producer(pipeline, key);
                json!({
                    "table": key,
                    "by": {"kind": p.kind, "id": p.id, "url": p.url},
                    "sql": p.sqls.iter().map(|s| s.path.clone()).collect::<Vec<_>>(),
                    "sql_unavailable": if p.sqls.is_empty() { Some(p.no_sql_reason()) } else { None },
                    "columns_traced": traced.len(),
                })
            })
            .collect();
        let consumers: Vec<Value> = self
            .spec
            .consumers
            .iter()
            .map(|c| {
                let reads: Vec<String> = pipeline
                    .models
                    .keys()
                    .chain(pipeline.sources.keys())
                    .filter(|k| {
                        let found = self.readers(pipeline, k, None);
                        found.items.iter().any(|i| i.consumer == c.name)
                    })
                    .cloned()
                    .collect();
                json!({"name": c.name, "kind": c.kind, "url": c.url, "reads": reads})
            })
            .collect();
        json!({
            "producers": producers,
            "consumers": consumers,
            "note": "From the boundary file: outside producers and consumers are approximations, labelled by how they were read; nothing they name was contacted.",
        })
    }

    /// The `boundary` section of a change assessment.
    pub fn assess_section(
        &self,
        pipeline: &Pipeline,
        kind: ChangeKind,
        table: &str,
        column: Option<&str>,
    ) -> Value {
        let key = pipeline.resolve(table).unwrap_or_else(|| table.to_string());
        let column = if kind == ChangeKind::DropTable {
            None
        } else {
            column
        };
        let found = self.readers(pipeline, &key, column);
        json!({
            "readers": found.items,
            "unknown": found.unknown.iter().map(|(c, r)| json!({"consumer": c, "reason": r})).collect::<Vec<_>>(),
            "producer": self.producer_of(&key).map(|p| json!({"by": p.label(), "sql": p.sqls.iter().map(|s| s.path.clone()).collect::<Vec<_>>()})),
        })
    }
}

fn sql_reads(
    pipeline: &Pipeline,
    sql: &str,
    key: &str,
    column: Option<&str>,
) -> std::result::Result<Option<Vec<String>>, ()> {
    let draft = pipeline.trace_sql(sql).map_err(|_| ())?;
    let touches = draft.traced.tables.iter().any(|t| t.key == key);
    let columns: BTreeSet<_> = draft
        .traced
        .consumed
        .iter()
        .filter(|c| c.table == key)
        .map(ColumnRef::dotted)
        .collect();
    let matched = match column {
        Some(column) => {
            columns.iter().any(|c| c.eq_ignore_ascii_case(column))
                || (touches && draft.traced.opaque.is_some())
        }
        None => touches,
    };
    Ok(matched.then(|| columns.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_specs_with_hints() {
        let base = Path::new(".");
        let error = parse_boundary(
            "producers:\n  - table: t\n    by: {kind: job}\n    sqll: x\n",
            false,
            base,
            "b",
        )
        .unwrap_err();
        assert!(error.to_string().contains("did you mean sql?"), "{error}");
        assert!(parse_boundary("[]", true, base, "b").is_err());
        assert!(parse_boundary("{}", true, base, "b")
            .unwrap_err()
            .to_string()
            .contains("no producers"));
        let abs = parse_boundary(
            "consumers:\n  - {name: x, path: /etc/passwd}\n",
            false,
            base,
            "b",
        )
        .unwrap_err();
        assert!(abs.to_string().contains("relative"));
        let twice = parse_boundary(
            "consumers:\n  - {name: x, path: a}\n  - {name: X, path: b}\n",
            false,
            base,
            "b",
        )
        .unwrap_err();
        assert!(twice.to_string().contains("twice"));
    }

    #[test]
    fn similarity_and_tables() {
        assert!(similarity("sqll", "sql") > 0.7);
        assert!(matches_table("ds.orders", "proj.ds.orders"));
        assert!(!matches_table("other.orders", "proj.ds.orders"));
    }
}
