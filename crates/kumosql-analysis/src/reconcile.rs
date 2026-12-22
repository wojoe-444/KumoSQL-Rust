//! Reconcile two tables by key in one read-only query: every row matches, is explained by a named
//! rule, or is unexplained.
//!
//! The two sides are joined on the key (`FULL OUTER JOIN`). A joined row *matches* when both
//! sides have it and every compared column agrees, NULL-safely (two NULLs agree; a NULL and a value
//! differ). Floating-point columns agree within a tolerance ([`DEFAULT_FLOAT_RELATIVE`] of the
//! larger value, at least [`DEFAULT_FLOAT_ABSOLUTE`]; NaN agrees with NaN and an infinity only with
//! the same infinity); other columns, and anything inside a STRUCT or an array, must be equal
//! (compared as JSON text, with STRUCT fields rebuilt in one order when only their order differs).
//! Any other row (only on the left, only on the right, or a column differs) is tested against the
//! known-difference rules of [`crate::reconcile_rules`] in order: the first rule whose predicate
//! holds explains it, and a row no rule explains is *unexplained*. All of it, with per-column and
//! per-rule counts, is one SQL query.
//!
//! Sample keys are off by default because key values can be sensitive: with
//! `include_samples: false` no key value is selected or returned. With it on, up to
//! `sample_limit` keys of *unexplained* rows are returned per kind.
//!
//! [`check_rules`] re-runs the rules on current data in one query and flags a rule that no longer
//! explains any row, or that explains far more rows than when it was verified.
//!
//! Every generated query passes [`kumosql_sql::validate_generated_readonly_query`] (its
//! 500,000-character limit included) before it runs: a comparison too wide for it is refused with
//! a message that says how to narrow it, never sent unchecked. Untrusted user SQL inputs still
//! keep the stricter [`kumosql_sql::validation::MAX_READONLY_QUERY_CHARS`] limit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use kumosql_sql::ast::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::data_profile::{self, Executor, ProfileError};
use crate::known_differences::{
    AppliedEntry, KnownDifference, KnownDifferenceReport, KnownSet, MagnitudeCheck,
};
use crate::reconcile_rules::{self, KnownDiffRule, RuleError};
use crate::sqlutil;

mod schema_executor;
pub use schema_executor::SchemaExecutor;

pub const DEFAULT_SAMPLE_LIMIT: usize = 5;
pub const MAX_SAMPLE_LIMIT: usize = 100;
pub const DEFAULT_GROWTH_FACTOR: f64 = 2.0;
pub const DEFAULT_MIN_GROWTH: u64 = 10;
/// Two floats agree when they differ by at most `max(ABSOLUTE, RELATIVE x the larger magnitude)`.
pub const DEFAULT_FLOAT_RELATIVE: f64 = 1e-9;
pub const DEFAULT_FLOAT_ABSOLUTE: f64 = 1e-12;
pub const MAX_LABEL: usize = 200;
/// The column each side carries so the join can tell "no row" from "a row of NULLs".
pub const MARKER: &str = "kumo_in";
const NARROW: &str =
    "Compare fewer columns (--ignore), leave sample keys off, or shorten the --left/--right SQL";

/// The comparison cannot be made; the message says what to change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReconcileError {
    #[error("{0}")]
    Invalid(String),
    /// A BigQuery dry run estimated more bytes than the cap allows; nothing was run.
    #[error("{0}")]
    ByteCapExceeded(String),
    #[error("{0}")]
    Rule(#[from] RuleError),
}

fn invalid(text: impl Into<String>) -> ReconcileError {
    ReconcileError::Invalid(text.into())
}

impl From<ProfileError> for ReconcileError {
    fn from(e: ProfileError) -> Self {
        match e {
            ProfileError::ByteCapExceeded(m) => ReconcileError::ByteCapExceeded(m),
            ProfileError::Invalid(m) | ProfileError::Stopped(m) => ReconcileError::Invalid(m),
        }
    }
}

fn ident(name: &str) -> Result<String, ReconcileError> {
    kumosql_sql::quote_backtick_ident_strict(name).map_err(|_| {
        invalid("a column name with a backtick, backslash or line break cannot be compared")
    })
}

fn q(name: &str) -> String {
    kumosql_sql::quote_backtick_ident_escaped(name)
}

fn readonly(sql: &str, what: &str) -> Result<(), ReconcileError> {
    readonly_with(sql, what, NARROW)
}

/// The check every generated query KumoSQL runs passes, with its length limit stated plainly (and
/// `narrow`, how to shorten the query) when that is what fails.
pub(crate) fn readonly_with(sql: &str, what: &str, narrow: &str) -> Result<(), ReconcileError> {
    let chars = sql.chars().count();
    let max = kumosql_sql::validation::MAX_GENERATED_READONLY_QUERY_CHARS;
    if chars > max {
        return Err(invalid(format!(
            "{what} would be {chars} characters, over the {}-character limit for a generated read-only query. {narrow}",
            crate::join_sql::thousands(max as u64)
        )));
    }
    kumosql_sql::validate_generated_readonly_query(sql)
        .map_err(|e| invalid(format!("{what} is not one read-only query: {e}")))
}

// ------------------------------------------------------------------ columns

/// One output column of a side: its name, type text, whether it is an array, and a STRUCT's
/// fields, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Column {
    pub name: String,
    pub r#type: String,
    pub repeated: bool,
    pub fields: Vec<Column>,
}

impl Column {
    pub fn new(name: &str, ty: &str) -> Self {
        Column {
            name: name.into(),
            r#type: ty.into(),
            repeated: false,
            fields: Vec::new(),
        }
    }

    /// An array, STRUCT, JSON, GEOGRAPHY or map: compared as one whole value.
    pub fn complex(&self) -> bool {
        let text = self.r#type.trim().to_uppercase();
        self.repeated
            || !self.fields.is_empty()
            || [
                "ARRAY",
                "STRUCT",
                "RECORD",
                "JSON",
                "GEOGRAPHY",
                "RANGE",
                "MAP",
                "UNION",
                "LIST",
            ]
            .iter()
            .any(|p| text.starts_with(p))
            || text.ends_with(']')
    }

    pub fn is_float(&self) -> bool {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re =
            RE.get_or_init(|| Regex::new(r"^(FLOAT\d*|DOUBLE( PRECISION)?|REAL)$").expect("regex"));
        let base = self
            .r#type
            .split('(')
            .next()
            .unwrap_or("")
            .trim()
            .to_uppercase();
        !self.complex() && re.is_match(&base)
    }

    pub fn numeric(&self) -> bool {
        !self.complex() && data_profile::classify(&self.r#type) == "numeric"
    }

    pub fn floats_inside(&self) -> bool {
        if !self.complex() {
            return false;
        }
        if !self.fields.is_empty() {
            return self
                .fields
                .iter()
                .any(|f| f.is_float() || f.floats_inside());
        }
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"(?i)\b(FLOAT\d*|DOUBLE|REAL)\b").expect("regex"))
            .is_match(&self.r#type)
    }
}

fn from_node(node: &data_profile::Node) -> Column {
    Column {
        name: node.name.clone(),
        r#type: node.r#type.clone(),
        repeated: node.repeated,
        fields: node.children.iter().flatten().map(from_node).collect(),
    }
}

fn eval_type_text(t: &kumosql_eval::EvalType) -> (String, bool, Vec<Column>) {
    use kumosql_eval::EvalType as T;
    match t {
        T::Array(inner) => {
            let (ty, _, fields) = eval_type_text(inner);
            (ty, true, fields)
        }
        T::Struct(fields) => (
            "STRUCT".into(),
            false,
            fields
                .iter()
                .enumerate()
                .map(|(i, (n, ft))| {
                    let (ty, rep, sub) = eval_type_text(ft);
                    Column {
                        name: n.clone().unwrap_or_else(|| format!("_field_{i}")),
                        r#type: ty,
                        repeated: rep,
                        fields: sub,
                    }
                })
                .collect(),
        ),
        other => (other.to_string(), false, Vec::new()),
    }
}

/// An executor that can also tell the columns of a `FROM` source.
pub trait ReconcileExecutor: Executor {
    /// The output columns of what follows `FROM` (a table or a parenthesized query).
    fn columns(&mut self, source: &str) -> Result<Vec<Column>, ReconcileError>;

    /// This executor as a plain [`Executor`]. Trait-object upcasting needs
    /// Rust 1.86, so the conversion is spelled out for the 1.80 MSRV.
    fn as_executor(&self) -> &dyn Executor;
}

impl ReconcileExecutor for data_profile::LocalExecutor {
    fn as_executor(&self) -> &dyn Executor {
        self
    }

    fn columns(&mut self, source: &str) -> Result<Vec<Column>, ReconcileError> {
        let sql = format!("SELECT * FROM {source} AS kumo_src LIMIT 0");
        readonly(&sql, "the column lookup")?;
        let names = self.result_columns(&sql)?;
        Ok(names)
    }
}

impl data_profile::LocalExecutor {
    fn result_columns(&mut self, sql: &str) -> Result<Vec<Column>, ReconcileError> {
        let result = self.evaluate_raw(sql).map_err(invalid)?;
        Ok(result
            .columns
            .iter()
            .enumerate()
            .map(|(i, (n, t))| {
                let (ty, repeated, fields) = eval_type_text(t);
                Column {
                    name: n.clone().unwrap_or_else(|| format!("_col{i}")),
                    r#type: ty,
                    repeated,
                    fields,
                }
            })
            .collect())
    }
}

impl ReconcileExecutor for data_profile::BigQueryExecutor<'_> {
    fn as_executor(&self) -> &dyn Executor {
        self
    }

    fn columns(&mut self, source: &str) -> Result<Vec<Column>, ReconcileError> {
        self.check_cap()?;
        let sql = format!("SELECT * FROM {source} AS kumo_src");
        readonly(&sql, "the column lookup")?;
        let result = kumosql_bq::dry_run(
            &sql,
            &self.project,
            self.location.as_deref(),
            self.transport,
            self.token,
        )
        .map_err(|e| invalid(format!("the column lookup failed: {e}")))?;
        if !result.ok {
            return Err(invalid(format!(
                "the column lookup failed: {}",
                result
                    .error_message
                    .unwrap_or_else(|| "BigQuery rejected the source".into())
            )));
        }
        fn convert(f: &kumosql_bq::Field) -> Column {
            Column {
                name: f.name.clone(),
                r#type: match f.field_type.to_uppercase().as_str() {
                    "INTEGER" => "INT64".into(),
                    "FLOAT" => "FLOAT64".into(),
                    "BOOLEAN" => "BOOL".into(),
                    "RECORD" => "STRUCT".into(),
                    other => other.into(),
                },
                repeated: f.mode.eq_ignore_ascii_case("REPEATED"),
                fields: f.fields.iter().map(convert).collect(),
            }
        }
        Ok(result.schema.iter().map(convert).collect())
    }
}

/// The `Node` form of a column list (for callers that hold data-profile schemas).
pub fn columns_from_nodes(nodes: &[data_profile::Node]) -> Vec<Column> {
    nodes.iter().map(from_node).collect()
}

// ------------------------------------------------------------------ inputs

/// An explicit input to reconciliation or a key check. Only [`Self::File`] reads a file.
/// Use [`Self::Table`] for names such as `demo.ds.sql` that the string API treats as paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSpec<'a> {
    /// One read-only query, validated before embedding it as a subquery.
    Query(&'a str),
    /// A name resolved and quoted by the executor.
    Table(&'a str),
    /// A caller-selected local UTF-8 `.sql` file.
    File(&'a Path),
}

impl<'a> InputSpec<'a> {
    /// Classify a legacy string without looking up tables or probing the filesystem.
    /// Leading SQL comments, `SELECT` and `WITH` take precedence over a `.sql` suffix.
    pub fn from_legacy(spec: &'a str) -> Self {
        let text = spec.trim();
        // The script lexer tolerates malformed input. Once a string looks like SQL,
        // validation errors must never send it back through path detection.
        // Bound classification work even when the full query exceeds the validator's limit.
        let prefix = text
            .char_indices()
            .nth(kumosql_sql::validation::MAX_READONLY_QUERY_CHARS)
            .map_or(text, |(end, _)| &text[..end]);
        let tokens = kumosql_sql::scripts::lex(prefix);
        let leading_comment = tokens.first().is_some_and(|token| token.start > 0);
        let query = tokens
            .iter()
            .find(|token| token.text != "(")
            .is_some_and(|token| matches!(token.up().as_str(), "SELECT" | "WITH"));
        if leading_comment || query || (!text.is_empty() && tokens.is_empty()) {
            Self::Query(text)
        } else if text.to_ascii_lowercase().ends_with(".sql") {
            Self::File(Path::new(text))
        } else {
            Self::Table(text)
        }
    }

    /// Resolve the input, using `flag` (e.g. `--left` or `TABLE`) in diagnostics.
    pub fn resolve(self, executor: &dyn Executor, flag: &str) -> Result<Input, ReconcileError> {
        match self {
            Self::Table(name) => {
                let table = name.trim().trim_matches('`');
                if table.is_empty() {
                    return Err(invalid(format!(
                        "{flag} needs a table name, a .sql file or a SELECT query"
                    )));
                }
                Ok(Input {
                    spec: table.into(),
                    kind: "table".into(),
                    source: executor.table_sql(table)?,
                    table: Some(table.into()),
                })
            }
            Self::Query(text) => Ok(Input {
                source: format!("(\n{}\n)", checked_query(text, flag)?),
                spec: label(text),
                kind: "query".into(),
                table: None,
            }),
            Self::File(path) => {
                let name = path.to_string_lossy();
                if !name.to_ascii_lowercase().ends_with(".sql") {
                    return Err(invalid(format!("{flag} needs a .sql file")));
                }
                let body = kumosql_core::fs_paths::read_to_string(path).map_err(|e| {
                    invalid(format!("{flag}: the SQL file {name} cannot be read ({e})"))
                })?;
                Ok(Input {
                    spec: label(&name),
                    kind: "file".into(),
                    source: format!(
                        "(\n{}\n)",
                        checked_query(body.trim_start_matches('\u{feff}'), flag)?
                    ),
                    table: None,
                })
            }
        }
    }
}

/// One side: what was given (shortened), its kind, and the SQL that follows `FROM`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    pub spec: String,
    /// `table`, `file` or `query`.
    pub kind: String,
    pub source: String,
    pub table: Option<String>,
}

fn label(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_LABEL {
        flat
    } else {
        format!("{}…", flat.chars().take(MAX_LABEL).collect::<String>())
    }
}

fn checked_query(text: &str, flag: &str) -> Result<String, ReconcileError> {
    let sql = text.trim();
    kumosql_sql::validate_readonly_query(sql).map_err(|e| invalid(format!("{flag}: {e}")))?;
    Ok(sql.trim_end().trim_end_matches(';').trim_end().to_string())
}

/// A table name, a path to a `.sql` file, or an inline `SELECT`/`WITH` query.
/// Use [`InputSpec::resolve`] to choose the kind explicitly.
pub fn resolve_input(
    spec: &str,
    executor: &dyn Executor,
    side: &str,
) -> Result<Input, ReconcileError> {
    resolve_input_as(spec, executor, &format!("--{side}"))
}

/// [`resolve_input`], naming the input `flag` in messages (`TABLE`, `--join`, ...).
pub fn resolve_input_as(
    spec: &str,
    executor: &dyn Executor,
    flag: &str,
) -> Result<Input, ReconcileError> {
    InputSpec::from_legacy(spec).resolve(executor, flag)
}

// ------------------------------------------------------------------ crosswalk

/// A left column and the right column it corresponds to; `status: missing` (or no partner)
/// skips it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Link {
    pub left: Option<String>,
    pub right: Option<String>,
    pub status: String,
    pub explanation: String,
}

impl Link {
    pub fn missing(&self) -> bool {
        self.status.trim().eq_ignore_ascii_case("missing")
            || self.left.as_deref().is_none_or(str::is_empty)
            || self.right.as_deref().is_none_or(str::is_empty)
    }
}

/// Column correspondences between the two sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Crosswalk {
    pub source: String,
    pub links: Vec<Link>,
    pub notes: Vec<String>,
    /// What to read again once the two sides' table names are known ([`plan_reconcile`] does):
    /// a crosswalk read before the tables were named, or `saved`.
    #[serde(skip)]
    pub pending: Option<PendingCrosswalk>,
}

/// A crosswalk [`plan_reconcile`] finishes reading with the two sides' table names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingCrosswalk {
    /// Crosswalk data whose entries name tables: entries for other tables are skipped and entries
    /// for the two tables the other way round are reversed.
    Data(Json),
    /// Every saved entry for the two tables, in this data folder.
    Saved(PathBuf),
}

fn table_parts(name: &str) -> Vec<String> {
    name.trim()
        .trim_matches('`')
        .to_lowercase()
        .split('.')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// `orders` matches `proj.ds.orders`: the shorter name is a suffix of the longer one.
fn tables_match(a: &str, b: &str) -> bool {
    let (pa, pb) = (table_parts(a), table_parts(b));
    if pa.is_empty() || pb.is_empty() {
        return false;
    }
    let n = pa.len().min(pb.len());
    pa[pa.len() - n..] == pb[pb.len() - n..]
}

fn column_name(value: Option<&Json>, place: &str) -> Result<Option<String>, ReconcileError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) if !s.trim().is_empty() => {
            Ok(Some(s.trim().trim_matches('`').to_string()))
        }
        _ => Err(invalid(format!("{place}: a column must be a name or null"))),
    }
}

fn entry_text(
    entry: &serde_json::Map<String, Json>,
    key: &str,
    place: &str,
) -> Result<String, ReconcileError> {
    match entry.get(key) {
        None | Some(Json::Null) => Ok(String::new()),
        Some(Json::String(s)) => Ok(s.clone()),
        Some(_) => Err(invalid(format!(
            "{place}: status and explanation must be text"
        ))),
    }
}

fn link_of(
    item: &Json,
    place: &str,
    status: &str,
    explanation: &str,
) -> Result<Link, ReconcileError> {
    let (left, right, own_status, own_explanation) = match item {
        Json::Array(pair) if (1..=2).contains(&pair.len()) => (
            column_name(pair.first(), place)?,
            column_name(pair.get(1), place)?,
            String::new(),
            String::new(),
        ),
        Json::Object(map) => {
            let pick = |a: &str, b: &str| map.get(a).or_else(|| map.get(b));
            (
                column_name(pick("left", "left_column"), place)?,
                column_name(pick("right", "right_column"), place)?,
                entry_text(map, "status", place)?,
                entry_text(map, "explanation", place)?,
            )
        }
        _ => {
            return Err(invalid(format!(
                "{place}: a column pair is [left, right] or {{left: ..., right: ...}}"
            )))
        }
    };
    if left.is_none() && right.is_none() {
        return Err(invalid(format!("{place}: a column pair names no column")));
    }
    let status = if own_status.is_empty() {
        status
    } else {
        &own_status
    };
    let explanation = if own_explanation.is_empty() {
        explanation
    } else {
        &own_explanation
    };
    Ok(Link {
        left,
        right,
        status: status.trim().to_string(),
        explanation: explanation.trim().to_string(),
    })
}

/// A crosswalk from data already read.
///
/// The data is a list of entries `{left: table, right: table, columns: [[left_col, right_col],
/// ...], status, explanation}` (an entry for other tables is skipped; one for the tables the other
/// way round is reversed), a list of column links `{left: col, right: col, status, explanation}`,
/// a mapping with a `crosswalk` list of entries or a `columns` list (one entry), or a plain
/// `{left_col: right_col}` mapping. A column whose status is `missing`, or whose partner is null,
/// is skipped, not compared. The JSON that `equivalence list` prints is such a list. A mapping
/// with a `links` list (and optional `left_table` / `right_table`) is read too.
///
/// Read before the two tables are known (`left_table` and `right_table` `None`), entries that
/// name tables apply unchecked; the crosswalk keeps its data, so [`plan_reconcile`] reads it again
/// with the sides' table names.
pub fn crosswalk_from_data(
    data: &Json,
    source: &str,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    let shape = || {
        invalid(format!(
            "crosswalk {source}: expected a list of entries or a {{left column: right column}} mapping"
        ))
    };
    let mut notes = Vec::new();
    let entries: Vec<Json> = match data {
        Json::Array(items) => items.clone(),
        Json::Object(map) => {
            if let Some(Json::Array(items)) = map.get("crosswalk") {
                items.clone()
            } else if let Some(Json::Array(links)) = map.get("links") {
                for (key, given) in [("left_table", left_table), ("right_table", right_table)] {
                    if let (Some(Json::String(declared)), Some(given)) = (map.get(key), given) {
                        if !tables_match(declared, given) {
                            notes.push(format!(
                                "the crosswalk is for {key} {declared}, not {given}"
                            ));
                        }
                    }
                }
                links.clone()
            } else if matches!(map.get("columns"), Some(Json::Array(_))) {
                vec![data.clone()]
            } else if map.values().all(|v| v.is_null() || v.is_string()) {
                vec![json!({"columns": map.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>()})]
            } else {
                return Err(shape());
            }
        }
        _ => return Err(shape()),
    };
    let mut links = Vec::new();
    let (mut skipped, mut unchecked) = (0usize, 0usize);
    for (index, entry) in entries.iter().enumerate() {
        let place = format!("crosswalk {source}, entry {}", index + 1);
        let Json::Object(map) = entry else {
            return Err(invalid(format!("{place} must be a mapping")));
        };
        let Some(Json::Array(columns)) = map.get("columns") else {
            // A column link on its own: {left: col, right: col}.
            links.push(link_of(entry, &place, "", "")?);
            continue;
        };
        let status = entry_text(map, "status", &place)?;
        let explanation = entry_text(map, "explanation", &place)?;
        let named = |k: &str| {
            map.get(k)
                .and_then(Json::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        let mut swap = false;
        if let (Some(a), Some(b)) = (named("left"), named("right")) {
            match (left_table, right_table) {
                (Some(l), Some(r)) => {
                    if tables_match(a, l) && tables_match(b, r) {
                        swap = false;
                    } else if tables_match(a, r) && tables_match(b, l) {
                        swap = true;
                    } else {
                        skipped += 1;
                        continue;
                    }
                }
                _ => unchecked += 1,
            }
        }
        for (number, item) in columns.iter().enumerate() {
            let link = link_of(
                item,
                &format!("{place}, column {}", number + 1),
                &status,
                &explanation,
            )?;
            links.push(if swap {
                Link {
                    left: link.right,
                    right: link.left,
                    ..link
                }
            } else {
                link
            });
        }
    }
    if skipped > 0 {
        notes.push(format!(
            "{skipped} crosswalk entr{} for other tables did not apply",
            if skipped == 1 { "y" } else { "ies" }
        ));
    }
    if unchecked > 0 {
        notes.push("the crosswalk names tables, but --left or --right is a query: its column pairs were applied without checking the table names".into());
    }
    let pending = (unchecked > 0 && left_table.is_none() && right_table.is_none())
        .then(|| PendingCrosswalk::Data(data.clone()));
    Ok(Crosswalk {
        source: source.into(),
        links,
        notes,
        pending,
    })
}

/// Every saved entry for these two tables ([`crate::equivalences::load_all`] in the data folder
/// `dir`), read as a crosswalk file reads its entries.
///
/// `equal` and `differs` pairs are compared under their mapped names, a `differs` or `missing`
/// entry's `explanation` names the rule for its columns, and `missing` columns are skipped. An
/// entry saved the other way round is reversed. Nothing here changes what a proof reads: proofs
/// take `equal` declarations only. A short name that matches saved entries for more than one
/// pair of tables is an error, never a guess.
pub fn saved_crosswalk(
    dir: &Path,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    let (Some(left_table), Some(right_table)) = (left_table, right_table) else {
        return Ok(Crosswalk {
            source: "saved".into(),
            notes: vec![
                "saved equivalences name tables; --left or --right is a query, so none applied"
                    .into(),
            ],
            ..Crosswalk::default()
        });
    };
    let mut links = Vec::new();
    let mut notes = Vec::new();
    let mut pairs: Vec<(String, String)> = Vec::new();
    for item in crate::equivalences::load_all(dir) {
        if item.lonely() {
            // A table recorded as having no counterpart: nothing to map, but worth saying.
            let named = item.left.clone().or(item.right.clone()).unwrap_or_default();
            if tables_match(&named, left_table) || tables_match(&named, right_table) {
                notes.push(format!(
                    "the saved crosswalk records {named} as having no counterpart"
                ));
            }
            continue;
        }
        let (a, b) = (
            item.left.clone().unwrap_or_default(),
            item.right.clone().unwrap_or_default(),
        );
        let swap = if tables_match(&a, left_table) && tables_match(&b, right_table) {
            false
        } else if tables_match(&a, right_table) && tables_match(&b, left_table) {
            true
        } else {
            continue;
        };
        let pair = if swap { (b, a) } else { (a, b) };
        if !pairs.contains(&pair) {
            pairs.push(pair);
        }
        let explanation = item.explanation.clone().unwrap_or_default();
        for (x, y) in &item.columns {
            let (left, right) = if swap {
                (y.clone(), x.clone())
            } else {
                (x.clone(), y.clone())
            };
            links.push(Link {
                left,
                right,
                status: item.status.clone(),
                explanation: explanation.clone(),
            });
        }
        let label = item.label();
        notes.push(match item.status.as_str() {
            "equal" => format!("columns mapped by the saved equivalence {label}"),
            "missing" => format!("columns skipped by the saved crosswalk record {label}"),
            _ if !item.columns.is_empty() => {
                format!("columns mapped by the saved crosswalk record {label}")
            }
            _ => format!("the saved crosswalk record {label} says the tables correspond but hold different rows"),
        });
    }
    if pairs.len() > 1 {
        let named = pairs
            .iter()
            .map(|(a, b)| format!("{a} and {b}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(invalid(format!(
            "--map saved: {left_table} and {right_table} match saved entries for more than one pair of tables ({named}); give --left and --right as full project.dataset.table names"
        )));
    }
    if pairs.is_empty() {
        notes.push("no saved equivalence or crosswalk record links these two tables; columns are matched by name".into());
    }
    Ok(Crosswalk {
        source: "saved".into(),
        links,
        notes,
        pending: None,
    })
}

/// A crosswalk from a `.json` / `.yml` / `.yaml` file, or `saved` (every saved entry for the two
/// tables in KumoSQL's data folder, `KUMOSQL_HOME`; see [`saved_crosswalk`]).
///
/// Without the table names, `saved` (and a file whose entries name tables) is finished by
/// [`plan_reconcile`] once the sides are resolved.
pub fn load_crosswalk(
    path: &Path,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    load_crosswalk_spec(
        &path.to_string_lossy(),
        &kumosql_core::paths::data_dir(),
        left_table,
        right_table,
    )
}

/// [`load_crosswalk`] with the data folder `saved` reads from given explicitly.
pub fn load_crosswalk_spec(
    spec: &str,
    data_dir: &Path,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    let text = spec.trim();
    if text.eq_ignore_ascii_case("saved") {
        if left_table.is_none() && right_table.is_none() {
            return Ok(Crosswalk {
                source: "saved".into(),
                pending: Some(PendingCrosswalk::Saved(data_dir.to_path_buf())),
                ..Crosswalk::default()
            });
        }
        return saved_crosswalk(data_dir, left_table, right_table);
    }
    let path = Path::new(text);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if !matches!(ext.as_str(), "json" | "yml" | "yaml") {
        return Err(invalid(
            "--map takes a .yml, .yaml or .json crosswalk file, or `saved`",
        ));
    }
    let raw = kumosql_core::fs_paths::read_to_string(path)
        .map_err(|e| invalid(format!("the crosswalk {text} cannot be read ({e})")))?;
    let raw = raw.trim_start_matches('\u{feff}');
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| text.to_string());
    let data: Json = if ext == "json" {
        serde_json::from_str(raw)
            .map_err(|_| invalid(format!("the crosswalk {file_name} is not valid JSON")))?
    } else {
        let y: serde_yaml::Value = serde_yaml::from_str(raw)
            .map_err(|_| invalid(format!("the crosswalk {file_name} is not valid YAML")))?;
        serde_json::to_value(y)
            .map_err(|_| invalid(format!("the crosswalk {file_name} is not valid YAML")))?
    };
    crosswalk_from_data(&data, &file_name, left_table, right_table)
}

/// `walk` finished with the two sides' table names (see [`Crosswalk::pending`]).
pub fn resolve_crosswalk(
    walk: &Crosswalk,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    match &walk.pending {
        Some(PendingCrosswalk::Saved(dir)) => saved_crosswalk(dir, left_table, right_table),
        Some(PendingCrosswalk::Data(data)) if left_table.is_some() || right_table.is_some() => {
            crosswalk_from_data(data, &walk.source, left_table, right_table)
        }
        _ => Ok(walk.clone()),
    }
}

// ------------------------------------------------------------------ the plan

/// One known-differences entry written into the query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownPlan {
    pub entry: KnownDifference,
    /// A condition over the row flags that the predicate flag alone cannot state: both sides have
    /// the row and no compared column outside the entry's columns differs. Empty when the entry
    /// has no `columns`.
    pub when: String,
}

/// Everything resolved before the query runs, and the query itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub left: Input,
    pub right: Input,
    pub dialect: String,
    pub keys: Vec<(String, String)>,
    pub compared: Vec<(Column, Column)>,
    pub left_only: Vec<String>,
    pub right_only: Vec<String>,
    pub ignored: Vec<String>,
    pub skipped: Vec<BTreeMap<String, String>>,
    pub rules: Vec<KnownDiffRule>,
    /// Entries of a known-differences file, numbered after `rules` in the query.
    #[serde(default)]
    pub known: Vec<KnownPlan>,
    /// What the known-differences file did to this plan (present only when one was given).
    #[serde(default)]
    pub known_report: Option<KnownDifferenceReport>,
    pub explanations: BTreeMap<String, String>,
    pub notes: Vec<String>,
    pub include_samples: bool,
    pub sample_limit: usize,
    pub standalone: bool,
    pub crosswalk: Option<String>,
    pub sql: String,
    pub differs: Vec<String>,
    pub comparisons: Vec<Json>,
    pub float_tolerance: (f64, f64),
}

/// Options of [`plan_reconcile`] and [`reconcile`].
#[derive(Debug, Clone)]
pub struct ReconcileOptions {
    pub ignore: Vec<String>,
    pub crosswalk: Option<Crosswalk>,
    pub rules: Vec<KnownDiffRule>,
    /// A known-differences file ([`crate::known_differences`]): rows its entries account for are
    /// explained, within each entry's expected size.
    pub known: Option<KnownSet>,
    pub include_samples: bool,
    pub sample_limit: usize,
    pub standalone: bool,
    pub float_tolerance: f64,
    pub float_relative: f64,
    /// Per-column tolerances: `"amount=0.01, rate=0:1e-6, score=exact"`.
    pub tolerance: Option<String>,
    /// Read every base table of both sides `FOR SYSTEM_TIME AS OF` one shared timestamp.
    pub snapshot: Option<kumosql_prover::SnapshotPin>,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        ReconcileOptions {
            ignore: Vec::new(),
            crosswalk: None,
            rules: Vec::new(),
            known: None,
            include_samples: false,
            sample_limit: DEFAULT_SAMPLE_LIMIT,
            standalone: false,
            float_tolerance: DEFAULT_FLOAT_ABSOLUTE,
            float_relative: DEFAULT_FLOAT_RELATIVE,
            tolerance: None,
            snapshot: None,
        }
    }
}

fn key_specs(keys: &[&str]) -> Result<Vec<(String, Option<String>)>, ReconcileError> {
    let mut out = Vec::new();
    for item in keys.iter().flat_map(|k| k.split(',')) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        match item.split_once('=') {
            Some((l, r)) if !l.trim().is_empty() && !r.trim().is_empty() => out.push((
                l.trim().trim_matches('`').to_string(),
                Some(r.trim().trim_matches('`').to_string()),
            )),
            Some(_) => {
                return Err(invalid(format!(
                    "the key {item} must be column or left_column=right_column"
                )))
            }
            None => out.push((item.trim_matches('`').to_string(), None)),
        }
    }
    if out.is_empty() {
        return Err(invalid("give at least one key column (--key)"));
    }
    Ok(out)
}

fn amount(value: f64, what: &str) -> Result<f64, ReconcileError> {
    if !value.is_finite() || value < 0.0 {
        return Err(invalid(format!("{what} must be a number of 0 or more")));
    }
    Ok(value)
}

fn parse_amount(name: &str, value: &str) -> Result<(f64, f64), ReconcileError> {
    let what = format!("--tolerance {name}");
    let text = value.trim().to_lowercase();
    if text == "exact" {
        return Ok((0.0, 0.0));
    }
    let (a, r) = text.split_once(':').unwrap_or((&text, ""));
    let parse = |s: &str| {
        s.trim().parse::<f64>().map_err(|_| {
            invalid(format!(
                "{what}={value}: write a number (absolute), ABSOLUTE:RELATIVE, or exact"
            ))
        })
    };
    let absolute = parse(a)?;
    let relative = if r.trim().is_empty() { 0.0 } else { parse(r)? };
    Ok((
        amount(absolute, &format!("{what} (absolute)"))?,
        amount(relative, &format!("{what} (relative)"))?,
    ))
}

fn tolerance_specs(
    value: Option<&str>,
) -> Result<BTreeMap<String, (String, f64, f64)>, ReconcileError> {
    let mut specs = BTreeMap::new();
    let Some(text) = value else { return Ok(specs) };
    for part in text.split(',') {
        if part.trim().is_empty() {
            continue;
        }
        let Some((name, amount)) = part
            .split_once('=')
            .filter(|(n, a)| !n.trim().is_empty() && !a.trim().is_empty())
        else {
            return Err(invalid(format!(
                "--tolerance '{}': write column=ABSOLUTE, column=ABSOLUTE:RELATIVE or column=exact",
                part.trim()
            )));
        };
        let name = name.trim().trim_matches('`').to_string();
        let fold = name.to_lowercase();
        if specs.contains_key(&fold) {
            return Err(invalid(format!("--tolerance gives {name} twice")));
        }
        let (a, r) = parse_amount(&name, amount)?;
        specs.insert(fold, (name, a, r));
    }
    Ok(specs)
}

fn number(v: f64) -> String {
    format!("{v:?}")
}

/// True when the two numbers differ by more than the tolerance; never NULL.
fn within(a: &str, b: &str, left: &Column, right: &Column, absolute: f64, relative: f64) -> String {
    let mut whens = vec![
        format!("WHEN {a} IS NULL OR {b} IS NULL THEN ({a} IS NULL) <> ({b} IS NULL)"),
        format!("WHEN {a} = {b} THEN FALSE"),
    ];
    let mut special = Vec::new();
    for (x, c) in [(a, left), (b, right)] {
        if c.is_float() {
            special.push(format!("IS_NAN({x})"));
            special.push(format!("IS_INF({x})"));
        }
    }
    if !special.is_empty() {
        let both_nan = if left.is_float() && right.is_float() {
            format!("NOT (IS_NAN({a}) AND IS_NAN({b}))")
        } else {
            "TRUE".into()
        };
        whens.push(format!("WHEN {} THEN {both_nan}", special.join(" OR ")));
    }
    let tail = if relative != 0.0 {
        format!(
            "ELSE ABS({a} - {b}) > GREATEST({}, {} * GREATEST(ABS({a}), ABS({b})))",
            number(absolute),
            number(relative)
        )
    } else if absolute != 0.0 {
        format!("ELSE ABS({a} - {b}) > {}", number(absolute))
    } else {
        "ELSE TRUE".into()
    };
    format!("CASE {} {tail} END", whens.join(" "))
}

/// `same`, `reordered` (the same fields in another order or case) or `differ`.
fn shape(left: &Column, right: &Column) -> &'static str {
    if left.fields.is_empty() && right.fields.is_empty() {
        return if left.repeated == right.repeated {
            "same"
        } else {
            "differ"
        };
    }
    let names: Vec<String> = left.fields.iter().map(|f| f.name.to_lowercase()).collect();
    let others: BTreeMap<String, &Column> = right
        .fields
        .iter()
        .map(|f| (f.name.to_lowercase(), f))
        .collect();
    let unique: BTreeSet<&String> = names.iter().collect();
    if left.repeated != right.repeated
        || unique.len() != names.len()
        || others.len() != right.fields.len()
        || unique.iter().map(|s| (*s).clone()).collect::<BTreeSet<_>>()
            != others.keys().cloned().collect::<BTreeSet<_>>()
    {
        return "differ";
    }
    let mut out = if left
        .fields
        .iter()
        .map(|f| &f.name)
        .eq(right.fields.iter().map(|f| &f.name))
    {
        "same"
    } else {
        "reordered"
    };
    for f in &left.fields {
        match shape(f, others[&f.name.to_lowercase()]) {
            "differ" => return "differ",
            "reordered" => out = "reordered",
            _ => {}
        }
    }
    out
}

/// `expr` (shaped like `source`) rebuilt with its STRUCT fields in `target`'s order and spelling.
fn rebuilt(expr: &str, source: &Column, target: &Column, depth: usize) -> String {
    if source.fields.is_empty() {
        return expr.to_string();
    }
    let by_name: BTreeMap<String, &Column> = source
        .fields
        .iter()
        .map(|f| (f.name.to_lowercase(), f))
        .collect();
    let members = |base: &str| -> String {
        target
            .fields
            .iter()
            .map(|item| {
                let own = by_name[&item.name.to_lowercase()];
                format!(
                    "{} AS {}",
                    rebuilt(&format!("{base}.{}", q(&own.name)), own, item, depth + 1),
                    q(&item.name)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    if source.repeated {
        let (element, offset) = (format!("kumo_e{depth}"), format!("kumo_o{depth}"));
        return format!(
            "IF({expr} IS NULL, NULL, ARRAY(SELECT AS STRUCT {} FROM UNNEST({expr}) AS {element} WITH OFFSET AS {offset} ORDER BY {offset}))",
            members(&element)
        );
    }
    format!("IF({expr} IS NULL, NULL, STRUCT({}))", members(expr))
}

/// A key is joined and grouped on: BigQuery can do neither with a STRUCT, an array, JSON or
/// GEOGRAPHY.
pub fn refuse_complex_key(column: &Column) -> Result<(), ReconcileError> {
    if column.complex() {
        return Err(invalid(format!(
            "the key column {} is {}: BigQuery cannot join or group on a STRUCT, array, JSON or GEOGRAPHY value. Key on its fields instead, with a query such as SELECT s.id AS s_id, * FROM ...",
            column.name,
            if column.r#type.is_empty() { "a nested value" } else { &column.r#type }
        )));
    }
    Ok(())
}

fn compare(left: &Column, right: &Column, tolerance: Option<(f64, f64, &str)>) -> (String, Json) {
    let (a, b) = (
        format!("l.{}", q(&left.name)),
        format!("r.{}", q(&right.name)),
    );
    if left.complex() || right.complex() {
        let s = shape(left, right);
        let how = json!({"method": "whole_value", "fields": s, "floats_inside": left.floats_inside() || right.floats_inside()});
        let other = if s == "reordered" {
            rebuilt(&b, right, left, 0)
        } else {
            b
        };
        return (
            format!("TO_JSON_STRING({a}) IS DISTINCT FROM TO_JSON_STRING({other})"),
            how,
        );
    }
    if let Some((absolute, relative, source)) = tolerance {
        let how = if absolute == 0.0 && relative == 0.0 {
            json!({"method": "exact"})
        } else {
            json!({"method": "tolerance", "absolute": absolute, "relative": relative, "source": source})
        };
        return (within(&a, &b, left, right, absolute, relative), how);
    }
    (
        format!("{a} IS DISTINCT FROM {b}"),
        json!({"method": "exact"}),
    )
}

/// Up to `limit` objects `{name: expr, ...}` of the rows where `condition` holds, as JSON text.
pub fn json_rows(
    condition: &str,
    fields: &[(String, String)],
    order: &str,
    limit: usize,
    alias: &str,
) -> String {
    let members = fields
        .iter()
        .map(|(n, e)| format!("{e} AS {}", q(n)))
        .collect::<Vec<_>>()
        .join(", ");
    format!("TO_JSON_STRING(ARRAY_AGG(IF({condition}, STRUCT({members}), NULL) IGNORE NULLS ORDER BY {order} LIMIT {limit})) AS {alias}")
}

struct Sides {
    left: BTreeMap<String, Column>,
    right: BTreeMap<String, Column>,
    mapping: BTreeMap<String, String>,
    reverse: BTreeMap<String, String>,
}

impl Sides {
    fn resolve(&self, side: &str, name: &str) -> Option<&Column> {
        let fold = name.to_lowercase();
        let (own, partner) = if side == "l" {
            (&self.left, self.reverse.get(&fold))
        } else {
            (&self.right, self.mapping.get(&fold))
        };
        own.get(&fold)
            .or_else(|| partner.and_then(|p| own.get(&p.to_lowercase())))
    }
}

type Needed = BTreeMap<&'static str, BTreeMap<String, Column>>;

fn rule_sql(
    rule: &KnownDiffRule,
    sides: &Sides,
    needed: &mut Needed,
) -> Result<String, ReconcileError> {
    let tree = rule.tree()?;
    let bind = |bare: &'static str| -> Result<Option<(Expr, Needed)>, ReconcileError> {
        let mut copy = tree.clone();
        let mut used: Needed = BTreeMap::from([("l", BTreeMap::new()), ("r", BTreeMap::new())]);
        let mut failure: Option<Result<(), ReconcileError>> = None;
        let _ = sqlutil::replace_columns(&mut copy, &mut |c: &Expr| -> Result<Expr, ()> {
            let parts = sqlutil::column_parts(c).ok_or(())?;
            let (side, name, qualified): (&'static str, String, bool) = match parts.as_slice() {
                [s, n] => (
                    if s.eq_ignore_ascii_case("l") {
                        "l"
                    } else {
                        "r"
                    },
                    n.clone(),
                    true,
                ),
                [n] => (bare, n.clone(), false),
                _ => return Err(()),
            };
            match sides.resolve(side, &name) {
                Some(found) => {
                    used.get_mut(side)
                        .expect("side")
                        .insert(found.name.to_lowercase(), found.clone());
                    Ok(Expr::CompoundIdentifier(vec![
                        Ident::new(side),
                        Ident::quoted(found.name.clone()),
                    ]))
                }
                None => {
                    failure = Some(if qualified {
                        Err(invalid(format!(
                            "rule '{}': the {} side has no column '{name}'",
                            rule.name,
                            if side == "l" { "left" } else { "right" }
                        )))
                    } else {
                        Ok(())
                    });
                    Err(())
                }
            }
        });
        match failure {
            Some(Err(e)) => Err(e),
            Some(Ok(())) => Ok(None),
            None => Ok(Some((copy, used))),
        }
    };
    let text = |e: &Expr| format!("COALESCE(({}), FALSE)", kumosql_sql::expr_to_sql(e));
    let keep = |used: Needed, needed: &mut Needed| {
        for (side, cols) in used {
            needed.get_mut(side).expect("side").extend(cols);
        }
    };
    let columns = reconcile_rules::predicate_columns(&tree);
    if columns.iter().all(|(s, _)| !s.is_empty()) {
        let (bound, used) = bind("l")?
            .ok_or_else(|| invalid(format!("rule '{}': a column is missing", rule.name)))?;
        keep(used, needed);
        return Ok(text(&bound));
    }
    let mut parts = Vec::new();
    for side in ["l", "r"] {
        if let Some((bound, used)) = bind(side)? {
            keep(used, needed);
            parts.push(format!(
                "({side}.{MARKER} IS NOT NULL AND {})",
                text(&bound)
            ));
        }
    }
    if parts.is_empty() {
        let bare: BTreeSet<String> = columns
            .into_iter()
            .filter(|(s, _)| s.is_empty())
            .map(|(_, c)| c)
            .collect();
        return Err(invalid(format!(
            "rule '{}': no side has all of the columns {}",
            rule.name,
            bare.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(if parts.len() == 1 {
        parts.remove(0)
    } else {
        format!("({})", parts.join(" OR "))
    })
}

pub(crate) fn listed(columns: &[Column]) -> String {
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).take(30).collect();
    if names.is_empty() {
        "no columns".into()
    } else {
        names.join(", ")
    }
}

fn build_sql(plan: &Plan, rule_sql: &[String], needed: &Needed) -> String {
    let select_l = needed["l"]
        .values()
        .map(|c| q(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let select_r = needed["r"]
        .values()
        .map(|c| q(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let on = plan
        .keys
        .iter()
        .map(|(a, b)| format!("l.{} = r.{}", q(a), q(b)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let null_l = plan
        .keys
        .iter()
        .map(|(a, _)| format!("l.{} IS NULL", q(a)))
        .collect::<Vec<_>>()
        .join(" OR ");
    let null_r = plan
        .keys
        .iter()
        .map(|(_, b)| format!("r.{} IS NULL", q(b)))
        .collect::<Vec<_>>()
        .join(" OR ");
    let not_null_l = plan
        .keys
        .iter()
        .map(|(a, _)| format!("{} IS NOT NULL", q(a)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let not_null_r = plan
        .keys
        .iter()
        .map(|(_, b)| format!("{} IS NOT NULL", q(b)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut flags = vec![
        format!("l.{MARKER} IS NOT NULL AS kumo_hl"),
        format!("r.{MARKER} IS NOT NULL AS kumo_hr"),
        format!("({null_l}) AS kumo_nl"),
        format!("({null_r}) AS kumo_nr"),
    ];
    flags.extend(
        plan.differs
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{t} AS kumo_m{i}")),
    );
    flags.extend(
        rule_sql
            .iter()
            .enumerate()
            .map(|(j, t)| format!("{t} AS kumo_p{}", j + 1)),
    );
    if plan.include_samples {
        flags.extend(
            plan.keys
                .iter()
                .enumerate()
                .map(|(i, (a, b))| format!("COALESCE(l.{}, r.{}) AS kumo_k{i}", q(a), q(b))),
        );
    }
    let mut mismatch = vec!["NOT (kumo_hl AND kumo_hr)".to_string()];
    mismatch.extend((0..plan.compared.len()).map(|i| format!("kumo_m{i}")));
    let rules_len = plan.rules.len();
    // The condition under which a row is accounted for by rule or entry `j` (counted from 1).
    let holds = |j: usize| -> String {
        match j.checked_sub(rules_len + 1).and_then(|k| plan.known.get(k)) {
            Some(known) if !known.when.is_empty() => {
                format!("(kumo_p{j} AND {})", known.when)
            }
            _ => format!("kumo_p{j}"),
        }
    };
    // An entry with an expected size explains rows only while it stays within that size.
    let within = |j: usize| -> Option<String> {
        let expected = plan
            .known
            .get(j.checked_sub(rules_len + 1)?)?
            .entry
            .expected?;
        let mut tests = Vec::new();
        if let Some(rows) = expected.max_rows {
            tests.push(format!("kumo_sz.kumo_n{j} <= {rows}"));
        }
        if let Some(share) = expected.max_row_share {
            tests.push(format!(
                "kumo_sz.kumo_n{j} <= {} * kumo_sz.kumo_total",
                number(share)
            ));
        }
        Some(tests.join(" AND "))
    };
    let sized: Vec<usize> = (1..=rule_sql.len())
        .filter(|j| within(*j).is_some())
        .collect();
    let first = if rule_sql.is_empty() {
        "0".to_string()
    } else {
        format!(
            "CASE WHEN NOT kumo_mis THEN 0{} ELSE 0 END",
            (1..=rule_sql.len())
                .map(|j| match within(j) {
                    Some(test) => format!(" WHEN {} AND ({test}) THEN {j}", holds(j)),
                    None => format!(" WHEN {} THEN {j}", holds(j)),
                })
                .collect::<String>()
        )
    };
    let mut totals: Vec<String> = [
        "COUNTIF(kumo_hl AND NOT kumo_hr) AS only_left",
        "COUNTIF(kumo_hr AND NOT kumo_hl) AS only_right",
        "COUNTIF(kumo_b) AS both_sides",
        "COUNTIF(NOT kumo_mis) AS matched",
        "COUNTIF(kumo_mis) AS mismatched",
        "COUNTIF(kumo_rule > 0) AS explained",
        "COUNTIF(kumo_mis AND kumo_rule = 0) AS unexplained",
        "COUNTIF(kumo_hl AND NOT kumo_hr AND kumo_rule = 0) AS u_only_left",
        "COUNTIF(kumo_hr AND NOT kumo_hl AND kumo_rule = 0) AS u_only_right",
        "COUNTIF(kumo_b AND kumo_mis AND kumo_rule = 0) AS u_value",
        "COUNTIF(kumo_hl AND kumo_nl) AS null_left",
        "COUNTIF(kumo_hr AND kumo_nr) AS null_right",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for i in 0..plan.compared.len() {
        totals.push(format!("COUNTIF(kumo_b AND kumo_m{i}) AS c{i}"));
        totals.push(format!(
            "COUNTIF(kumo_b AND kumo_m{i} AND kumo_rule = 0) AS u{i}"
        ));
    }
    for j in 1..=rule_sql.len() {
        totals.push(format!("COUNTIF(kumo_rule = {j}) AS r{j}"));
        if plan.standalone || j > rules_len {
            totals.push(format!("COUNTIF(kumo_mis AND {}) AS s{j}", holds(j)));
        }
        if let Some(expected) = plan
            .known
            .get(j.wrapping_sub(rules_len + 1))
            .and_then(|k| k.entry.expected)
        {
            let rows = format!("COUNTIF(kumo_mis AND {})", holds(j));
            let mut tests = Vec::new();
            if let Some(max) = expected.max_rows {
                tests.push(format!("{rows} <= {max}"));
            }
            if let Some(share) = expected.max_row_share {
                tests.push(format!(
                    "{rows} <= {} * COUNTIF(kumo_hl OR kumo_hr)",
                    number(share)
                ));
            }
            totals.push(format!("{rows} AS k{j}_rows"));
            totals.push(format!("({}) AS k{j}_within", tests.join(" AND ")));
        }
    }
    if plan.include_samples {
        let key_order = (0..plan.keys.len())
            .map(|i| format!("kumo_k{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let fields: Vec<(String, String)> = plan
            .keys
            .iter()
            .enumerate()
            .map(|(i, (l, _))| (l.clone(), format!("kumo_k{i}")))
            .collect();
        // Condition flags follow the keys so IGNORE NULLS keeps the exact key ordering while
        // giving static tie checks every column referenced by the IF(...) argument.
        let sample = |condition: &str, tie_breakers: &str, alias: &str| {
            let order = format!("{key_order}, {tie_breakers}");
            json_rows(condition, &fields, &order, plan.sample_limit, alias)
        };
        let unexplained = "kumo_mis AND kumo_rule = 0";
        totals.push(sample(
            &format!("kumo_hl AND NOT kumo_hr AND {unexplained}"),
            "kumo_hl, kumo_hr, kumo_mis, kumo_rule",
            "x_only_left",
        ));
        totals.push(sample(
            &format!("kumo_hr AND NOT kumo_hl AND {unexplained}"),
            "kumo_hl, kumo_hr, kumo_mis, kumo_rule",
            "x_only_right",
        ));
        totals.push(sample(
            &format!("kumo_b AND {unexplained}"),
            "kumo_b, kumo_mis, kumo_rule",
            "x_value",
        ));
        for i in 0..plan.compared.len() {
            totals.push(sample(
                &format!("kumo_b AND kumo_m{i} AND kumo_rule = 0"),
                &format!("kumo_b, kumo_m{i}, kumo_rule"),
                &format!("x{i}"),
            ));
        }
    }
    let group_l = plan
        .keys
        .iter()
        .map(|(a, _)| q(a))
        .collect::<Vec<_>>()
        .join(", ");
    let group_r = plan
        .keys
        .iter()
        .map(|(_, b)| q(b))
        .collect::<Vec<_>>()
        .join(", ");
    [
        format!("WITH kumo_l AS (SELECT {select_l}, 1 AS {MARKER} FROM {} AS kumo_src),", plan.left.source),
        format!("kumo_r AS (SELECT {select_r}, 1 AS {MARKER} FROM {} AS kumo_src),", plan.right.source),
        format!("kumo_j AS (SELECT {} FROM kumo_l AS l FULL OUTER JOIN kumo_r AS r ON {on}),", flags.join(", ")),
        format!("kumo_f AS (SELECT *, kumo_hl AND kumo_hr AS kumo_b, {} AS kumo_mis FROM kumo_j),", mismatch.join(" OR ")),
        if sized.is_empty() {
            format!("kumo_c AS (SELECT *, {first} AS kumo_rule FROM kumo_f)")
        } else {
            let counts = sized
                .iter()
                .map(|j| format!("COUNTIF(kumo_mis AND {}) AS kumo_n{j}", holds(*j)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "kumo_sz AS (SELECT {counts}, COUNTIF(kumo_hl OR kumo_hr) AS kumo_total FROM kumo_f),\nkumo_c AS (SELECT kumo_f.*, {first} AS kumo_rule FROM kumo_f CROSS JOIN kumo_sz)"
            )
        },
        "SELECT * FROM".to_string(),
        "(SELECT COUNT(*) AS left_rows FROM kumo_l) AS kumo_s1".to_string(),
        "CROSS JOIN (SELECT COUNT(*) AS right_rows FROM kumo_r) AS kumo_s2".to_string(),
        format!("CROSS JOIN (SELECT COUNTIF(kumo_n > 1) AS dup_left FROM (SELECT COUNT(*) AS kumo_n FROM kumo_l WHERE {not_null_l} GROUP BY {group_l}) AS kumo_g) AS kumo_s3"),
        format!("CROSS JOIN (SELECT COUNTIF(kumo_n > 1) AS dup_right FROM (SELECT COUNT(*) AS kumo_n FROM kumo_r WHERE {not_null_r} GROUP BY {group_r}) AS kumo_g) AS kumo_s4"),
        format!("CROSS JOIN (SELECT {} FROM kumo_c) AS kumo_t", totals.join(", ")),
    ]
    .join("\n")
}

/// The entries of a known-differences file that are about this comparison, written as extra
/// conditions of the query (after the rules). An entry that cannot match anything here (none of
/// its columns is compared, or its predicate names a column a side lacks) is reported as stale
/// and left out.
fn plan_known(
    set: Option<&KnownSet>,
    left_table: Option<&str>,
    right_table: Option<&str>,
    compared: &[(Column, Column)],
    sides: &Sides,
    needed: &mut Needed,
    rule_texts: &mut Vec<String>,
) -> Result<(Vec<KnownPlan>, Option<KnownDifferenceReport>), ReconcileError> {
    let Some(set) = set else {
        return Ok((Vec::new(), None));
    };
    let named = KnownSet {
        entries: set.entries.clone(),
        old_model: set
            .old_model
            .clone()
            .or_else(|| left_table.map(str::to_string)),
        new_model: set
            .new_model
            .clone()
            .or_else(|| right_table.map(str::to_string)),
    };
    let (applicable, other) = named.select();
    let mut report = KnownDifferenceReport {
        entries: set.entries.len(),
        not_applicable: other,
        ..Default::default()
    };
    let mut plans = Vec::new();
    for entry in applicable {
        let mut when = String::new();
        if !entry.columns.is_empty() {
            let inside: BTreeSet<usize> = compared
                .iter()
                .enumerate()
                .filter(|(_, (l, r))| entry.has_column(&l.name) || entry.has_column(&r.name))
                .map(|(i, _)| i)
                .collect();
            if inside.is_empty() {
                report.stale.push(entry.id.clone());
                report.notes.push(format!(
                    "entry '{}': none of its columns is compared, so it can match nothing here",
                    entry.id
                ));
                continue;
            }
            let mut parts = vec!["kumo_b".to_string()];
            parts.extend(
                (0..compared.len())
                    .filter(|i| !inside.contains(i))
                    .map(|i| format!("NOT kumo_m{i}")),
            );
            when = parts.join(" AND ");
        }
        let flag = match &entry.predicate {
            Some(predicate) => {
                let rule = KnownDiffRule {
                    name: entry.id.clone(),
                    predicate: predicate.clone(),
                    verified_at: String::new(),
                    description: String::new(),
                    verified_count: None,
                    max_growth_ratio: None,
                    columns: Vec::new(),
                };
                match rule_sql(&rule, sides, needed) {
                    Ok(text) => text,
                    Err(_) => {
                        report.stale.push(entry.id.clone());
                        report.notes.push(format!(
                            "entry '{}': its predicate names a column this comparison does not have, so it can match nothing here",
                            entry.id
                        ));
                        continue;
                    }
                }
            }
            None => "TRUE".to_string(),
        };
        rule_texts.push(flag);
        if entry.expected.is_some() {
            let j = rule_texts.len();
            report.checks.push(MagnitudeCheck {
                id: entry.id.clone(),
                columns: vec![format!("k{j}_rows"), format!("k{j}_within")],
            });
        }
        report.applied.push(AppliedEntry::of(entry));
        plans.push(KnownPlan {
            entry: entry.clone(),
            when,
        });
    }
    if !report.checks.is_empty() {
        report.notes.push(
            "an entry with an expected size explains rows only while its matching rows stay within it; `k<N>_within` in the query is that check (share of the keys on either side)"
                .into(),
        );
    }
    Ok((plans, Some(report)))
}

/// Resolve both sides, the key, the columns to compare and the rules, and write the one
/// comparison query. Use [`plan_reconcile_inputs`] to specify the input kinds explicitly.
pub fn plan_reconcile(
    left: &str,
    right: &str,
    keys: &[&str],
    executor: &mut dyn ReconcileExecutor,
    options: &ReconcileOptions,
) -> Result<Plan, ReconcileError> {
    plan_reconcile_inputs(
        InputSpec::from_legacy(left),
        InputSpec::from_legacy(right),
        keys,
        executor,
        options,
    )
}

/// Plan a comparison with an explicit query, table name or SQL file for each side.
pub fn plan_reconcile_inputs(
    left: InputSpec<'_>,
    right: InputSpec<'_>,
    keys: &[&str],
    executor: &mut dyn ReconcileExecutor,
    options: &ReconcileOptions,
) -> Result<Plan, ReconcileError> {
    if options.include_samples && !(1..=MAX_SAMPLE_LIMIT).contains(&options.sample_limit) {
        return Err(invalid(format!(
            "the sample limit must be a whole number from 1 to {MAX_SAMPLE_LIMIT}"
        )));
    }
    let defaults = (
        amount(options.float_tolerance, "--float-tolerance")?,
        amount(options.float_relative, "--float-relative")?,
    );
    let specs = tolerance_specs(options.tolerance.as_deref())?;
    let mut lin = left.resolve(executor.as_executor(), "--left")?;
    let mut rin = right.resolve(executor.as_executor(), "--right")?;
    if let Some(pin) = &options.snapshot {
        pin_input(&mut lin, pin)?;
        pin_input(&mut rin, pin)?;
    }
    let key_specs = key_specs(keys)?;
    let walk = options
        .crosswalk
        .as_ref()
        .map(|w| resolve_crosswalk(w, lin.table.as_deref(), rin.table.as_deref()))
        .transpose()?;
    let lcols = executor.columns(&lin.source)?;
    let rcols = executor.columns(&rin.source)?;
    let mut notes: Vec<String> = walk.as_ref().map(|w| w.notes.clone()).unwrap_or_default();
    if let Some(pin) = &options.snapshot {
        notes.push(format!(
            "every base-table read of both sides uses {} (one shared value; tables that cannot be time-travelled, such as INFORMATION_SCHEMA, are read as they are)",
            pin.clause()
        ));
    }
    let links: Vec<Link> = walk.as_ref().map(|w| w.links.clone()).unwrap_or_default();
    let mut mapping: BTreeMap<String, String> = BTreeMap::new();
    for link in links.iter().filter(|l| !l.missing()) {
        let (l, r) = (
            link.left.clone().unwrap_or_default(),
            link.right.clone().unwrap_or_default(),
        );
        if let Some(old) = mapping.get(&l.to_lowercase()) {
            if !old.eq_ignore_ascii_case(&r) {
                return Err(invalid(format!(
                    "the crosswalk maps the left column '{l}' to both '{old}' and '{r}'"
                )));
            }
        }
        mapping.insert(l.to_lowercase(), r);
    }
    let sides = Sides {
        left: lcols
            .iter()
            .map(|c| (c.name.to_lowercase(), c.clone()))
            .collect(),
        right: rcols
            .iter()
            .map(|c| (c.name.to_lowercase(), c.clone()))
            .collect(),
        reverse: mapping
            .iter()
            .map(|(l, r)| (r.to_lowercase(), l.clone()))
            .collect(),
        mapping: mapping.clone(),
    };
    let mut key_pairs = Vec::new();
    for (lk, rk) in &key_specs {
        let lc = sides.left.get(&lk.to_lowercase()).ok_or_else(|| {
            invalid(format!(
                "the left side has no key column '{lk}'; it has {}",
                listed(&lcols)
            ))
        })?;
        let rname = rk
            .clone()
            .or_else(|| mapping.get(&lk.to_lowercase()).cloned())
            .unwrap_or_else(|| lk.clone());
        let rc = sides.right.get(&rname.to_lowercase()).ok_or_else(|| {
            invalid(format!(
                "the right side has no key column '{rname}'; it has {}",
                listed(&rcols)
            ))
        })?;
        refuse_complex_key(lc)?;
        refuse_complex_key(rc)?;
        if lc.is_float() || rc.is_float() {
            notes.push(format!(
                "the key column {} is floating-point: rows join only when the values are exactly equal (the float tolerance applies to compared columns, never to the key)",
                lc.name
            ));
        }
        key_pairs.push((lc.name.clone(), rc.name.clone()));
    }
    let key_l: BTreeSet<String> = key_pairs.iter().map(|(a, _)| a.to_lowercase()).collect();
    let key_r: BTreeSet<String> = key_pairs.iter().map(|(_, b)| b.to_lowercase()).collect();
    let mut ignored_fold: BTreeSet<String> =
        options.ignore.iter().map(|n| n.to_lowercase()).collect();
    let mut ignored = Vec::new();
    for name in &options.ignore {
        let fold = name.to_lowercase();
        match sides.left.get(&fold).or_else(|| sides.right.get(&fold)) {
            None => notes.push(format!("--ignore {name}: neither side has this column")),
            Some(_) if key_l.contains(&fold) || key_r.contains(&fold) => {
                return Err(invalid(format!("--ignore {name}: it is part of the key")))
            }
            Some(found) => ignored.push(found.name.clone()),
        }
    }
    let extra: Vec<String> = ignored_fold
        .iter()
        .flat_map(|f| {
            [
                mapping.get(f).map(|r| r.to_lowercase()),
                sides.reverse.get(f).map(|l| l.to_lowercase()),
            ]
        })
        .flatten()
        .collect();
    ignored_fold.extend(extra);
    let mut explanations: BTreeMap<String, String> = BTreeMap::new();
    let mut skip_left: BTreeMap<String, &Link> = BTreeMap::new();
    let mut skip_right: BTreeMap<String, &Link> = BTreeMap::new();
    for link in &links {
        if let (Some(l), false) = (&link.left, link.explanation.is_empty()) {
            explanations.insert(l.to_lowercase(), link.explanation.clone());
        }
        if link.missing() {
            if let Some(l) = &link.left {
                skip_left.insert(l.to_lowercase(), link);
            }
            if let Some(r) = &link.right {
                skip_right.insert(r.to_lowercase(), link);
            }
        }
    }
    let skipped_entry = |column: &str, side: &str, link: &Link| {
        let mut e = BTreeMap::from([
            ("column".to_string(), column.to_string()),
            ("side".to_string(), side.to_string()),
            ("reason".to_string(), "missing".to_string()),
        ]);
        if !link.explanation.is_empty() {
            e.insert("explanation".into(), link.explanation.clone());
        }
        e
    };
    let mut skipped = Vec::new();
    let mut compared: Vec<(Column, Column)> = Vec::new();
    let mut left_only = Vec::new();
    let mut used_right: BTreeSet<String> = BTreeSet::new();
    let targets: BTreeSet<String> = mapping.values().map(|r| r.to_lowercase()).collect();
    for column in &lcols {
        let fold = column.name.to_lowercase();
        if key_l.contains(&fold) || ignored_fold.contains(&fold) {
            continue;
        }
        if let Some(link) = skip_left.get(&fold) {
            skipped.push(skipped_entry(&column.name, "left", link));
            continue;
        }
        let partner = if let Some(r) = mapping.get(&fold) {
            let p = sides.right.get(&r.to_lowercase());
            if p.is_none() {
                notes.push(format!(
                    "the crosswalk maps {} to {r}, which the right side does not have",
                    column.name
                ));
            }
            p
        } else if targets.contains(&fold) {
            None
        } else {
            sides.right.get(&fold)
        };
        match partner {
            Some(p)
                if !key_r.contains(&p.name.to_lowercase())
                    && !ignored_fold.contains(&p.name.to_lowercase())
                    && !used_right.contains(&p.name.to_lowercase()) =>
            {
                used_right.insert(p.name.to_lowercase());
                compared.push((column.clone(), p.clone()));
            }
            _ => left_only.push(column.name.clone()),
        }
    }
    let mut right_only = Vec::new();
    for column in &rcols {
        let fold = column.name.to_lowercase();
        if used_right.contains(&fold) || key_r.contains(&fold) || ignored_fold.contains(&fold) {
            continue;
        }
        if let Some(link) = skip_right.get(&fold) {
            skipped.push(skipped_entry(&column.name, "right", link));
            continue;
        }
        right_only.push(column.name.clone());
    }
    let mut needed: Needed = BTreeMap::from([("l", BTreeMap::new()), ("r", BTreeMap::new())]);
    for (a, b) in &key_pairs {
        needed
            .get_mut("l")
            .expect("l")
            .insert(a.to_lowercase(), sides.left[&a.to_lowercase()].clone());
        needed
            .get_mut("r")
            .expect("r")
            .insert(b.to_lowercase(), sides.right[&b.to_lowercase()].clone());
    }
    for (a, b) in &compared {
        needed
            .get_mut("l")
            .expect("l")
            .insert(a.name.to_lowercase(), a.clone());
        needed
            .get_mut("r")
            .expect("r")
            .insert(b.name.to_lowercase(), b.clone());
    }
    for (a, _) in &compared {
        ident(&a.name)?;
    }
    let mut rule_texts = Vec::new();
    for rule in &options.rules {
        rule_texts.push(rule_sql(rule, &sides, &mut needed)?);
    }
    let (known, known_report) = plan_known(
        options.known.as_ref(),
        lin.table.as_deref(),
        rin.table.as_deref(),
        &compared,
        &sides,
        &mut needed,
        &mut rule_texts,
    )?;
    for side in ["l", "r"] {
        if needed[side].contains_key(MARKER) {
            return Err(invalid(format!(
                "a column named {MARKER} clashes with the comparison's own marker column; rename it in a --left/--right query"
            )));
        }
    }
    let names: BTreeSet<String> = options
        .rules
        .iter()
        .map(|r| r.name.to_lowercase())
        .collect();
    let mut column_explanations = BTreeMap::new();
    for (fold, rule_name) in &explanations {
        let label = sides
            .left
            .get(fold)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| fold.clone());
        if !options.rules.is_empty() && !names.contains(&rule_name.to_lowercase()) {
            notes.push(format!("the crosswalk explains {label} by '{rule_name}', which is not one of the rules given"));
        }
        column_explanations.insert(label, rule_name.clone());
    }
    if compared.is_empty() {
        notes.push(
            "no column is compared besides the key: only which keys each side has is checked"
                .into(),
        );
    }
    if !left_only.is_empty() {
        notes.push(format!(
            "{} column(s) only on the left were not compared",
            left_only.len()
        ));
    }
    if !right_only.is_empty() {
        notes.push(format!(
            "{} column(s) only on the right were not compared",
            right_only.len()
        ));
    }
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut chosen: Vec<Option<(f64, f64, &str)>> = Vec::new();
    for (l, r) in &compared {
        let fold = [&l.name, &r.name]
            .iter()
            .map(|n| n.to_lowercase())
            .find(|f| specs.contains_key(f));
        if let Some(fold) = fold {
            used.insert(fold.clone());
            let (name, absolute, relative) = &specs[&fold];
            if l.complex() || r.complex() {
                return Err(invalid(format!(
                    "--tolerance {name}: {} is a STRUCT or array, compared as one whole value; a tolerance cannot reach inside it",
                    l.name
                )));
            }
            if !(l.numeric() && r.numeric()) {
                return Err(invalid(format!(
                    "--tolerance {name}: {} is not a number on both sides ({} and {})",
                    l.name,
                    if l.r#type.is_empty() { "?" } else { &l.r#type },
                    if r.r#type.is_empty() { "?" } else { &r.r#type }
                )));
            }
            chosen.push(Some((*absolute, *relative, "--tolerance")));
        } else if l.numeric() && r.numeric() && (l.is_float() || r.is_float()) {
            chosen.push(Some((defaults.0, defaults.1, "default")));
        } else {
            chosen.push(None);
        }
    }
    for (fold, (name, _, _)) in &specs {
        if used.contains(fold) {
            continue;
        }
        if key_l.contains(fold) || key_r.contains(fold) {
            return Err(invalid(format!(
                "--tolerance {name}: it is part of the key, which joins on exact equality"
            )));
        }
        if !sides.left.contains_key(fold) && !sides.right.contains_key(fold) {
            return Err(invalid(format!(
                "--tolerance {name}: neither side has this column"
            )));
        }
        notes.push(format!(
            "--tolerance {name}: the column is not compared, so its tolerance does not apply"
        ));
    }
    let mut differs = Vec::new();
    let mut comparisons = Vec::new();
    for ((l, r), tol) in compared.iter().zip(chosen) {
        let (text, how) = compare(l, r, tol);
        differs.push(text);
        comparisons.push(how);
    }
    let inside: Vec<String> = compared
        .iter()
        .zip(comparisons.iter())
        .filter(|(_, how)| how["floats_inside"] == true)
        .map(|((a, _), _)| a.name.clone())
        .collect();
    if !inside.is_empty() {
        notes.push(format!(
            "{} hold floating-point values inside a STRUCT or array: those are compared exactly, as part of the whole value; the float tolerance does not reach inside",
            inside.join(", ")
        ));
    }
    for ((a, _), how) in compared.iter().zip(comparisons.iter()) {
        if how["fields"] == "differ" {
            notes.push(format!(
                "{}: the two sides' STRUCT fields differ in name or nesting, so a row with a value on both sides cannot match; compare the fields themselves with --left/--right queries",
                a.name
            ));
        }
    }
    let mut plan = Plan {
        left: lin,
        right: rin,
        dialect: executor.dialect().to_string(),
        keys: key_pairs,
        compared,
        left_only,
        right_only,
        ignored,
        skipped,
        rules: options.rules.clone(),
        known,
        known_report,
        explanations: column_explanations,
        notes,
        include_samples: options.include_samples,
        sample_limit: options.sample_limit,
        standalone: options.standalone,
        crosswalk: walk.as_ref().map(|w| w.source.clone()),
        sql: String::new(),
        differs,
        comparisons,
        float_tolerance: defaults,
    };
    plan.sql = build_sql(&plan, &rule_texts, &needed);
    if let Some(pin) = &options.snapshot {
        plan.sql = format!("-- snapshot: {}\n{}", pin.clause(), plan.sql);
    }
    readonly(&plan.sql, "the comparison query")?;
    Ok(plan)
}

/// Add `FOR SYSTEM_TIME AS OF` to every base-table read of one side. A table becomes
/// `(SELECT * FROM table <clause>)`; a query is pinned in place.
fn pin_input(input: &mut Input, pin: &kumosql_prover::SnapshotPin) -> Result<(), ReconcileError> {
    if input.kind == "table" {
        input.source = format!("(SELECT * FROM {} {})", input.source, pin.clause());
        return Ok(());
    }
    let inner = input
        .source
        .strip_prefix("(\n")
        .and_then(|s| s.strip_suffix("\n)"))
        .unwrap_or(&input.source);
    let pinned = pin
        .pin_query(inner)
        .map_err(|e| invalid(format!("--as-of: {e}")))?;
    input.source = format!("(\n{}\n)", pinned.sql);
    Ok(())
}

/// The one read-only query [`reconcile`] would run (nothing runs).
pub fn build_reconcile_sql(
    left: &str,
    right: &str,
    keys: &[&str],
    executor: &mut dyn ReconcileExecutor,
    options: &ReconcileOptions,
) -> Result<String, ReconcileError> {
    Ok(plan_reconcile(left, right, keys, executor, options)?.sql)
}

/// The outcome of a reconciliation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcileResult {
    pub left: String,
    pub right: String,
    pub dialect: String,
    pub keys: Vec<String>,
    pub ignored_columns: Vec<String>,
    pub skipped_columns: Vec<BTreeMap<String, String>>,
    pub compared_columns: Vec<String>,
    pub column_map: BTreeMap<String, String>,
    pub left_only_columns: Vec<String>,
    pub right_only_columns: Vec<String>,
    pub left_rows: u64,
    pub right_rows: u64,
    pub keys_only_left: u64,
    pub keys_only_right: u64,
    pub keys_both: u64,
    pub matched_rows: u64,
    pub mismatched_rows: u64,
    pub explained_rows: u64,
    pub unexplained_rows: u64,
    pub unexplained_by_kind: BTreeMap<String, u64>,
    /// Columns with at least one difference, most first.
    pub column_mismatches: Vec<(String, u64)>,
    pub unexplained_column_mismatches: Vec<(String, u64)>,
    pub rules: Vec<Json>,
    /// The known-differences entries, each with the rows it accounts for and whether it is stale.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_differences: Vec<Json>,
    pub duplicate_keys: BTreeMap<String, u64>,
    pub null_keys: BTreeMap<String, u64>,
    pub column_explanations: BTreeMap<String, String>,
    pub comparisons: BTreeMap<String, Json>,
    pub float_tolerance: BTreeMap<String, f64>,
    pub samples_included: bool,
    pub samples: Option<Json>,
    pub crosswalk: Option<String>,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
    pub notes: Vec<String>,
    /// Timestamp columns that look like load times ([`crate::audit_columns`]): `--ignore`
    /// candidates, never applied.
    #[serde(default)]
    pub audit_column_suggestions: Vec<Json>,
}

impl ReconcileResult {
    /// Every row matches or is explained by a rule.
    pub fn ok(&self) -> bool {
        self.unexplained_rows == 0
    }

    pub fn to_json(&self) -> Json {
        let ordered = |v: &[(String, u64)]| -> Json {
            Json::Object(v.iter().map(|(k, n)| (k.clone(), json!(n))).collect())
        };
        let mut data = serde_json::to_value(self).unwrap_or(Json::Null);
        data["column_mismatches"] = ordered(&self.column_mismatches);
        data["unexplained_column_mismatches"] = ordered(&self.unexplained_column_mismatches);
        data["ok"] = json!(self.ok());
        data
    }
}

pub(crate) fn int(v: Option<&Json>) -> u64 {
    match v {
        Some(Json::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Some(Json::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn keys_of(v: Option<&Json>) -> Json {
    match v {
        Some(Json::String(s)) => serde_json::from_str::<Json>(s)
            .ok()
            .filter(Json::is_array)
            .unwrap_or_else(|| json!([])),
        Some(Json::Array(a)) => Json::Array(a.clone()),
        _ => json!([]),
    }
}

fn nonzero(counts: Vec<(String, u64)>) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = counts.into_iter().filter(|(_, n)| *n > 0).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

fn result_of(
    plan: &Plan,
    row: &BTreeMap<String, Json>,
    executor: &dyn Executor,
) -> ReconcileResult {
    let n = |k: &str| int(row.get(k));
    let column_counts: Vec<(String, u64)> = plan
        .compared
        .iter()
        .enumerate()
        .map(|(i, (a, _))| (a.name.clone(), n(&format!("c{i}"))))
        .collect();
    let audit_column_suggestions = crate::audit_columns::propose_from_reconcile(
        &plan
            .compared
            .iter()
            .map(|(a, b)| {
                let kind = if a.r#type.is_empty() {
                    &b.r#type
                } else {
                    &a.r#type
                };
                (a.name.clone(), kind.clone())
            })
            .collect::<Vec<_>>(),
        &column_counts.iter().cloned().collect(),
        n("both_sides"),
        crate::audit_columns::DEFAULT_SHARE,
        crate::audit_columns::MIN_ROWS,
    )
    .unwrap_or_default();
    let unexplained_counts: Vec<(String, u64)> = plan
        .compared
        .iter()
        .enumerate()
        .map(|(i, (a, _))| (a.name.clone(), n(&format!("u{i}"))))
        .collect();
    let rules: Vec<Json> = plan
        .rules
        .iter()
        .enumerate()
        .map(|(j, r)| json!({"name": r.name, "verified_at": r.verified_at, "matched_rows": n(&format!("r{}", j + 1))}))
        .collect();
    let rules_len = plan.rules.len();
    let mut known_differences: Vec<Json> = plan
        .known
        .iter()
        .enumerate()
        .map(|(k, known)| {
            let j = rules_len + k + 1;
            let matched = n(&format!("r{j}"));
            let standalone = n(&format!("s{j}"));
            let mut item = json!({
                "id": known.entry.id,
                "matched_rows": matched,
                "matching_rows": standalone,
                "stale": standalone == 0,
            });
            if known.entry.expected.is_some() {
                item["within_expected"] = row
                    .get(&format!("k{j}_within"))
                    .cloned()
                    .unwrap_or(Json::Null);
            }
            item
        })
        .collect();
    if let Some(report) = &plan.known_report {
        for id in &report.stale {
            known_differences
                .push(json!({"id": id, "matched_rows": 0, "matching_rows": 0, "stale": true}));
        }
    }
    let mut notes = plan.notes.clone();
    let duplicates = BTreeMap::from([
        ("left".to_string(), n("dup_left")),
        ("right".to_string(), n("dup_right")),
    ]);
    for (side, count) in &duplicates {
        if *count > 0 {
            notes.push(format!(
                "the key is not unique on the {side} ({count} key value(s) repeat): rows sharing a key are joined pair by pair, so the counts of keys on both sides are joined pairs, not rows"
            ));
        }
    }
    let nulls = BTreeMap::from([
        ("left".to_string(), n("null_left")),
        ("right".to_string(), n("null_right")),
    ]);
    for (side, count) in &nulls {
        if *count > 0 {
            notes.push(format!(
                "{count} {side} row(s) have a NULL in the key; a NULL key never matches, so they count as only on the {side}"
            ));
        }
    }
    let samples = plan.include_samples.then(|| {
        let by_column: serde_json::Map<String, Json> = plan
            .compared
            .iter()
            .enumerate()
            .map(|(i, (a, _))| (a.name.clone(), keys_of(row.get(&format!("x{i}")))))
            .filter(|(_, v)| v.as_array().is_some_and(|a| !a.is_empty()))
            .collect();
        json!({
            "only_left": keys_of(row.get("x_only_left")),
            "only_right": keys_of(row.get("x_only_right")),
            "value_mismatch": keys_of(row.get("x_value")),
            "by_column": by_column,
        })
    });
    let mut column_map: BTreeMap<String, String> =
        plan.keys.iter().filter(|(a, b)| a != b).cloned().collect();
    column_map.extend(
        plan.compared
            .iter()
            .filter(|(a, b)| a.name != b.name)
            .map(|(a, b)| (a.name.clone(), b.name.clone())),
    );
    ReconcileResult {
        left: plan.left.spec.clone(),
        right: plan.right.spec.clone(),
        dialect: plan.dialect.clone(),
        keys: plan.keys.iter().map(|(a, _)| a.clone()).collect(),
        ignored_columns: plan.ignored.clone(),
        skipped_columns: plan.skipped.clone(),
        compared_columns: plan.compared.iter().map(|(a, _)| a.name.clone()).collect(),
        column_map,
        left_only_columns: plan.left_only.clone(),
        right_only_columns: plan.right_only.clone(),
        left_rows: n("left_rows"),
        right_rows: n("right_rows"),
        keys_only_left: n("only_left"),
        keys_only_right: n("only_right"),
        keys_both: n("both_sides"),
        matched_rows: n("matched"),
        mismatched_rows: n("mismatched"),
        explained_rows: n("explained"),
        unexplained_rows: n("unexplained"),
        unexplained_by_kind: BTreeMap::from([
            ("only_left".to_string(), n("u_only_left")),
            ("only_right".to_string(), n("u_only_right")),
            ("value_mismatch".to_string(), n("u_value")),
        ]),
        column_mismatches: nonzero(column_counts),
        unexplained_column_mismatches: nonzero(unexplained_counts),
        rules,
        known_differences,
        duplicate_keys: duplicates,
        null_keys: nulls,
        column_explanations: plan.explanations.clone(),
        comparisons: plan
            .compared
            .iter()
            .zip(plan.comparisons.iter())
            .map(|((a, _), h)| (a.name.clone(), h.clone()))
            .collect(),
        float_tolerance: BTreeMap::from([
            ("absolute".to_string(), plan.float_tolerance.0),
            ("relative".to_string(), plan.float_tolerance.1),
        ]),
        samples_included: plan.include_samples,
        samples,
        crosswalk: plan.crosswalk.clone(),
        estimated_bytes: executor.estimated_bytes(),
        bytes_billed: executor.bytes_billed(),
        notes,
        audit_column_suggestions,
    }
}

fn execute(
    plan: &Plan,
    executor: &mut dyn ReconcileExecutor,
) -> Result<BTreeMap<String, Json>, ReconcileError> {
    readonly(&plan.sql, "the comparison query")?;
    Ok(executor
        .run(&plan.sql)?
        .into_iter()
        .next()
        .unwrap_or_default())
}

/// Compare `left` and `right` joined on `keys` in one query and sort every row.
///
/// `left` / `right` are table names, `.sql` files or inline `SELECT`/`WITH` queries; `keys` are
/// `"a,b"` or `["a", "left_b=right_b"]`.
pub fn reconcile(
    left: &str,
    right: &str,
    keys: &[&str],
    executor: &mut dyn ReconcileExecutor,
    options: &ReconcileOptions,
) -> Result<ReconcileResult, ReconcileError> {
    reconcile_inputs(
        InputSpec::from_legacy(left),
        InputSpec::from_legacy(right),
        keys,
        executor,
        options,
    )
}

/// Run [`reconcile`] with explicit input kinds as in [`plan_reconcile_inputs`].
pub fn reconcile_inputs(
    left: InputSpec<'_>,
    right: InputSpec<'_>,
    keys: &[&str],
    executor: &mut dyn ReconcileExecutor,
    options: &ReconcileOptions,
) -> Result<ReconcileResult, ReconcileError> {
    let plan = plan_reconcile_inputs(left, right, keys, executor, options)?;
    let row = execute(&plan, executor)?;
    Ok(result_of(&plan, &row, executor.as_executor()))
}

/// The outcome of re-checking known-difference rules on current data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RulesCheckResult {
    pub left: String,
    pub right: String,
    pub dialect: String,
    pub keys: Vec<String>,
    pub growth_factor: f64,
    pub min_growth: u64,
    pub rules: Vec<Json>,
    pub mismatched_rows: u64,
    pub explained_rows: u64,
    pub unexplained_rows: u64,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
    pub notes: Vec<String>,
}

impl RulesCheckResult {
    pub fn flagged(&self) -> Vec<&Json> {
        self.rules
            .iter()
            .filter(|r| r["status"] == "flagged")
            .collect()
    }

    pub fn ok(&self) -> bool {
        self.flagged().is_empty()
    }

    pub fn to_json(&self) -> Json {
        let flags: Vec<String> = self
            .rules
            .iter()
            .flat_map(|r| r["flags"].as_array().cloned().unwrap_or_default())
            .filter_map(|f| f.as_str().map(str::to_string))
            .collect();
        let mut data = serde_json::to_value(self).unwrap_or(Json::Null);
        data["summary"] = json!({
            "rules": self.rules.len(),
            "ok": self.rules.len() - self.flagged().len(),
            "flagged": self.flagged().len(),
            "no_longer_explains": flags.iter().filter(|f| *f == "no_longer_explains").count(),
            "grew_significantly": flags.iter().filter(|f| *f == "grew_significantly").count(),
        });
        data
    }
}

fn growth(rule: &KnownDiffRule, current: u64, factor: f64, min_growth: u64) -> (bool, Option<u64>) {
    let Some(verified) = rule.verified_count else {
        return (false, None);
    };
    if verified == 0 {
        return (current > 0, Some(0));
    }
    let ratio = rule.max_growth_ratio.unwrap_or(factor);
    let limit = (verified as f64 * ratio).max((verified + min_growth) as f64);
    (current as f64 > limit, Some(limit.floor() as u64))
}

/// Run every rule against current data in one query and flag the stale ones: a rule that
/// explains no row (`no_longer_explains`), or far more rows than when it was verified
/// (`grew_significantly`: over `max(verified_count x factor, verified_count + min_growth)`).
pub fn check_rules(
    left: &str,
    right: &str,
    keys: &[&str],
    executor: &mut dyn ReconcileExecutor,
    options: &ReconcileOptions,
    growth_factor: f64,
    min_growth: u64,
) -> Result<RulesCheckResult, ReconcileError> {
    if !growth_factor.is_finite() || growth_factor < 1.0 {
        return Err(invalid("the growth factor must be a number of at least 1"));
    }
    if options.rules.is_empty() {
        return Err(invalid("there are no rules to check"));
    }
    let options = ReconcileOptions {
        standalone: true,
        include_samples: false,
        ..options.clone()
    };
    let plan = plan_reconcile(left, right, keys, executor, &options)?;
    let row = execute(&plan, executor)?;
    let result = result_of(&plan, &row, executor.as_executor());
    let checked: Vec<Json> = options
        .rules
        .iter()
        .enumerate()
        .map(|(j, rule)| {
            let current = int(row.get(&format!("r{}", j + 1)));
            let standalone = int(row.get(&format!("s{}", j + 1)));
            let (grew, limit) = growth(rule, current, growth_factor, min_growth);
            let mut flags = Vec::new();
            if current == 0 {
                flags.push("no_longer_explains");
            }
            if grew {
                flags.push("grew_significantly");
            }
            let mut entry = json!({
                "name": rule.name,
                "status": if flags.is_empty() { "ok" } else { "flagged" },
                "flags": flags,
                "verified_at": rule.verified_at,
                "verified_count": rule.verified_count,
                "current_count": current,
                "standalone_count": standalone,
                "growth_limit": limit,
            });
            if current == 0 && standalone > 0 {
                entry["note"] = json!("the rows it matches are explained by an earlier rule");
            }
            entry
        })
        .collect();
    Ok(RulesCheckResult {
        left: result.left,
        right: result.right,
        dialect: result.dialect,
        keys: result.keys,
        growth_factor,
        min_growth,
        rules: checked,
        mismatched_rows: result.mismatched_rows,
        explained_rows: result.explained_rows,
        unexplained_rows: result.unexplained_rows,
        estimated_bytes: result.estimated_bytes,
        bytes_billed: result.bytes_billed,
        notes: result.notes,
    })
}
