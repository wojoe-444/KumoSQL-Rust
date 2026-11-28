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
//! Every generated query passes [`kumosql_sql::validate_readonly_query`] (its 20,000-character
//! limit included) before it runs: a comparison too wide for it is refused with a message that
//! says how to narrow it, never sent unchecked.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use kumosql_sql::ast::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::data_profile::{self, Executor, ProfileError};
use crate::reconcile_rules::{self, KnownDiffRule, RuleError};
use crate::sqlutil;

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
            ProfileError::Invalid(m) => ReconcileError::Invalid(m),
        }
    }
}

fn ident(name: &str) -> Result<String, ReconcileError> {
    if name.chars().any(|c| "`\\\n\r\0".contains(c)) {
        return Err(invalid(
            "a column name with a backtick, backslash or line break cannot be compared",
        ));
    }
    Ok(format!("`{name}`"))
}

fn q(name: &str) -> String {
    format!("`{name}`")
}

fn readonly(sql: &str, what: &str) -> Result<(), ReconcileError> {
    if sql.chars().count() > kumosql_sql::validation::MAX_READONLY_QUERY_CHARS {
        return Err(invalid(format!(
            "{what} would be {} characters, over the 20,000-character limit for a read-only query. {NARROW}",
            sql.chars().count()
        )));
    }
    kumosql_sql::validate_readonly_query(sql)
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
pub fn resolve_input(
    spec: &str,
    executor: &dyn Executor,
    side: &str,
) -> Result<Input, ReconcileError> {
    let flag = format!("--{side}");
    let text = spec.trim();
    if text.is_empty() {
        return Err(invalid(format!(
            "{flag} needs a table name, a .sql file or a SELECT query"
        )));
    }
    static START: OnceLock<Regex> = OnceLock::new();
    let start = START.get_or_init(|| Regex::new(r"(?i)^[\s(]*(select|with)\b").expect("regex"));
    if start.is_match(text) {
        return Ok(Input {
            spec: label(text),
            kind: "query".into(),
            source: format!("(\n{}\n)", checked_query(text, &flag)?),
            table: None,
        });
    }
    if text.to_lowercase().ends_with(".sql") {
        let body = std::fs::read_to_string(text)
            .map_err(|e| invalid(format!("{flag}: the SQL file {text} cannot be read ({e})")))?;
        return Ok(Input {
            spec: label(text),
            kind: "file".into(),
            source: format!(
                "(\n{}\n)",
                checked_query(body.trim_start_matches('\u{feff}'), &flag)?
            ),
            table: None,
        });
    }
    let table = text.trim_matches('`').to_string();
    Ok(Input {
        spec: table.clone(),
        kind: "table".into(),
        source: executor.table_sql(&table)?,
        table: Some(table),
    })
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
            || self.left.as_deref().map_or(true, str::is_empty)
            || self.right.as_deref().map_or(true, str::is_empty)
    }
}

/// Column correspondences between the two sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Crosswalk {
    pub source: String,
    pub links: Vec<Link>,
    pub notes: Vec<String>,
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

fn tables_match(a: &str, b: &str) -> bool {
    let (pa, pb) = (table_parts(a), table_parts(b));
    if pa.is_empty() || pb.is_empty() {
        return false;
    }
    let n = pa.len().min(pb.len());
    pa[pa.len() - n..] == pb[pb.len() - n..]
}

/// A crosswalk from data: a list of `{left, right, status?, explanation?}` links, or a mapping
/// with `links` (and optional `left_table` / `right_table`, checked against the sides).
pub fn crosswalk_from_data(
    data: &Json,
    source: &str,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    let mut notes = Vec::new();
    let items = match data {
        Json::Array(items) => items.clone(),
        Json::Object(map) => {
            for (key, given) in [("left_table", left_table), ("right_table", right_table)] {
                if let (Some(Json::String(declared)), Some(given)) = (map.get(key), given) {
                    if !tables_match(declared, given) {
                        notes.push(format!(
                            "the crosswalk is for {key} {declared}, not {given}"
                        ));
                    }
                }
            }
            match map.get("links").or_else(|| map.get("columns")) {
                Some(Json::Array(items)) => items.clone(),
                _ => {
                    return Err(invalid(
                        "a crosswalk is a list of links or a mapping with a `links` list",
                    ))
                }
            }
        }
        _ => {
            return Err(invalid(
                "a crosswalk is a list of links or a mapping with a `links` list",
            ))
        }
    };
    let mut links = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Json::Object(m) = item else {
            return Err(invalid(format!(
                "crosswalk link {} must be a mapping with left and right",
                i + 1
            )));
        };
        let text = |k: &str| {
            m.get(k)
                .and_then(Json::as_str)
                .map(|s| s.trim().trim_matches('`').to_string())
                .filter(|s| !s.is_empty())
        };
        links.push(Link {
            left: text("left"),
            right: text("right"),
            status: text("status").unwrap_or_default(),
            explanation: text("explanation").unwrap_or_default(),
        });
    }
    Ok(Crosswalk {
        source: source.into(),
        links,
        notes,
    })
}

/// A crosswalk from a `.json` / `.yml` / `.yaml` file.
pub fn load_crosswalk(
    path: &Path,
    left_table: Option<&str>,
    right_table: Option<&str>,
) -> Result<Crosswalk, ReconcileError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        invalid(format!(
            "the crosswalk {} cannot be read ({e})",
            path.display()
        ))
    })?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let data: Json = if ext == "json" {
        serde_json::from_str(&text).map_err(|_| invalid("the crosswalk is not valid JSON"))?
    } else {
        let y: serde_yaml::Value =
            serde_yaml::from_str(&text).map_err(|_| invalid("the crosswalk is not valid YAML"))?;
        serde_json::to_value(y).map_err(|_| invalid("the crosswalk is not valid YAML"))?
    };
    crosswalk_from_data(&data, &path.display().to_string(), left_table, right_table)
}

// ------------------------------------------------------------------ the plan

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
    pub include_samples: bool,
    pub sample_limit: usize,
    pub standalone: bool,
    pub float_tolerance: f64,
    pub float_relative: f64,
    /// Per-column tolerances: `"amount=0.01, rate=0:1e-6, score=exact"`.
    pub tolerance: Option<String>,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        ReconcileOptions {
            ignore: Vec::new(),
            crosswalk: None,
            rules: Vec::new(),
            include_samples: false,
            sample_limit: DEFAULT_SAMPLE_LIMIT,
            standalone: false,
            float_tolerance: DEFAULT_FLOAT_ABSOLUTE,
            float_relative: DEFAULT_FLOAT_RELATIVE,
            tolerance: None,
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

fn listed(columns: &[Column]) -> String {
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
    let first = if rule_sql.is_empty() {
        "0".to_string()
    } else {
        format!(
            "CASE WHEN NOT kumo_mis THEN 0{} ELSE 0 END",
            (1..=rule_sql.len())
                .map(|j| format!(" WHEN kumo_p{j} THEN {j}"))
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
        if plan.standalone {
            totals.push(format!("COUNTIF(kumo_mis AND kumo_p{j}) AS s{j}"));
        }
    }
    if plan.include_samples {
        let order = (0..plan.keys.len())
            .map(|i| format!("kumo_k{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let fields: Vec<(String, String)> = plan
            .keys
            .iter()
            .enumerate()
            .map(|(i, (l, _))| (l.clone(), format!("kumo_k{i}")))
            .collect();
        let sample = |condition: &str, alias: &str| {
            json_rows(condition, &fields, &order, plan.sample_limit, alias)
        };
        let unexplained = "kumo_mis AND kumo_rule = 0";
        totals.push(sample(
            &format!("kumo_hl AND NOT kumo_hr AND {unexplained}"),
            "x_only_left",
        ));
        totals.push(sample(
            &format!("kumo_hr AND NOT kumo_hl AND {unexplained}"),
            "x_only_right",
        ));
        totals.push(sample(&format!("kumo_b AND {unexplained}"), "x_value"));
        for i in 0..plan.compared.len() {
            totals.push(sample(
                &format!("kumo_b AND kumo_m{i} AND kumo_rule = 0"),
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
        format!("kumo_c AS (SELECT *, {first} AS kumo_rule FROM kumo_f)"),
        "SELECT * FROM".to_string(),
        "(SELECT COUNT(*) AS left_rows FROM kumo_l) AS kumo_s1".to_string(),
        "CROSS JOIN (SELECT COUNT(*) AS right_rows FROM kumo_r) AS kumo_s2".to_string(),
        format!("CROSS JOIN (SELECT COUNTIF(kumo_n > 1) AS dup_left FROM (SELECT COUNT(*) AS kumo_n FROM kumo_l WHERE {not_null_l} GROUP BY {group_l}) AS kumo_g) AS kumo_s3"),
        format!("CROSS JOIN (SELECT COUNTIF(kumo_n > 1) AS dup_right FROM (SELECT COUNT(*) AS kumo_n FROM kumo_r WHERE {not_null_r} GROUP BY {group_r}) AS kumo_g) AS kumo_s4"),
        format!("CROSS JOIN (SELECT {} FROM kumo_c) AS kumo_t", totals.join(", ")),
    ]
    .join("\n")
}

/// Resolve both sides, the key, the columns to compare and the rules, and write the one
/// comparison query.
pub fn plan_reconcile(
    left: &str,
    right: &str,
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
    let lin = resolve_input(left, executor.as_executor(), "left")?;
    let rin = resolve_input(right, executor.as_executor(), "right")?;
    let key_specs = key_specs(keys)?;
    let lcols = executor.columns(&lin.source)?;
    let rcols = executor.columns(&rin.source)?;
    let mut notes: Vec<String> = options
        .crosswalk
        .as_ref()
        .map(|w| w.notes.clone())
        .unwrap_or_default();
    let links: Vec<Link> = options
        .crosswalk
        .as_ref()
        .map(|w| w.links.clone())
        .unwrap_or_default();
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
        explanations: column_explanations,
        notes,
        include_samples: options.include_samples,
        sample_limit: options.sample_limit,
        standalone: options.standalone,
        crosswalk: options.crosswalk.as_ref().map(|w| w.source.clone()),
        sql: String::new(),
        differs,
        comparisons,
        float_tolerance: defaults,
    };
    plan.sql = build_sql(&plan, &rule_texts, &needed);
    readonly(&plan.sql, "the comparison query")?;
    Ok(plan)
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

fn int(v: Option<&Json>) -> u64 {
    match v {
        Some(Json::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Some(Json::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn keys_of(v: Option<&Json>) -> Json {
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
    let plan = plan_reconcile(left, right, keys, executor, options)?;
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
