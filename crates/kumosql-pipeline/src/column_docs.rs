//! What the project says about its columns in words, read without running anything, and a lint
//! of draft queries against it.
//!
//! A column can carry four declared facts, all plain text: `description`, `timezone` (`UTC`,
//! `America/New_York`), `unit` (`seconds`, `USD`) and `scale` (`0-100`, `0-1`). They come from:
//!
//! * the `columns` block of a Dataform config (`.sqlx`, `declare({...})`, `publish(...).columns(...)`);
//! * `actionDescriptor.columns` of a compiled graph;
//! * a sidecar file (`--column-attributes FILE`, JSON or YAML): `{"orders.created_at": {"timezone": "UTC"}}`,
//!   whose values replace the config's per attribute;
//! * Markdown docs next to the project (`--docs DIR`): column tables under a heading naming the
//!   table. These are the lowest priority, and a zone a description mentions is only a hint.
//!
//! A column value that is a plain reference to an `includes/` property (`docs.order_id`) is read
//! through the include evaluator ([`crate::includes_eval`]), unless the file may bind that name to
//! something else. Any other value that cannot be read without running code is never guessed: it
//! is kept as an [`UnreadDoc`] with the reason. [`lint_query`] checks a draft against the declared facts
//! (mirrors `kumosql.column_docs`, `column_docs_files`, `column_lint` and `column_meaning`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use indexmap::IndexMap;
use kumosql_sql::ast::{BinaryOperator, Expr, FunctionArg, Literal};
use kumosql_sql::js::JsValue;
use kumosql_sql::printer::expr_to_sql;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PipelineError, Result};
use crate::includes_eval::Includes;
use crate::js_tokens::{self, TokenKind};
use crate::pipeline::{Pipeline, UnreadDoc};
use crate::types::{ColumnDocs, ColumnRef, LineageStatus, Transform};

/// The declared attributes.
pub const ATTRIBUTES: &[&str] = &["description", "timezone", "unit", "scale"];
/// A declared value is clipped to this many characters.
pub const MAX_VALUE: usize = 400;

/// A declared value as one line of text, or `None` when empty.
pub fn clean(text: &str) -> Option<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        None
    } else {
        Some(joined.chars().take(MAX_VALUE).collect())
    }
}

/// Why a JavaScript expression is not a plain string, in words (never the expression itself).
pub fn why(expression: &str) -> String {
    let text = expression.trim();
    let ident_path =
        Regex::new(r"^[A-Za-z_$][\w$]*(\s*\.\s*[A-Za-z_$][\w$]*)*$").expect("valid regex");
    if text.starts_with('`') && text.contains("${") {
        "a template string with a variable (${...})".into()
    } else if ident_path.is_match(text) {
        "a variable or property reference".into()
    } else if text.starts_with("...") {
        "a spread (...) of another object".into()
    } else if text.contains('(') {
        "a function call".into()
    } else if text.contains('?') {
        "a conditional expression".into()
    } else if text.contains('+') {
        "a string built with +".into()
    } else {
        "not a plain string literal".into()
    }
}

/// `(column, attribute, reason)`: column `""` is the whole block, attribute `meaning` any of them.
pub type Unread = (String, String, String);

/// A dotted name such as `docs.order_id`: names only, so it may be quoted in a report.
fn is_reference(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z_$][\w$]*(\s*\.\s*[A-Za-z_$][\w$]*)+$").expect("valid regex")
    })
    .is_match(text)
}

/// [`why`] for an unread column value, naming the reference when it is one.
fn unread_reason(expression: &str) -> String {
    let text = expression.trim();
    if is_reference(text) {
        format!("{} ({text})", why(text))
    } else {
        why(text)
    }
}

/// Whether JavaScript `source` may bind `name` to something other than the `includes/` module:
/// the name is used anywhere but as the root of a property read or as an object key.
fn may_rebind(source: &str, name: &str) -> bool {
    let tokens: Vec<_> = js_tokens::tokens(source, 0)
        .into_iter()
        .filter(|t| !matches!(t.kind, TokenKind::Space | TokenKind::Comment))
        .collect();
    let text = |i: usize| tokens.get(i).map_or("", |t| &source[t.start..t.end]);
    let dot = |i: usize| matches!(text(i), "." | "?.");
    tokens.iter().enumerate().any(|(i, t)| {
        // a string over several lines means the text was not split into tokens correctly
        if t.unterminated || (t.kind == TokenKind::String && text(i).contains('\n')) {
            return true;
        }
        if t.kind != TokenKind::Name || text(i) != name || (i > 0 && dot(i - 1)) {
            return false;
        }
        let mut after = i + 1;
        while dot(after) {
            after += 2;
        }
        // `name.x = ...` changes the module; a bare `name` may be a declaration or parameter
        text(after) == "=" || (after == i + 1 && !matches!(text(after), "[" | ":"))
    })
}

/// Put the text of each plain `includes/` reference (`docs.order_id`) of a `columns` block in its
/// place. `source` is the JavaScript that can see the block. What the include evaluator cannot
/// give as text stays an expression, and [`columns_from_js`] lists it as unread.
pub(crate) fn read_include_refs(columns: &mut JsValue, includes: &Includes, source: &str) {
    let read = |value: &mut JsValue| {
        let JsValue::Expression(expression) = value else {
            return;
        };
        let path = expression.trim();
        if !is_reference(path) {
            return;
        }
        let module = path.split('.').next().unwrap_or_default().trim();
        if !includes.has_module(module) || may_rebind(source, module) {
            return;
        }
        if let Some(Ok(text)) = includes.evaluate(path, &[]) {
            *value = JsValue::String(text);
        }
    };
    let JsValue::Object(map) = columns else {
        return;
    };
    for entry in map.values_mut() {
        match entry {
            JsValue::Object(fields) => {
                for attribute in ATTRIBUTES {
                    if let Some(value) = fields.get_mut(*attribute) {
                        read(value);
                    }
                }
            }
            other => read(other),
        }
    }
}

/// Read a `columns` block (`{col: "text", col: {description, timezone, unit, scale}}`).
pub fn columns_from_js(value: &JsValue) -> (ColumnDocs, Vec<Unread>) {
    let mut docs = ColumnDocs::new();
    let mut unread = Vec::new();
    let map = match value {
        JsValue::Object(map) => map,
        JsValue::Expression(e) => {
            return (
                docs,
                vec![(String::new(), "meaning".into(), unread_reason(e))],
            )
        }
        _ => return (docs, unread),
    };
    for (name, entry) in map {
        match entry {
            JsValue::String(s) => {
                if let Some(text) = clean(s) {
                    docs.insert(
                        name.clone(),
                        IndexMap::from([("description".to_string(), text)]),
                    );
                }
            }
            JsValue::Object(fields) => {
                let mut found = IndexMap::new();
                for attribute in ATTRIBUTES {
                    match fields.get(*attribute) {
                        Some(JsValue::String(s)) => {
                            if let Some(text) = clean(s) {
                                found.insert(attribute.to_string(), text);
                            }
                        }
                        Some(JsValue::Expression(e)) => {
                            unread.push((name.clone(), attribute.to_string(), unread_reason(e)))
                        }
                        _ => {}
                    }
                }
                if !found.is_empty() {
                    docs.insert(name.clone(), found);
                }
            }
            JsValue::Expression(e) => {
                unread.push((name.clone(), "meaning".into(), unread_reason(e)))
            }
            _ => {}
        }
    }
    (docs, unread)
}

/// The columns of one compiled-graph entry: `actionDescriptor.columns` (a list of `{path,
/// description}`) or a `columns` mapping. A path longer than one name (a struct field) is not read.
pub fn compiled_columns(item: &Value) -> (ColumnDocs, Vec<Unread>) {
    let mut docs = ColumnDocs::new();
    let mut unread = Vec::new();
    let blocks = [
        item.get("actionDescriptor").and_then(|d| d.get("columns")),
        item.get("columns"),
    ];
    let entry_attributes = |value: &Value| -> IndexMap<String, String> {
        match value {
            Value::String(s) => clean(s)
                .map(|t| IndexMap::from([("description".to_string(), t)]))
                .unwrap_or_default(),
            Value::Object(map) => ATTRIBUTES
                .iter()
                .filter_map(|a| {
                    map.get(*a)
                        .and_then(Value::as_str)
                        .and_then(clean)
                        .map(|t| (a.to_string(), t))
                })
                .collect(),
            _ => IndexMap::new(),
        }
    };
    for block in blocks.into_iter().flatten() {
        match block {
            Value::Object(map) => {
                for (name, value) in map {
                    let found = entry_attributes(value);
                    if !found.is_empty() {
                        docs.entry(name.clone()).or_default().extend(found);
                    } else if !value.is_null() && !value.is_string() && !value.is_object() {
                        unread.push((
                            name.clone(),
                            "description".into(),
                            "the declared value is not text".into(),
                        ));
                    }
                }
            }
            Value::Array(items) => {
                for entry in items {
                    let Some(path) = entry.get("path").and_then(Value::as_array) else {
                        continue;
                    };
                    let parts: Vec<&str> = path.iter().filter_map(Value::as_str).collect();
                    if parts.is_empty() || parts.len() != path.len() {
                        continue;
                    }
                    if parts.len() > 1 {
                        unread.push((
                            parts[0].to_string(),
                            "description".into(),
                            "a description for a field inside the column is not read".into(),
                        ));
                        continue;
                    }
                    let found = entry_attributes(entry);
                    if !found.is_empty() {
                        docs.entry(parts[0].to_string()).or_default().extend(found);
                    }
                }
            }
            _ => {}
        }
    }
    (docs, unread)
}

/// What the loaders collect while reading a project.
#[derive(Debug, Clone, Default)]
pub struct ColumnBook {
    pub docs: BTreeMap<String, ColumnDocs>,
    pub sources: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,
    pub unread: BTreeMap<String, Vec<UnreadDoc>>,
}

impl ColumnBook {
    /// Remember one reading for table `key` (it replaces an earlier one). `label` is the origin
    /// when not the plain `columns config` of a `.sqlx` file.
    pub fn keep(&mut self, key: &str, read: (ColumnDocs, Vec<Unread>), file: &str, label: &str) {
        if key.is_empty() {
            return;
        }
        self.docs.remove(key);
        self.sources.remove(key);
        self.unread.remove(key);
        let (found, unread) = read;
        if !found.is_empty() {
            if !label.is_empty() {
                self.sources.insert(
                    key.to_string(),
                    found
                        .iter()
                        .map(|(c, attrs)| {
                            (
                                c.clone(),
                                attrs
                                    .keys()
                                    .map(|a| (a.clone(), label.to_string()))
                                    .collect(),
                            )
                        })
                        .collect(),
                );
            }
            self.docs.insert(key.to_string(), found);
        }
        if !unread.is_empty() {
            self.unread.insert(
                key.to_string(),
                unread
                    .into_iter()
                    .map(|(column, attribute, reason)| UnreadDoc {
                        column,
                        attribute,
                        reason,
                        file: file.to_string(),
                    })
                    .collect(),
            );
        }
    }
}

// ------------------------------------------------------------------------ sidecar

/// The sidecar's content checked: `"table.column"` to attributes with text values.
pub fn check_attributes(raw: &Value) -> Result<BTreeMap<String, IndexMap<String, String>>> {
    let Some(map) = raw.as_object() else {
        return Err(PipelineError::Invalid(
            "the column attributes file must be an object such as {\"orders.created_at\": {\"timezone\": \"UTC\"}}".into(),
        ));
    };
    let short = |s: &str| s.chars().take(60).collect::<String>();
    let mut found = BTreeMap::new();
    for (key, value) in map {
        if !key.trim_matches('`').contains('.') {
            return Err(PipelineError::Invalid(format!(
                "{:?} must name a column as table.column",
                short(key)
            )));
        }
        let Some(attributes) = value.as_object().filter(|m| !m.is_empty()) else {
            return Err(PipelineError::Invalid(format!(
                "{:?} must map attributes ({}) to text",
                short(key),
                ATTRIBUTES.join(", ")
            )));
        };
        let mut out = IndexMap::new();
        for (name, item) in attributes {
            if !ATTRIBUTES.contains(&name.as_str()) {
                return Err(PipelineError::Invalid(format!(
                    "{:?}: unknown attribute {:?} (use {})",
                    short(key),
                    name.chars().take(30).collect::<String>(),
                    ATTRIBUTES.join(", ")
                )));
            }
            let Some(text) = item.as_str().and_then(clean) else {
                return Err(PipelineError::Invalid(format!(
                    "{:?}: {name} must be text",
                    short(key)
                )));
            };
            out.insert(name.clone(), text);
        }
        found.insert(key.trim().trim_matches('`').to_string(), out);
    }
    Ok(found)
}

/// Read a sidecar file (`.json`, `.yaml` or `.yml`).
pub fn read_attributes_file(path: &Path) -> Result<BTreeMap<String, IndexMap<String, String>>> {
    let bytes = kumosql_core::fs_paths::read(path).map_err(|_| {
        PipelineError::Invalid("the column attributes file could not be read".into())
    })?;
    let text = crate::types::decode_text(&bytes);
    let is_yaml = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));
    let raw: Value = if is_yaml {
        let value: serde_yaml::Value = serde_yaml::from_str(&text).map_err(|_| {
            PipelineError::Invalid("the column attributes file is not valid YAML".into())
        })?;
        serde_json::to_value(value)?
    } else {
        serde_json::from_str(&text).map_err(|_| {
            PipelineError::Invalid("the column attributes file is not valid JSON".into())
        })?
    };
    check_attributes(&raw)
}

fn resolve_table_text(pipeline: &Pipeline, text: &str) -> Option<String> {
    let name = text.trim().trim_matches('`');
    let known: BTreeSet<&String> = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .collect();
    if let Some(k) = known.iter().find(|k| k.eq_ignore_ascii_case(name)) {
        return Some((*k).clone());
    }
    if let Some(resolved) = pipeline.resolve(name) {
        return Some(resolved);
    }
    let parts = name.split('.').count();
    let lower = name.to_lowercase();
    let tails: Vec<&&String> = known
        .iter()
        .filter(|k| {
            let kp: Vec<String> = k.to_lowercase().split('.').map(str::to_string).collect();
            kp.len() >= parts && kp[kp.len() - parts..].join(".") == lower
        })
        .collect();
    (tails.len() == 1).then(|| (*tails[0]).clone())
}

/// Merge sidecar declarations into `pipeline.column_docs` (they replace the config's per attribute).
/// A declaration for an unknown table or column cannot apply: it is left out, named in the returned
/// notes and added as a `column_attributes_unmatched` diagnostic.
pub fn apply_attributes(
    pipeline: &mut Pipeline,
    declared: &BTreeMap<String, IndexMap<String, String>>,
) -> Vec<String> {
    let mut notes = Vec::new();
    let mut updates: Vec<(String, String, IndexMap<String, String>)> = Vec::new();
    for (text, attributes) in declared {
        let Some((table_text, column)) = text.rsplit_once('.') else {
            continue;
        };
        let Some(key) = resolve_table_text(pipeline, table_text) else {
            notes.push(format!(
                "{text}: no table of the project matches {table_text:?}, or several do"
            ));
            continue;
        };
        let outputs: Vec<String> = if pipeline.models.contains_key(&key) {
            pipeline.output_columns(&key)
        } else {
            pipeline
                .source_schema
                .get(&key)
                .map(|c| c.keys().cloned().collect())
                .unwrap_or_default()
        };
        let known: Vec<&String> = outputs.iter().filter(|c| c.as_str() != "*").collect();
        let name = known
            .iter()
            .find(|c| c.eq_ignore_ascii_case(column))
            .map(|c| (*c).clone());
        if !known.is_empty() && name.is_none() && !outputs.iter().any(|c| c == "*") {
            notes.push(format!(
                "{text}: {} has no column {column:?}",
                key.rsplit('.').next().unwrap_or(&key)
            ));
            continue;
        }
        updates.push((
            key,
            name.unwrap_or_else(|| column.to_string()),
            attributes.clone(),
        ));
    }
    for (key, column, attributes) in updates {
        let entry = pipeline
            .column_docs
            .entry(key.clone())
            .or_default()
            .entry(column.clone())
            .or_default();
        for (a, v) in &attributes {
            entry.insert(a.clone(), v.clone());
        }
        let labels = pipeline
            .column_doc_sources
            .entry(key)
            .or_default()
            .entry(column)
            .or_default();
        for a in attributes.keys() {
            labels.insert(a.clone(), "column attributes file".into());
        }
    }
    for note in &notes {
        pipeline
            .diagnostics
            .push(crate::types::PipelineDiagnostic::new(
                "",
                "column_attributes_unmatched",
                note.clone(),
            ));
    }
    notes
}

// ------------------------------------------------------------------------ Markdown docs

/// Markdown files read at most.
pub const MAX_DOC_FILES: usize = 2000;
/// Bytes per Markdown file read at most.
pub const MAX_DOC_BYTES: u64 = 1_000_000;
const SKIP_DIRS: &[&str] = &["node_modules", ".git", ".venv", "venv", "__pycache__"];

/// The first time zone a description mentions (`UTC`, `local time`, an IANA name), or `""`.
pub fn zone_hint(text: &str) -> String {
    let zone = Regex::new(r"(?i)\b(UTC|GMT)\b|\blocal time\b|\b(?:America|Europe|Asia|Australia|Africa|Pacific|Atlantic)/[A-Za-z_]+(?:/[A-Za-z_]+)?")
        .expect("valid regex");
    match zone.find(text) {
        Some(m) => {
            let found = m.as_str();
            if found.eq_ignore_ascii_case("utc") || found.eq_ignore_ascii_case("gmt") {
                found.to_uppercase()
            } else {
                found.to_string()
            }
        }
        None => String::new(),
    }
}

fn md_cells(line: &str) -> Vec<String> {
    let mut text = line.trim();
    if let Some(rest) = text.strip_prefix('|') {
        text = rest;
    }
    if text.ends_with('|') && !text.ends_with("\\|") {
        text = &text[..text.len() - 1];
    }
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            current.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(current.split_whitespace().collect::<Vec<_>>().join(" "));
            current = String::new();
        } else {
            current.push(c);
        }
    }
    cells.push(current.split_whitespace().collect::<Vec<_>>().join(" "));
    cells
}

fn md_plain(text: &str) -> String {
    let br = Regex::new(r"(?i)<br\s*/?>").expect("valid regex");
    let link = Regex::new(r"\[([^\]]*)\]\([^)]*\)").expect("valid regex");
    let text = br.replace_all(text, " ");
    let text = link.replace_all(&text, "$1");
    text.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `(table name candidates, column, description)` for every row of every column table of one page.
/// The candidates are the names in the headings above the table (nearest first), then `stem`.
pub fn parse_page(text: &str, stem: &str) -> Vec<(Vec<String>, String, String)> {
    let heading = Regex::new(r"^\s{0,3}#{1,6}\s+(.*?)\s*#*\s*$").expect("valid regex");
    let separator =
        Regex::new(r"^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$").expect("valid regex");
    let lines: Vec<&str> = text.lines().collect();
    let mut headings: Vec<String> = Vec::new();
    let mut rows = Vec::new();
    let mut fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            fence = !fence;
        } else if !fence {
            if let Some(h) = heading.captures(line) {
                headings.push(md_plain(&h[1]));
            } else if line.contains('|') && i + 1 < lines.len() && separator.is_match(lines[i + 1])
            {
                let header: Vec<String> = md_cells(line)
                    .iter()
                    .map(|c| md_plain(c).to_lowercase())
                    .collect();
                let name_col = header.iter().position(|c| {
                    [
                        "column",
                        "columns",
                        "field",
                        "name",
                        "column name",
                        "field name",
                    ]
                    .contains(&c.as_str())
                });
                let text_col = header.iter().position(|c| {
                    [
                        "description",
                        "meaning",
                        "notes",
                        "note",
                        "comment",
                        "definition",
                        "details",
                    ]
                    .contains(&c.as_str())
                });
                let mut j = i + 2;
                while j < lines.len() && lines[j].contains('|') {
                    if let (Some(n), Some(t)) = (name_col, text_col) {
                        let cells = md_cells(lines[j]);
                        if let (Some(name), Some(description)) = (cells.get(n), cells.get(t)) {
                            let name = md_plain(name);
                            let description = md_plain(description);
                            if !name.is_empty() && !description.is_empty() {
                                let mut candidates: Vec<String> =
                                    headings.iter().rev().cloned().collect();
                                if !stem.is_empty() {
                                    candidates.push(stem.to_string());
                                }
                                rows.push((candidates, name, description));
                            }
                        }
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    rows
}

/// What applying Markdown docs did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsReport {
    pub files: usize,
    /// Descriptions used.
    pub used: usize,
    /// Rows whose table matched no project table (or several).
    pub unmatched: usize,
    /// Columns two files describe (the first in path order is kept).
    pub conflicts: Vec<String>,
    /// `table.column` -> a zone a description mentions (not a declaration).
    pub zone_hints: BTreeMap<String, String>,
}

/// Every `.md` file under `folder` as `(relative posix path, text)`, symlinks and big files skipped.
pub fn markdown_files(folder: &Path, suffix: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(folder)
        .follow_links(false)
        .sort_by_file_name();
    for entry in walker
        .into_iter()
        .filter_entry(|e| {
            !e.file_type().is_dir()
                || !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref())
        })
        .flatten()
    {
        if out.len() >= MAX_DOC_FILES {
            break;
        }
        if !entry.file_type().is_file() || entry.path_is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !name.ends_with(suffix) {
            continue;
        }
        if entry
            .metadata()
            .map(|m| m.len() > MAX_DOC_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(bytes) = kumosql_core::fs_paths::read(entry.path()) else {
            continue;
        };
        let relative = entry
            .path()
            .strip_prefix(folder)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        out.push((relative, crate::types::decode_text(&bytes)));
    }
    out
}

/// Apply Markdown column docs (lowest priority: a declared description is never replaced).
pub fn apply_markdown_docs(pipeline: &mut Pipeline, pages: &[(String, String)]) -> DocsReport {
    let mut report = DocsReport {
        files: pages.len(),
        ..DocsReport::default()
    };
    let mut from_docs: BTreeSet<(String, String)> = BTreeSet::new();
    let backtick = Regex::new(r"`([^`]+)`").expect("valid regex");
    for (path, text) in pages {
        let stem = Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        for (candidates, column, description) in parse_page(text, &stem) {
            let key = candidates.iter().find_map(|c| {
                let backticked = backtick.captures(c).map(|m| m[1].to_string());
                backticked
                    .and_then(|b| resolve_table_text(pipeline, &b))
                    .or_else(|| resolve_table_text(pipeline, c))
            });
            let Some(key) = key else {
                report.unmatched += 1;
                continue;
            };
            let hint = zone_hint(&description);
            if !hint.is_empty() {
                report.zone_hints.insert(format!("{key}.{column}"), hint);
            }
            let id = (key.clone(), column.to_lowercase());
            let docs = pipeline.column_docs.entry(key.clone()).or_default();
            let existing = docs
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(&column))
                .map(|(c, _)| c.clone());
            let name = existing.unwrap_or_else(|| column.clone());
            let attributes = docs.entry(name.clone()).or_default();
            if attributes.contains_key("description") {
                if from_docs.contains(&id) {
                    report.conflicts.push(format!("{key}.{column}"));
                }
                continue;
            }
            if let Some(text) = clean(&description) {
                attributes.insert("description".into(), text);
                from_docs.insert(id);
                report.used += 1;
                pipeline
                    .column_doc_sources
                    .entry(key)
                    .or_default()
                    .entry(name)
                    .or_default()
                    .insert("description".into(), format!("docs {path}"));
            }
        }
    }
    report
}

// ------------------------------------------------------------------------ facts along lineage

/// A declared attribute of a column, carried back along plain copies (a passthrough or rename of
/// one source column takes that column's declaration). `(value, table.column it was declared on)`.
pub fn declared(
    pipeline: &Pipeline,
    column: &ColumnRef,
    attribute: &str,
) -> Option<(String, String)> {
    let mut current = column.root();
    for _ in 0..32 {
        if let Some(docs) = pipeline.column_docs.get(&current.table) {
            if let Some((_, attrs)) = docs
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(&current.column))
            {
                if let Some(v) = attrs.get(attribute) {
                    return Some((v.clone(), current.to_string()));
                }
            }
        }
        let record = pipeline.explain_lineage().get(&current)?;
        if record.status != LineageStatus::Traced
            || !matches!(record.transform, Transform::Passthrough | Transform::Rename)
            || record.sources.len() != 1
        {
            return None;
        }
        current = record.sources.iter().next()?.root();
    }
    None
}

/// Whether a scale text means percent (`0-100`, `percent`, `%`).
pub fn is_percent_scale(text: &str) -> bool {
    let re =
        Regex::new(r"(?i)^0\s*(?:-|–|to|\.\.\.?)\s*100(?:\s*%)?$|^(?:percent|percentage|pct|%)$")
            .expect("valid regex");
    re.is_match(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

// ------------------------------------------------------------------------ lint

/// One lint finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFinding {
    /// `zones`, `time_zone_default` or `scale`.
    pub rule: String,
    pub message: String,
    /// The SQL the finding is about.
    pub at: String,
}

/// Findings, and what could not be checked (never passed silently).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintReport {
    pub findings: Vec<LintFinding>,
    pub not_checked: Vec<(String, String)>,
}

const COARSE_UNITS: &[&str] = &["DAY", "WEEK", "MONTH", "QUARTER", "YEAR"];

/// Lint a draft query against the declared column facts:
///
/// * `zones`: a comparison, difference or `BETWEEN` of two columns whose declared time zones
///   differ (an undeclared side is listed under `not_checked`);
/// * `time_zone_default`: `CURRENT_DATE()`, `CURRENT_DATETIME()`, `DATE(ts)`, `DATETIME(ts)` and
///   `TIMESTAMP_TRUNC(ts, DAY|...)` with no zone silently use UTC;
/// * `scale`: a column declared on a 0-100 scale multiplied or divided by 100.
pub fn lint_query(pipeline: &Pipeline, sql: &str) -> LintReport {
    let mut report = LintReport::default();
    let draft = match pipeline.trace_sql(sql) {
        Ok(d) => d,
        Err(_) => {
            report.not_checked.push((
                "time zone and scale lint".into(),
                "not checked: the draft could not be read".into(),
            ));
            return report;
        }
    };
    let mut linter = Linter {
        pipeline,
        draft: &draft,
        report: &mut report,
        seen: BTreeSet::new(),
    };
    // the walk visits the boxed query's own nodes: their addresses are the probe keys
    kumosql_sql::ast::walk_query(&draft.query, &mut linter);
    report
}

struct Linter<'a> {
    pipeline: &'a Pipeline,
    draft: &'a crate::pipeline::DraftTrace,
    report: &'a mut LintReport,
    seen: BTreeSet<String>,
}

impl Linter<'_> {
    fn origin(&self, expr: &Expr) -> Option<ColumnRef> {
        let probe = self.draft.probe(expr.unnested())?;
        if probe.unknown.is_some()
            || probe.sources.len() != 1
            || !matches!(probe.transform, Transform::Passthrough | Transform::Rename)
        {
            return None;
        }
        probe.sources.iter().next().cloned()
    }

    fn zones(&mut self, expr: &Expr) {
        let pairs: Vec<(&Expr, &Expr)> = match expr {
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Minus,
                right,
            } => {
                vec![(left.as_ref(), right.as_ref())]
            }
            Expr::Between {
                expr: e, low, high, ..
            } => vec![(e.as_ref(), low.as_ref()), (e.as_ref(), high.as_ref())],
            Expr::Function(f)
                if matches!(
                    f.upper_name().as_str(),
                    "TIMESTAMP_DIFF" | "DATETIME_DIFF" | "DATE_DIFF" | "TIME_DIFF"
                ) =>
            {
                match (f.args.first(), f.args.get(1)) {
                    (Some(FunctionArg::Expr(a)), Some(FunctionArg::Expr(b))) => vec![(a, b)],
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        };
        for (left, right) in pairs {
            let (Some(a), Some(b)) = (self.origin(left), self.origin(right)) else {
                continue;
            };
            let text = format!("{} vs {}", expr_to_sql(left), expr_to_sql(right));
            if !self.seen.insert(text.clone()) {
                continue;
            }
            match (
                declared(self.pipeline, &a, "timezone"),
                declared(self.pipeline, &b, "timezone"),
            ) {
                (Some((za, wa)), Some((zb, wb))) if !za.eq_ignore_ascii_case(&zb) => {
                    self.report.findings.push(LintFinding {
                        rule: "zones".into(),
                        message: format!(
                            "compares {wa} ({za}) with {wb} ({zb}): the declared time zones differ"
                        ),
                        at: expr_to_sql(expr),
                    })
                }
                (Some(_), Some(_)) => {}
                (za, zb) => {
                    if za.is_some() || zb.is_some() || looks_temporal(&a) || looks_temporal(&b) {
                        self.report
                            .not_checked
                            .push((text, "a side has no declared time zone".into()));
                    }
                }
            }
        }
    }

    fn default_zone(&mut self, expr: &Expr) {
        let Expr::Function(f) = expr else { return };
        let name = f.upper_name();
        let args: Vec<&Expr> = f
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                _ => None,
            })
            .collect();
        let defaulted = match name.as_str() {
            "CURRENT_DATE" | "CURRENT_DATETIME" | "CURRENT_TIME" => args.is_empty(),
            "DATE" | "DATETIME" | "TIME" => {
                args.len() == 1 && self.origin(args[0]).is_some_and(|o| looks_temporal(&o))
            }
            "TIMESTAMP_TRUNC" => {
                args.len() == 2
                    && matches!(args[1].unnested(), Expr::Identifier(i) if COARSE_UNITS.contains(&i.value.to_uppercase().as_str()))
            }
            _ => false,
        };
        if defaulted {
            self.report.findings.push(LintFinding {
                rule: "time_zone_default".into(),
                message: format!("{name} with no time zone uses UTC; pass the zone (for example 'America/New_York') if another is meant"),
                at: expr_to_sql(expr),
            });
        }
    }

    fn scale(&mut self, expr: &Expr) {
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Multiply | BinaryOperator::Divide,
            right,
        } = expr
        else {
            return;
        };
        for (column, other) in [
            (left.as_ref(), right.as_ref()),
            (right.as_ref(), left.as_ref()),
        ] {
            if !is_hundred(other) {
                continue;
            }
            let Some(origin) = self.origin(column) else {
                continue;
            };
            match declared(self.pipeline, &origin, "scale") {
                Some((scale, where_)) if is_percent_scale(&scale) => self.report.findings.push(LintFinding {
                    rule: "scale".into(),
                    message: format!("{where_} is declared on a {scale} scale; scaling it by 100 again changes its meaning"),
                    at: expr_to_sql(expr),
                }),
                Some(_) => {}
                None => self.report.not_checked.push((expr_to_sql(expr), format!("{origin} has no declared scale"))),
            }
        }
    }
}

impl kumosql_sql::ast::Visitor for Linter<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        self.zones(expr);
        self.default_zone(expr);
        self.scale(expr);
    }
}

fn looks_temporal(column: &ColumnRef) -> bool {
    let name = column.column.to_lowercase();
    ["_at", "_ts", "time", "timestamp", "_date", "date", "_dt"]
        .iter()
        .any(|s| name.ends_with(s))
}

fn is_hundred(expr: &Expr) -> bool {
    match expr.unnested() {
        Expr::Literal(Literal::Int(v)) => v == "100",
        Expr::Literal(Literal::Float(v)) => v.parse::<f64>().is_ok_and(|f| f == 100.0),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_js_columns_and_reports_computed() {
        let (value, _) = kumosql_sql::js::parse_lenient(
            r#"{a: "Order id", b: {description: "When", timezone: "UTC", unit: `${u}`}, c: someVar}"#,
            0,
        )
        .unwrap();
        let (docs, unread) = columns_from_js(&value);
        assert_eq!(docs["a"]["description"], "Order id");
        assert_eq!(docs["b"]["timezone"], "UTC");
        assert!(unread
            .iter()
            .any(|(c, a, r)| c == "b" && a == "unit" && r.contains("template")));
        assert!(unread
            .iter()
            .any(|(c, _, r)| c == "c" && r.contains("variable")));
    }

    #[test]
    fn compiled_columns_skip_struct_fields() {
        let item = json!({"actionDescriptor": {"columns": [{"path": ["a"], "description": "x"}, {"path": ["s", "f"], "description": "y"}]}});
        let (docs, unread) = compiled_columns(&item);
        assert_eq!(docs["a"]["description"], "x");
        assert_eq!(unread.len(), 1);
    }

    #[test]
    fn sidecar_is_checked() {
        assert!(check_attributes(&json!({"orders": {"timezone": "UTC"}})).is_err());
        assert!(check_attributes(&json!({"orders.ts": {"zone": "UTC"}})).is_err());
        assert!(check_attributes(&json!({"orders.ts": {"timezone": 3}})).is_err());
        let ok = check_attributes(&json!({"`orders.ts`": {"timezone": " UTC "}})).unwrap();
        assert_eq!(ok["orders.ts"]["timezone"], "UTC");
    }

    #[test]
    fn markdown_pages_and_hints() {
        let page = "# Tables\n\n## orders_summary\n\n| Column | Type | Description |\n| --- | --- | --- |\n| `created_at` | TIMESTAMP | When the order was placed (UTC). |\n| id | INT64 | **Key** |\n\n```\n| not | a | table |\n```\n";
        let rows = parse_page(page, "file");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0[0], "orders_summary");
        assert_eq!(rows[0].1, "created_at");
        assert_eq!(zone_hint(&rows[0].2), "UTC");
        assert_eq!(zone_hint("in America/New_York time"), "America/New_York");
        assert!(is_percent_scale("0-100"));
        assert!(is_percent_scale("percent"));
        assert!(!is_percent_scale("0-1"));
    }
}
