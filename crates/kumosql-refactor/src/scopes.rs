//! Saved scopes: named, rule-based slices of models, job history and BigQuery objects.
//!
//! A scope is a name plus a [`Rule`]. A record (a model, a job-history row, a table profile, a
//! BigQuery object) is in the scope when the rule matches it. Rules are trees:
//!
//! ```json
//! {"field": "submitter", "op": "in", "value": ["ana@x.com", "bo@x.com"]}   // a condition
//! {"all": [rule, ...]}                                                     // AND
//! {"any": [rule, ...]}                                                     // OR
//! {"not": rule}                                                            // NOT
//! {"scope": "my_team"}                                                     // in another saved scope
//! ```
//!
//! A scope can be built from other saved scopes; it can never refer to itself, directly or through
//! others ([`expand_rule`] refuses the cycle and names it). Text comparison is case-insensitive unless
//! a condition sets `"case_sensitive": true`. A field holding a list matches when any element does,
//! and a dotted field such as `labels.team` reads inside a nested object.
//!
//! A rule naming a field the data never has is an error ([`ScopeError::UnknownField`], with the
//! closest available field suggested), never a silent "matches nothing"; a record that merely lacks
//! a known field counts as null for it.
//!
//! `in_query` conditions ("is returned by SQL query") are validated as one read-only query when
//! parsed and are evaluated only through an explicit [`ValueSource`] (see
//! [`crate::scope_queries`]); without one they are an error, so nothing ever runs by accident.
//!
//! Scopes saved by earlier versions (`{"name", "fields": {field: [values]}}`) are migrated to rules on
//! load, and every saved scope carries `applies_to`, its data domains.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use indexmap::IndexMap;
use kumosql_analysis::TableProfile;
use kumosql_pipeline::{ObservedRead, Pipeline};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};

use crate::util::{close_match, fold, glob_match, is_blank, parse_naive, py_str, quoted};
use crate::workspace::Workspace;

pub const SECTION: &str = "scopes";
pub const MAX_SCOPES: usize = 200;
pub const MAX_VALUES: usize = 5000;
pub const MAX_NODES: usize = 500;
pub const MAX_DEPTH: usize = 8;
pub const MAX_PATTERN: usize = 500;
pub const MAX_QUERY_CHARS: usize = 20_000;

/// Fields of a pipeline model. `tag` lists the object's tags, `catalog` its catalogs.
pub const MODEL_FIELDS: &[&str] = &[
    "project",
    "dataset",
    "table",
    "name",
    "model",
    "kind",
    "path",
    "depends_on",
    "tag",
    "catalog",
];
/// Fields a table profile adds to a model.
pub const PROFILE_FIELDS: &[&str] = &[
    "grain_status",
    "grain_keys",
    "columns",
    "column_count",
    "profile_complete",
    "row_filters",
];
/// Fields every job-history record carries, beside its source-specific ones.
pub const JOB_FIELDS: &[&str] = &[
    "job_id",
    "creation_time",
    "destination",
    "referenced_tables",
];
/// Columns of `INFORMATION_SCHEMA.JOBS`, offered before any job history is loaded.
pub const JOBS_VIEW_COLUMNS: &[(&str, &str)] = &[
    ("user_email", "text"),
    ("project_id", "text"),
    ("job_type", "text"),
    ("statement_type", "text"),
    ("priority", "text"),
    ("state", "text"),
    ("reservation_id", "text"),
    ("labels", "list"),
    ("total_bytes_billed", "number"),
    ("total_bytes_processed", "number"),
    ("total_slot_ms", "number"),
    ("creation_time", "time"),
    ("start_time", "time"),
    ("end_time", "time"),
];
/// Fields of the objects inside BigQuery datasets that tags and catalogs are set on.
pub const OBJECT_FIELDS: &[&str] = &[
    "project",
    "dataset",
    "schema",
    "name",
    "table",
    "full_name",
    "type",
    "kind",
    "source",
    "path",
    "model",
];
/// The built-in data domains a scope can apply to: key, then the name shown in Settings.
pub const DOMAINS: &[(&str, &str)] = &[
    ("models", "Dataform models"),
    ("jobs", "Job history"),
    ("bigquery", "BigQuery tables"),
];

// ---------------------------------------------------------------------------------- errors

/// Why a scope, a rule or a request on them cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeError {
    /// The rule or scope is malformed, refers to an unsaved scope, or forms a cycle.
    Invalid(String),
    /// The rule names a field the data does not have.
    UnknownField(String),
    /// An `in_query` condition could not be evaluated.
    Query(String),
    /// The settings file could not be written.
    State(String),
}

impl ScopeError {
    pub fn message(&self) -> &str {
        match self {
            ScopeError::Invalid(m)
            | ScopeError::UnknownField(m)
            | ScopeError::Query(m)
            | ScopeError::State(m) => m,
        }
    }
}

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ScopeError {}

pub type Result<T> = std::result::Result<T, ScopeError>;

fn invalid(message: impl Into<String>) -> ScopeError {
    ScopeError::Invalid(message.into())
}

// ---------------------------------------------------------------------------------- operators

/// A condition's operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Op {
    Eq,
    Ne,
    In,
    NotIn,
    Prefix,
    Suffix,
    Contains,
    Glob,
    Regex,
    Gt,
    Gte,
    Lt,
    Lte,
    InQuery,
    IsNull,
    NotNull,
}

/// Every operator with its label, in the reference's order.
pub const OPERATORS: &[(Op, &str, &str)] = &[
    (Op::Eq, "eq", "equals"),
    (Op::Ne, "ne", "does not equal"),
    (Op::In, "in", "is one of"),
    (Op::NotIn, "not_in", "is not one of"),
    (Op::Prefix, "prefix", "starts with"),
    (Op::Suffix, "suffix", "ends with"),
    (Op::Contains, "contains", "contains"),
    (Op::Glob, "glob", "matches pattern"),
    (Op::Regex, "regex", "matches regex"),
    (Op::Gt, "gt", "is greater than"),
    (Op::Gte, "gte", "is at least"),
    (Op::Lt, "lt", "is less than"),
    (Op::Lte, "lte", "is at most"),
    (Op::InQuery, "in_query", "is returned by SQL query"),
    (Op::IsNull, "is_null", "is empty"),
    (Op::NotNull, "not_null", "is not empty"),
];

const ALIASES: &[(&str, &str)] = &[
    ("==", "eq"),
    ("=", "eq"),
    ("!=", "ne"),
    ("<>", "ne"),
    (">", "gt"),
    (">=", "gte"),
    ("<", "lt"),
    ("<=", "lte"),
    ("starts_with", "prefix"),
    ("ends_with", "suffix"),
    ("like", "glob"),
    ("matches", "regex"),
];

impl Op {
    pub fn parse(text: &str) -> Option<Op> {
        let key = ALIASES
            .iter()
            .find(|(alias, _)| *alias == text)
            .map(|(_, key)| *key)
            .unwrap_or(text);
        OPERATORS
            .iter()
            .find(|(_, k, _)| *k == key)
            .map(|(op, _, _)| *op)
    }

    pub fn as_str(self) -> &'static str {
        OPERATORS
            .iter()
            .find(|(op, _, _)| *op == self)
            .map(|(_, k, _)| *k)
            .unwrap_or("eq")
    }

    pub fn label(self) -> &'static str {
        OPERATORS
            .iter()
            .find(|(op, _, _)| *op == self)
            .map(|(_, _, l)| *l)
            .unwrap_or("equals")
    }

    fn is_list(self) -> bool {
        matches!(self, Op::In | Op::NotIn)
    }

    fn takes_no_value(self) -> bool {
        matches!(self, Op::IsNull | Op::NotNull)
    }
}

// ---------------------------------------------------------------------------------- rules

/// One condition of a rule.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    pub field: String,
    pub op: Op,
    /// A scalar for single-value operators, an array for `in`/`not_in`, absent otherwise.
    pub value: Option<Value>,
    /// The read-only SQL of an `in_query` condition.
    pub query: Option<String>,
    /// The result column of an `in_query` condition (default: the first).
    pub column: Option<String>,
    pub case_sensitive: bool,
}

/// A rule tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    Condition(Condition),
    All(Vec<Rule>),
    Any(Vec<Rule>),
    Not(Box<Rule>),
    /// In another saved scope (by name).
    Scope(String),
}

impl Rule {
    /// The JSON shape saved in `state.json`.
    pub fn to_json(&self) -> Value {
        match self {
            Rule::Scope(name) => json!({"scope": name}),
            Rule::All(children) => {
                json!({"all": children.iter().map(Rule::to_json).collect::<Vec<_>>()})
            }
            Rule::Any(children) => {
                json!({"any": children.iter().map(Rule::to_json).collect::<Vec<_>>()})
            }
            Rule::Not(child) => json!({"not": child.to_json()}),
            Rule::Condition(c) => {
                let mut out = Map::new();
                out.insert("field".into(), json!(c.field));
                out.insert("op".into(), json!(c.op.as_str()));
                if let Some(value) = &c.value {
                    out.insert("value".into(), value.clone());
                }
                if let Some(query) = &c.query {
                    out.insert("query".into(), json!(query));
                }
                if let Some(column) = &c.column {
                    out.insert("column".into(), json!(column));
                }
                if c.case_sensitive {
                    out.insert("case_sensitive".into(), json!(true));
                }
                Value::Object(out)
            }
        }
    }

    /// A one-line reading, e.g. `submitter is one of [a, b] AND NOT project equals x`.
    pub fn describe(&self) -> String {
        describe_rule(self, true)
    }

    /// Every field the rule names, in first-use order (scope references are not followed).
    pub fn fields(&self) -> Vec<String> {
        let mut found = Vec::new();
        fn walk(rule: &Rule, found: &mut Vec<String>) {
            match rule {
                Rule::Scope(_) => {}
                Rule::Condition(c) => {
                    if !found.contains(&c.field) {
                        found.push(c.field.clone());
                    }
                }
                Rule::Not(child) => walk(child, found),
                Rule::All(children) | Rule::Any(children) => {
                    for child in children {
                        walk(child, found);
                    }
                }
            }
        }
        walk(self, &mut found);
        found
    }

    /// Names of the saved scopes this rule refers to directly.
    pub fn references(&self) -> Vec<String> {
        let mut found = Vec::new();
        fn walk(rule: &Rule, found: &mut Vec<String>) {
            match rule {
                Rule::Scope(name) => {
                    if !found.contains(name) {
                        found.push(name.clone());
                    }
                }
                Rule::Condition(_) => {}
                Rule::Not(child) => walk(child, found),
                Rule::All(children) | Rule::Any(children) => {
                    for child in children {
                        walk(child, found);
                    }
                }
            }
        }
        walk(self, &mut found);
        found
    }

    /// The `in_query` conditions of the (expanded) rule.
    pub fn query_conditions(&self) -> Vec<&Condition> {
        let mut found = Vec::new();
        fn walk<'r>(rule: &'r Rule, found: &mut Vec<&'r Condition>) {
            match rule {
                Rule::Condition(c) if c.op == Op::InQuery => found.push(c),
                Rule::Condition(_) | Rule::Scope(_) => {}
                Rule::Not(child) => walk(child, found),
                Rule::All(children) | Rule::Any(children) => {
                    for child in children {
                        walk(child, found);
                    }
                }
            }
        }
        walk(self, &mut found);
        found
    }
}

/// `rule_fields`: every field a rule names, in first-use order.
pub fn rule_fields(rule: &Rule) -> Vec<String> {
    rule.fields()
}

/// Validate a JSON-shaped rule and return it normalized.
pub fn parse_rule(data: &Value) -> Result<Rule> {
    let mut count = 0usize;
    parse_node(data, 0, &mut count)
}

fn parse_node(data: &Value, depth: usize, count: &mut usize) -> Result<Rule> {
    *count += 1;
    if *count > MAX_NODES {
        return Err(invalid(format!(
            "a rule can have at most {MAX_NODES} conditions and groups"
        )));
    }
    if depth > MAX_DEPTH {
        return Err(invalid(format!(
            "rule groups can nest at most {MAX_DEPTH} levels deep"
        )));
    }
    let Some(map) = data.as_object() else {
        return Err(invalid("a rule must be an object"));
    };
    let kinds: Vec<&str> = ["all", "any", "not", "field", "scope"]
        .into_iter()
        .filter(|k| map.contains_key(*k))
        .collect();
    if kinds.len() != 1 {
        return Err(invalid(
            "a rule needs exactly one of \"field\", \"all\", \"any\", \"not\" or \"scope\"",
        ));
    }
    match kinds[0] {
        "scope" => match map.get("scope") {
            Some(Value::String(name)) if !name.trim().is_empty() => {
                Ok(Rule::Scope(name.trim().to_string()))
            }
            _ => Err(invalid("a scope reference needs the name of a saved scope")),
        },
        kind @ ("all" | "any") => {
            let children = match map.get(kind) {
                Some(Value::Array(items)) if !items.is_empty() => items,
                _ => {
                    return Err(invalid(format!(
                        "\"{kind}\" needs a non-empty list of rules"
                    )))
                }
            };
            let parsed = children
                .iter()
                .map(|child| parse_node(child, depth + 1, count))
                .collect::<Result<Vec<_>>>()?;
            Ok(if kind == "all" {
                Rule::All(parsed)
            } else {
                Rule::Any(parsed)
            })
        }
        "not" => Ok(Rule::Not(Box::new(parse_node(
            map.get("not").unwrap_or(&Value::Null),
            depth + 1,
            count,
        )?))),
        _ => parse_condition(map).map(Rule::Condition),
    }
}

fn split_pasted(text: &str) -> Vec<Value> {
    text.split([',', ';', '\n', '\r'])
        .map(|s| Value::String(s.to_string()))
        .collect()
}

fn parse_condition(data: &Map<String, Value>) -> Result<Condition> {
    let name = match data.get("field") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.trim().to_string(),
        _ => return Err(invalid("a condition needs a field name")),
    };
    let op_value = data.get("op").cloned().unwrap_or_else(|| json!("eq"));
    let op = op_value.as_str().and_then(Op::parse).ok_or_else(|| {
        let shown = match &op_value {
            Value::String(s) => quoted(s),
            other => other.to_string(),
        };
        let all: Vec<&str> = OPERATORS.iter().map(|(_, k, _)| *k).collect();
        invalid(format!(
            "unknown operator {shown} for {}; use one of {}",
            quoted(&name),
            all.join(", ")
        ))
    })?;
    let mut condition = Condition {
        field: name.clone(),
        op,
        value: None,
        query: None,
        column: None,
        case_sensitive: false,
    };
    let opname = op.as_str();
    if op == Op::InQuery {
        let sql = match data.get("query") {
            Some(Value::String(sql)) if !sql.trim().is_empty() => sql,
            _ => {
                return Err(invalid(format!(
                    "{opname} on {} needs a SQL query",
                    quoted(&name)
                )))
            }
        };
        if sql.chars().count() > MAX_QUERY_CHARS {
            return Err(invalid(format!(
                "the query for {} is longer than {MAX_QUERY_CHARS} characters",
                quoted(&name)
            )));
        }
        if !is_blank(data.get("value")) {
            return Err(invalid(format!(
                "{opname} on {} takes a query, not a value",
                quoted(&name)
            )));
        }
        // read-only before anything can run it
        crate::scope_queries::validate_query(sql)
            .map_err(|e| invalid(format!("the query for {}: {e}", quoted(&name))))?;
        condition.query = Some(sql.trim().to_string());
        match data.get("column") {
            None | Some(Value::Null) => {}
            Some(Value::String(c)) if c.is_empty() => {}
            Some(Value::String(c)) => condition.column = Some(c.trim().to_string()),
            Some(_) => {
                return Err(invalid(format!(
                    "the column for {} must be text",
                    quoted(&name)
                )))
            }
        }
    } else if op.takes_no_value() {
        if !is_blank(data.get("value")) {
            return Err(invalid(format!(
                "{opname} on {} takes no value",
                quoted(&name)
            )));
        }
    } else if op.is_list() {
        let values: Vec<Value> = match data.get("value") {
            Some(Value::String(text)) => split_pasted(text),
            Some(n @ Value::Number(_)) => vec![n.clone()],
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        if values.is_empty() || values.len() > MAX_VALUES {
            return Err(invalid(format!(
                "{opname} on {} needs a list of values",
                quoted(&name)
            )));
        }
        if values
            .iter()
            .any(|v| matches!(v, Value::Array(_) | Value::Object(_) | Value::Null))
        {
            return Err(invalid(format!(
                "values for {} must be text, numbers or booleans",
                quoted(&name)
            )));
        }
        let mut cleaned: Vec<Value> = Vec::new();
        for value in values {
            let value = match value {
                Value::String(s) => Value::String(s.trim().to_string()),
                other => other,
            };
            if value == Value::String(String::new()) || cleaned.contains(&value) {
                continue;
            }
            cleaned.push(value);
        }
        if cleaned.is_empty() {
            return Err(invalid(format!(
                "{opname} on {} needs at least one value",
                quoted(&name)
            )));
        }
        condition.value = Some(Value::Array(cleaned));
    } else {
        let value = match data.get("value") {
            Some(Value::String(s)) => Value::String(s.trim().to_string()),
            Some(other) => other.clone(),
            None => Value::Null,
        };
        if is_blank(Some(&value)) || matches!(value, Value::Array(_) | Value::Object(_)) {
            return Err(invalid(format!(
                "{opname} on {} needs a value",
                quoted(&name)
            )));
        }
        if op == Op::Regex {
            let pattern = py_str(&value);
            if pattern.chars().count() > MAX_PATTERN {
                return Err(invalid(format!(
                    "regex for {} is longer than {MAX_PATTERN} characters",
                    quoted(&name)
                )));
            }
            if let Err(error) = Regex::new(&pattern) {
                return Err(invalid(format!(
                    "invalid regex for {}: {error}",
                    quoted(&name)
                )));
            }
        }
        condition.value = Some(value);
    }
    if data.get("case_sensitive").is_some_and(crate::util::truthy) {
        condition.case_sensitive = true;
    }
    Ok(condition)
}

fn describe_rule(rule: &Rule, top: bool) -> String {
    match rule {
        Rule::Scope(name) => format!("in scope “{name}”"),
        Rule::Condition(c) => {
            let label = c.op.label();
            if c.op.takes_no_value() {
                return format!("{} {label}", c.field);
            }
            if c.op == Op::InQuery {
                let query = c.query.as_deref().unwrap_or("");
                let snippet = query.split_whitespace().collect::<Vec<_>>().join(" ");
                let short: String = snippet.chars().take(60).collect();
                let more = if snippet.chars().count() > 60 {
                    "…"
                } else {
                    ""
                };
                return format!("{} {label} “{short}{more}”", c.field);
            }
            let shown = match &c.value {
                Some(Value::Array(items)) => format!(
                    "[{}]",
                    items.iter().map(py_str).collect::<Vec<_>>().join(", ")
                ),
                Some(value) => py_str(value),
                None => String::new(),
            };
            format!("{} {label} {shown}", c.field)
        }
        Rule::Not(child) => format!("NOT {}", describe_rule(child, false)),
        Rule::All(children) | Rule::Any(children) => {
            let word = if matches!(rule, Rule::All(_)) {
                "AND"
            } else {
                "OR"
            };
            let text = children
                .iter()
                .map(|c| describe_rule(c, false))
                .collect::<Vec<_>>()
                .join(&format!(" {word} "));
            if top || children.len() == 1 {
                text
            } else {
                format!("({text})")
            }
        }
    }
}

// ---------------------------------------------------------------------------------- matching

/// The values an `in_query` condition stands for. Implemented by [`crate::scope_queries`]
/// (which runs the query only under its byte cap and caches the answer).
pub trait ValueSource {
    /// The query's values, case-folded unless `case_sensitive`.
    fn values_for(
        &self,
        query: &str,
        column: Option<&str>,
        case_sensitive: bool,
    ) -> Result<BTreeSet<String>>;
}

/// A value source for offline use: every `in_query` condition is an error, so no query ever runs
/// without being asked.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoQueries;

impl ValueSource for NoQueries {
    fn values_for(&self, query: &str, _: Option<&str>, _: bool) -> Result<BTreeSet<String>> {
        let snippet: String = query.chars().take(40).collect();
        Err(ScopeError::Query(format!(
            "the condition “is returned by SQL query” ({snippet}) needs a query runner; none was given, so nothing was run"
        )))
    }
}

/// Fixed answers for `in_query` conditions (tests, or values the caller already holds).
#[derive(Debug, Clone, Default)]
pub struct StaticValues(pub BTreeMap<String, Vec<String>>);

impl ValueSource for StaticValues {
    fn values_for(&self, query: &str, _: Option<&str>, cs: bool) -> Result<BTreeSet<String>> {
        let found = self
            .0
            .get(query.trim())
            .ok_or_else(|| ScopeError::Query(format!("no values for the query {query}")))?;
        Ok(found
            .iter()
            .map(|v| if cs { v.clone() } else { fold(v) })
            .collect())
    }
}

fn texts(value: Option<&Value>, case_sensitive: bool) -> Vec<String> {
    let items: Vec<&Value> = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().filter(|v| !v.is_null()).collect(),
        Some(other) => vec![other],
    };
    items
        .into_iter()
        .map(|item| {
            let text = match item {
                Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
                other => py_str(other),
            };
            if case_sensitive {
                text
            } else {
                fold(&text)
            }
        })
        .collect()
}

/// Read a field of a record: exact name, then ignoring case, then a dotted path into objects.
pub fn lookup<'r>(record: &'r Map<String, Value>, name: &str) -> Option<&'r Value> {
    if let Some(value) = record.get(name) {
        return Some(value);
    }
    let folded = fold(name);
    if let Some((_, value)) = record.iter().find(|(k, _)| fold(k) == folded) {
        return Some(value);
    }
    let (head, rest) = name.split_once('.')?;
    match lookup(record, head) {
        Some(Value::Object(inner)) => lookup(inner, rest),
        _ => None,
    }
}

fn ordered(actual: &str, wanted: &str, op: Op) -> bool {
    use std::cmp::Ordering;
    let number = |t: &str| t.trim().parse::<f64>().ok();
    let ordering: Option<Ordering> = match (number(actual), number(wanted)) {
        (Some(a), Some(b)) => a.partial_cmp(&b),
        _ => match (parse_naive(actual), parse_naive(wanted)) {
            (Some(a), Some(b)) => Some(a.cmp(&b)),
            _ => Some(actual.cmp(wanted)),
        },
    };
    let Some(ordering) = ordering else {
        return false; // NaN compares false, as in Python
    };
    match op {
        Op::Gt => ordering == Ordering::Greater,
        Op::Gte => ordering != Ordering::Less,
        Op::Lt => ordering == Ordering::Less,
        _ => ordering != Ordering::Greater,
    }
}

fn condition_matches(
    c: &Condition,
    record: &Map<String, Value>,
    values: &dyn ValueSource,
) -> Result<bool> {
    let actual = lookup(record, &c.field);
    if c.op.takes_no_value() {
        let empty = match actual {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(Value::Array(a)) => a.is_empty(),
            _ => false,
        };
        return Ok(if c.op == Op::IsNull { empty } else { !empty });
    }
    let cs = c.case_sensitive;
    let have = texts(actual, cs);
    if c.op == Op::InQuery {
        let wanted = values.values_for(
            c.query.as_deref().unwrap_or_default(),
            c.column.as_deref(),
            cs,
        )?;
        return Ok(have.iter().any(|t| wanted.contains(t)));
    }
    if matches!(c.op, Op::Ne | Op::NotIn) {
        let positive = Condition {
            op: if c.op == Op::Ne { Op::Eq } else { Op::In },
            ..c.clone()
        };
        return Ok(!condition_matches(&positive, record, values)?);
    }
    if have.is_empty() {
        return Ok(false);
    }
    let wanted = texts(c.value.as_ref(), cs);
    let Some(first) = wanted.first() else {
        return Ok(false);
    };
    Ok(match c.op {
        Op::Eq => have.iter().any(|t| t == first),
        Op::In => {
            let set: BTreeSet<&String> = wanted.iter().collect();
            have.iter().any(|t| set.contains(t))
        }
        Op::Prefix => have.iter().any(|t| t.starts_with(first.as_str())),
        Op::Suffix => have.iter().any(|t| t.ends_with(first.as_str())),
        Op::Contains => have.iter().any(|t| t.contains(first.as_str())),
        Op::Glob => have.iter().any(|t| glob_match(first, t)),
        Op::Regex => {
            let pattern = c.value.as_ref().map(py_str).unwrap_or_default();
            let Ok(compiled) = RegexBuilder::new(&pattern).case_insensitive(!cs).build() else {
                return Ok(false);
            };
            texts(actual, true).iter().any(|t| compiled.is_match(t))
        }
        _ => have.iter().any(|t| ordered(t, first, c.op)),
    })
}

/// Evaluate an expanded rule (no scope references left) on one record.
pub fn evaluate_rule(
    rule: &Rule,
    record: &Map<String, Value>,
    values: &dyn ValueSource,
) -> Result<bool> {
    match rule {
        Rule::Scope(_) => Err(invalid(
            "scope references must be expanded before evaluation",
        )),
        Rule::Condition(c) => condition_matches(c, record, values),
        Rule::Not(child) => Ok(!evaluate_rule(child, record, values)?),
        Rule::All(children) => {
            for child in children {
                if !evaluate_rule(child, record, values)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Rule::Any(children) => {
            for child in children {
                if evaluate_rule(child, record, values)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

/// Saved scopes by case-folded name, for expanding references.
pub type ScopeLookup = BTreeMap<String, Scope>;

/// A lookup over `scopes`.
pub fn lookup_of(scopes: &[Scope]) -> ScopeLookup {
    scopes.iter().map(|s| (fold(&s.name), s.clone())).collect()
}

/// `rule` with every scope reference replaced by that scope's rule. `stack` is the chain of
/// (case-folded) scopes being expanded; a cycle or an unknown scope is an error.
pub fn expand_rule(rule: &Rule, lookup: &ScopeLookup, stack: &[String]) -> Result<Rule> {
    match rule {
        Rule::Scope(reference) => {
            let key = fold(reference);
            if let Some(position) = stack.iter().position(|s| *s == key) {
                let mut chain: Vec<String> = stack[position..].to_vec();
                chain.push(key);
                return Err(invalid(format!(
                    "scopes cannot refer to themselves: {}",
                    chain.join(" → ")
                )));
            }
            let target = lookup.get(&key).ok_or_else(|| {
                invalid(format!(
                    "refers to scope {}, which is not saved",
                    quoted(reference)
                ))
            })?;
            let mut deeper = stack.to_vec();
            deeper.push(key);
            expand_rule(&target.rule, lookup, &deeper)
        }
        Rule::Not(child) => Ok(Rule::Not(Box::new(expand_rule(child, lookup, stack)?))),
        Rule::All(children) => Ok(Rule::All(
            children
                .iter()
                .map(|c| expand_rule(c, lookup, stack))
                .collect::<Result<_>>()?,
        )),
        Rule::Any(children) => Ok(Rule::Any(
            children
                .iter()
                .map(|c| expand_rule(c, lookup, stack))
                .collect::<Result<_>>()?,
        )),
        Rule::Condition(_) => Ok(rule.clone()),
    }
}

/// Migrate the older `{field: [values]}` shape to a rule: one condition per field joined with AND;
/// a trailing `*` becomes a `prefix` (or a `glob` when the value has other stars).
pub fn rule_from_fields(fields: &Value) -> Result<Rule> {
    let Some(map) = fields.as_object().filter(|m| !m.is_empty()) else {
        return Err(invalid("a scope needs at least one field"));
    };
    let mut nodes = Vec::new();
    for (name, values) in map {
        if name.trim().is_empty() {
            return Err(invalid("field names must be non-empty text"));
        }
        let Some(items) = values.as_array() else {
            return Err(invalid(format!(
                "values for {} must be a list of text",
                quoted(name)
            )));
        };
        if items.len() > MAX_VALUES || items.iter().any(|v| !v.is_string()) {
            return Err(invalid(format!(
                "values for {} must be a list of text",
                quoted(name)
            )));
        }
        let mut cleaned: Vec<String> = Vec::new();
        for item in items.iter().filter_map(Value::as_str) {
            let trimmed = item.trim();
            if !trimmed.is_empty() && !cleaned.iter().any(|c| c == trimmed) {
                cleaned.push(trimmed.to_string());
            }
        }
        if cleaned.is_empty() {
            return Err(invalid(format!(
                "field {} needs at least one value",
                quoted(name)
            )));
        }
        let field = name.trim();
        let exact: Vec<Value> = cleaned
            .iter()
            .filter(|v| !v.ends_with('*'))
            .map(|v| json!(v))
            .collect();
        let mut parts = Vec::new();
        if !exact.is_empty() {
            parts.push(json!({"field": field, "op": "in", "value": exact}));
        }
        for pattern in cleaned.iter().filter(|v| v.ends_with('*')) {
            if pattern.matches('*').count() == 1 {
                parts.push(
                    json!({"field": field, "op": "prefix", "value": &pattern[..pattern.len() - 1]}),
                );
            } else {
                parts.push(json!({"field": field, "op": "glob", "value": pattern}));
            }
        }
        nodes.push(if parts.len() == 1 {
            parts.remove(0)
        } else {
            json!({ "any": parts })
        });
    }
    let rule = if nodes.len() == 1 {
        nodes.remove(0)
    } else {
        json!({ "all": nodes })
    };
    parse_rule(&rule)
}

// ---------------------------------------------------------------------------------- domains

/// Validate a list of domain keys against `known` (key -> name); returns them in `known`'s order.
pub fn parse_domains(data: &Value, known: &IndexMap<String, String>) -> Result<Vec<String>> {
    let Some(items) = data.as_array() else {
        return Err(invalid("\"applies_to\" must be a list of data domains"));
    };
    let mut wanted = Vec::new();
    for item in items {
        let key = item.as_str().map(str::trim).map(|k| {
            if k.starts_with(crate::data_sources::PREFIX) {
                k.to_string()
            } else {
                fold(k)
            }
        });
        match key {
            Some(key) if known.contains_key(&key) => wanted.push(key),
            _ => {
                let shown = match item {
                    Value::String(s) => quoted(s),
                    other => other.to_string(),
                };
                return Err(invalid(format!(
                    "unknown data domain {shown}. Choose from: {}",
                    known.keys().cloned().collect::<Vec<_>>().join(", ")
                )));
            }
        }
    }
    if wanted.is_empty() {
        return Err(invalid("a scope must apply to at least one data domain"));
    }
    Ok(known
        .keys()
        .filter(|k| wanted.contains(k))
        .cloned()
        .collect())
}

/// The built-in domains.
pub fn builtin_domains() -> IndexMap<String, String> {
    DOMAINS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The built-in domains followed by one `source:<id>` domain per saved data source.
pub fn all_domains(ws: &Workspace) -> IndexMap<String, String> {
    let mut domains = builtin_domains();
    domains.extend(crate::data_sources::domains(ws));
    domains
}

/// The domains a rule over `fields` can be evaluated on (how scopes applied before `applies_to`).
/// `source_columns` maps `source:<id>` to the result columns of populated data sources.
pub fn infer_domains(
    fields: &[String],
    source_columns: &IndexMap<String, Vec<String>>,
) -> Vec<String> {
    let names: BTreeSet<String> = fields
        .iter()
        .map(|f| fold(f.split('.').next().unwrap_or(f)))
        .collect();
    let model: BTreeSet<String> = MODEL_FIELDS
        .iter()
        .chain(PROFILE_FIELDS)
        .map(|f| fold(f))
        .collect();
    let job: BTreeSet<String> = JOB_FIELDS
        .iter()
        .map(|f| fold(f))
        .chain(JOBS_VIEW_COLUMNS.iter().map(|(c, _)| fold(c)))
        .collect();
    let object: BTreeSet<String> = OBJECT_FIELDS.iter().map(|f| fold(f)).collect();
    let mut domains: Vec<String> = Vec::new();
    if names.is_subset(&model) {
        domains.push("models".into());
    }
    if names.is_subset(&job) || !names.is_subset(&model) {
        domains.push("jobs".into());
    }
    if names.is_subset(&object) {
        domains.push("bigquery".into());
    }
    for (key, columns) in source_columns {
        let cols: BTreeSet<String> = columns.iter().map(|c| fold(c)).collect();
        if names.is_subset(&cols) {
            domains.push(key.clone());
            if domains.iter().any(|d| d == "jobs") && !names.is_subset(&job) {
                domains.retain(|d| d != "jobs");
            }
        }
    }
    if domains.is_empty() {
        DOMAINS.iter().map(|(k, _)| k.to_string()).collect()
    } else {
        domains
    }
}

// ---------------------------------------------------------------------------------- scopes

/// A named rule and the data domains it applies to.
#[derive(Debug, Clone, PartialEq)]
pub struct Scope {
    pub name: String,
    pub rule: Rule,
    applies_to: Option<Vec<String>>,
}

impl Scope {
    /// Plan a standalone scope against models and any supplied job records.
    pub fn plan(&self, observed_reads: &[Map<String, Value>]) -> Result<ScopePlan> {
        plan_scope_with(
            self,
            observed_reads,
            &ScopeLookup::new(),
            &builtin_domains(),
            &[],
        )
    }

    /// Select model keys directly from inline (name, SQL) pairs without external lookups.
    pub fn keys_sql(
        &self,
        queries: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Result<BTreeSet<String>> {
        scope_keys(
            &Pipeline::from_queries(queries, None),
            self,
            &ScopeLookup::new(),
            None,
            &RecordContext::default(),
            &[],
            &NoQueries,
        )
    }

    /// A scope from a parsed rule. `applies_to` keys must already be valid domains.
    pub fn new(name: impl Into<String>, rule: Rule, applies_to: Option<Vec<String>>) -> Self {
        Scope {
            name: name.into(),
            rule,
            applies_to,
        }
    }

    /// A scope from the older `{field: [values]}` shape.
    pub fn from_fields(name: impl Into<String>, fields: &Value) -> Result<Self> {
        Ok(Scope::new(name, rule_from_fields(fields)?, None))
    }

    /// Whether `applies_to` was given (saved scopes always have it).
    pub fn has_explicit_domains(&self) -> bool {
        self.applies_to.is_some()
    }

    /// The data domains this scope applies to. A scope without the list applies to the domains
    /// its own (unexpanded) fields can be evaluated on; one that refers to other scopes then
    /// applies to every built-in domain.
    pub fn applies_to(&self) -> Vec<String> {
        if let Some(domains) = &self.applies_to {
            return domains.clone();
        }
        if !self.rule.references().is_empty() {
            return DOMAINS.iter().map(|(k, _)| k.to_string()).collect();
        }
        infer_domains(&self.rule.fields(), &IndexMap::new())
    }

    pub fn applies_to_domain(&self, domain: &str) -> bool {
        self.applies_to().iter().any(|d| d == domain)
    }

    /// The plain `field in values` conditions of the rule (older API).
    pub fn fields(&self) -> BTreeMap<String, Vec<String>> {
        let nodes: Vec<&Rule> = match &self.rule {
            Rule::All(children) => children.iter().collect(),
            other => vec![other],
        };
        let mut found = BTreeMap::new();
        for node in nodes {
            if let Rule::Condition(c) = node {
                if c.op == Op::In {
                    if let Some(Value::Array(values)) = &c.value {
                        found.insert(c.field.clone(), values.iter().map(py_str).collect());
                    }
                }
            }
        }
        found
    }

    pub fn references(&self) -> Vec<String> {
        self.rule.references()
    }

    /// The rule with referenced scopes inlined.
    pub fn expanded_rule(&self, lookup: &ScopeLookup) -> Result<Rule> {
        if self.references().is_empty() {
            return Ok(self.rule.clone());
        }
        expand_rule(&self.rule, lookup, &[fold(&self.name)])
    }

    /// Every field of the expanded rule.
    pub fn fields_used(&self, lookup: &ScopeLookup) -> Result<Vec<String>> {
        Ok(self.expanded_rule(lookup)?.fields())
    }

    pub fn describe(&self) -> String {
        self.rule.describe()
    }

    /// Whether `record` satisfies the rule (offline: `in_query` conditions are an error).
    pub fn matches(&self, record: &Map<String, Value>, lookup: &ScopeLookup) -> Result<bool> {
        self.matches_with(record, lookup, &NoQueries)
    }

    /// Whether `record` satisfies the rule, with `values` answering `in_query` conditions.
    pub fn matches_with(
        &self,
        record: &Map<String, Value>,
        lookup: &ScopeLookup,
        values: &dyn ValueSource,
    ) -> Result<bool> {
        evaluate_rule(&self.expanded_rule(lookup)?, record, values)
    }

    /// The records the scope matches.
    pub fn filter<'r>(
        &self,
        records: &'r [Map<String, Value>],
        lookup: &ScopeLookup,
        values: &dyn ValueSource,
    ) -> Result<Vec<&'r Map<String, Value>>> {
        let rule = self.expanded_rule(lookup)?;
        let mut out = Vec::new();
        for record in records {
            if evaluate_rule(&rule, record, values)? {
                out.push(record);
            }
        }
        Ok(out)
    }

    /// Rule fields absent from `available` (ignoring case; `a.b` needs `a`).
    pub fn unknown_fields(
        &self,
        available: &[String],
        lookup: &ScopeLookup,
    ) -> Result<Vec<String>> {
        let known: BTreeSet<String> = available.iter().map(|a| fold(a)).collect();
        Ok(self
            .fields_used(lookup)?
            .into_iter()
            .filter(|name| {
                !known.contains(&fold(name))
                    && !known.contains(&fold(name.split('.').next().unwrap_or(name)))
            })
            .collect())
    }

    /// An [`ScopeError::UnknownField`] naming every rule field `subject` lacks, with the closest
    /// available field suggested for each.
    pub fn require_fields(
        &self,
        available: &[String],
        subject: &str,
        lookup: &ScopeLookup,
    ) -> Result<()> {
        let mut sorted: Vec<String> = available.to_vec();
        sorted.sort_by_key(|a| fold(a));
        sorted.dedup();
        let missing = self.unknown_fields(&sorted, lookup)?;
        if missing.is_empty() {
            return Ok(());
        }
        let folded: Vec<String> = sorted.iter().map(|a| fold(a)).collect();
        let hints: Vec<String> = missing
            .iter()
            .map(|name| match close_match(&fold(name), &folded) {
                Some(close) => {
                    let original = sorted
                        .iter()
                        .find(|a| fold(a) == *close)
                        .cloned()
                        .unwrap_or_else(|| close.clone());
                    format!("{} (did you mean {}?)", quoted(name), quoted(&original))
                }
                None => quoted(name),
            })
            .collect();
        let one = missing.len() == 1;
        Err(ScopeError::UnknownField(format!(
            "scope {} uses {} that {subject} {} not have: {}. Available: {}",
            quoted(&self.name),
            if one { "a field" } else { "fields" },
            if one { "does" } else { "do" },
            hints.join(", "),
            if sorted.is_empty() {
                "none".to_string()
            } else {
                sorted.join(", ")
            }
        )))
    }

    /// `{"name", "rule", "applies_to"}`, the saved shape.
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "rule": self.rule.to_json(), "applies_to": self.applies_to()})
    }
}

/// Validate a JSON-shaped scope (a `rule`, or the older `fields`) against the built-in domains.
pub fn parse_scope(data: &Value) -> Result<Scope> {
    parse_scope_with(data, &builtin_domains())
}

/// [`parse_scope`] with every domain that may appear in `applies_to`.
pub fn parse_scope_with(data: &Value, domains: &IndexMap<String, String>) -> Result<Scope> {
    let Some(map) = data.as_object() else {
        return Err(invalid("a scope must be an object"));
    };
    let name = match map.get("name") {
        Some(Value::String(n)) if !n.trim().is_empty() => n.trim().to_string(),
        _ => return Err(invalid("a scope needs a name")),
    };
    if map.contains_key("rule") == map.contains_key("fields") {
        return Err(invalid(
            "a scope needs exactly one of \"rule\" or \"fields\"",
        ));
    }
    let applies_to = match map.get("applies_to") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_domains(value, domains)?),
    };
    let rule = match map.get("rule") {
        Some(rule) => parse_rule(rule)?,
        None => rule_from_fields(map.get("fields").unwrap_or(&Value::Null))?,
    };
    Ok(Scope::new(name, rule, applies_to))
}

// ---------------------------------------------------------------------------------- records

/// The scope fields of a table profile.
pub fn profile_record(profile: &TableProfile) -> Map<String, Value> {
    let columns: Vec<&str> = profile
        .attributes
        .iter()
        .map(|a| a.column.as_str())
        .collect();
    let mut out = Map::new();
    out.insert("grain_status".into(), json!(profile.grain.status.as_str()));
    out.insert("grain_keys".into(), json!(profile.grain.keys));
    out.insert("column_count".into(), json!(columns.len()));
    out.insert("columns".into(), json!(columns));
    out.insert("profile_complete".into(), json!(profile.complete));
    out.insert("row_filters".into(), json!(profile.row_scope.filters));
    out
}

/// The flat scope record of one job-history row (a JSON object): its fields, with `attributes`
/// merged in.
pub fn job_record(record: &Value) -> Map<String, Value> {
    let Some(map) = record.as_object() else {
        return Map::new();
    };
    let mut flat: Map<String, Value> = map
        .iter()
        .filter(|(k, _)| k.as_str() != "attributes")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(Value::Object(attributes)) = map.get("attributes") {
        for (k, v) in attributes {
            flat.insert(k.clone(), v.clone());
        }
    }
    flat
}

/// The scope record of an [`ObservedRead`]: its attributes plus the job's own fields.
pub fn observed_read_record(read: &ObservedRead) -> Map<String, Value> {
    let mut out: Map<String, Value> = read
        .attributes
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.insert("job_id".into(), json!(read.job_id));
    out.insert("creation_time".into(), json!(read.creation_time));
    out.insert("destination".into(), json!(read.destination));
    out.insert("referenced_tables".into(), json!(read.referenced_tables));
    out
}

/// What a model record can be joined to: tags, catalogs and data-source rows by normalized object
/// name (see [`crate::tags::tag_lookup`], [`crate::catalogs::lookup`], [`crate::data_sources::join_index`]).
#[derive(Debug, Clone, Default)]
pub struct RecordContext {
    pub tags: BTreeMap<String, Vec<String>>,
    pub catalogs: BTreeMap<String, Vec<String>>,
    pub sources: crate::data_sources::JoinIndex,
}

/// The fields a scope rule can use on model `key`; a table profile adds its own.
pub fn model_record(
    pipeline: &Pipeline,
    key: &str,
    profile: Option<&TableProfile>,
    context: &RecordContext,
) -> Map<String, Value> {
    let mut record = Map::new();
    let Some(model) = pipeline.models.get(key) else {
        return record;
    };
    let target = &model.target;
    let folded = fold(key.trim());
    record.insert("project".into(), json!(target.database));
    record.insert("dataset".into(), json!(target.schema));
    record.insert("table".into(), json!(target.name));
    record.insert("name".into(), json!(target.name));
    record.insert("model".into(), json!(key));
    record.insert("kind".into(), json!(model.kind.as_str()));
    record.insert("path".into(), json!(model.path));
    record.insert(
        "depends_on".into(),
        json!(model
            .dependencies
            .iter()
            .map(|d| d.key())
            .collect::<Vec<_>>()),
    );
    record.insert(
        "tag".into(),
        json!(context.tags.get(&folded).cloned().unwrap_or_default()),
    );
    record.insert(
        "catalog".into(),
        json!(context.catalogs.get(&folded).cloned().unwrap_or_default()),
    );
    if let Some(profile) = profile {
        record.extend(profile_record(profile));
    }
    if !context.sources.is_empty() {
        let full = [&target.database, &target.schema, &target.name]
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let extra = crate::data_sources::extra_fields(&context.sources, &full, &record);
        record.extend(extra);
    }
    record
}

/// Keys of the models `scope` matches. A field models do not have is an
/// [`ScopeError::UnknownField`].
pub fn scope_keys(
    pipeline: &Pipeline,
    scope: &Scope,
    lookup: &ScopeLookup,
    profiles: Option<&BTreeMap<String, TableProfile>>,
    context: &RecordContext,
    joined_columns: &[String],
    values: &dyn ValueSource,
) -> Result<BTreeSet<String>> {
    let available: Vec<String> = MODEL_FIELDS
        .iter()
        .chain(PROFILE_FIELDS)
        .map(|s| s.to_string())
        .chain(joined_columns.iter().cloned())
        .collect();
    scope.require_fields(&available, "pipeline models", lookup)?;
    let used: BTreeSet<String> = scope.fields_used(lookup)?.iter().map(|f| fold(f)).collect();
    let computed;
    let profiles = match profiles {
        Some(p) => Some(p),
        None if PROFILE_FIELDS.iter().any(|f| used.contains(*f)) => {
            computed = kumosql_analysis::profile_pipeline(pipeline, &Default::default());
            Some(&computed)
        }
        None => None,
    };
    let rule = scope.expanded_rule(lookup)?;
    let mut keys = BTreeSet::new();
    for key in pipeline.models.keys() {
        let record = model_record(pipeline, key, profiles.and_then(|p| p.get(key)), context);
        if evaluate_rule(&rule, &record, values)? {
            keys.insert(key.clone());
        }
    }
    Ok(keys)
}

// ---------------------------------------------------------------------------------- discovery

/// A field a rule can use, found in the data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldInfo {
    pub name: String,
    /// `model`, `profile` or `job`.
    pub source: String,
    /// `text`, `number`, `time`, `bool` or `list`.
    pub kind: String,
    pub examples: Vec<String>,
}

impl FieldInfo {
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "source": self.source, "kind": self.kind, "examples": self.examples})
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::Array(_) => "list",
        Value::String(s) => {
            let b = s.as_bytes();
            let time = b.len() >= 11
                && b[..4].iter().all(u8::is_ascii_digit)
                && b[4] == b'-'
                && b[5..7].iter().all(u8::is_ascii_digit)
                && b[7] == b'-'
                && b[8..10].iter().all(u8::is_ascii_digit)
                && (b[10] == b'T' || b[10] == b' ');
            if time {
                "time"
            } else {
                "text"
            }
        }
        _ => "text",
    }
}

/// Fields a rule can use, found in the loaded models, table profiles and job history. Nothing is
/// hardcoded beyond the model and job shapes: a source-specific job column appears the moment a
/// record carries it.
pub fn discover_fields(
    pipeline: Option<&Pipeline>,
    observed_reads: &[Map<String, Value>],
    profiles: Option<&BTreeMap<String, TableProfile>>,
    context: &RecordContext,
    max_examples: usize,
    max_rows: usize,
) -> Vec<FieldInfo> {
    type Seen = BTreeMap<(u8, String), (String, Vec<String>)>;
    fn note(seen: &mut Seen, source: u8, record: &Map<String, Value>, max_examples: usize) {
        for (key, value) in record {
            if value.is_null() {
                seen.entry((source, key.clone()))
                    .or_insert_with(|| ("text".into(), Vec::new()));
                continue;
            }
            if let Value::Object(inner) = value {
                seen.entry((source, key.clone()))
                    .or_insert_with(|| (kind_of(value).into(), Vec::new()));
                let nested: Map<String, Value> = inner
                    .iter()
                    .map(|(k, v)| (format!("{key}.{k}"), v.clone()))
                    .collect();
                note(seen, source, &nested, max_examples);
                continue;
            }
            let entry = seen
                .entry((source, key.clone()))
                .or_insert_with(|| (kind_of(value).into(), Vec::new()));
            let items: Vec<&Value> = match value {
                Value::Array(items) => items.iter().collect(),
                other => vec![other],
            };
            for item in items {
                let text = py_str(item);
                if !text.is_empty()
                    && entry.1.len() < max_examples
                    && !entry.1.contains(&text)
                    && text.chars().count() <= 80
                {
                    entry.1.push(text);
                }
            }
        }
    }
    let mut seen: Seen = BTreeMap::new();
    if let Some(pipeline) = pipeline {
        for key in pipeline.models.keys() {
            note(
                &mut seen,
                0,
                &model_record(pipeline, key, None, context),
                max_examples,
            );
        }
        for profile in profiles.into_iter().flat_map(|p| p.values()) {
            note(&mut seen, 1, &profile_record(profile), max_examples);
        }
    }
    for row in observed_reads.iter().take(max_rows) {
        note(&mut seen, 2, row, max_examples);
    }
    for (name, kind) in JOBS_VIEW_COLUMNS {
        seen.entry((2, name.to_string()))
            .or_insert_with(|| (kind.to_string(), Vec::new()));
    }
    if pipeline.is_some() && profiles.is_none_or(|p| p.is_empty()) {
        for name in PROFILE_FIELDS {
            let kind = if matches!(*name, "grain_keys" | "columns" | "row_filters") {
                "list"
            } else {
                "text"
            };
            seen.entry((1, name.to_string()))
                .or_insert_with(|| (kind.to_string(), Vec::new()));
        }
    }
    seen.into_iter()
        .map(|((source, name), (kind, examples))| FieldInfo {
            name,
            source: ["model", "profile", "job"][source as usize].to_string(),
            kind,
            examples,
        })
        .collect()
}

/// Where a scope can be applied: models, job history, or both.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopePlan {
    pub scope: Scope,
    pub models: bool,
    pub jobs: bool,
    pub note: Option<String>,
}

impl ScopePlan {
    pub fn to_json(&self) -> Value {
        let mut applied = Vec::new();
        if self.models {
            applied.push("models");
        }
        if self.jobs {
            applied.push("job history");
        }
        json!({"name": self.scope.name, "rule": self.scope.describe(), "applied_to": applied, "note": self.note})
    }
}

/// Decide which data a scope applies to, for pages that show models and job history together. A
/// rule no loaded data can evaluate is an [`ScopeError::UnknownField`].
pub fn plan_scope(
    ws: &Workspace,
    scope: &Scope,
    observed_reads: &[Map<String, Value>],
    lookup: &ScopeLookup,
) -> Result<ScopePlan> {
    plan_scope_with(
        scope,
        observed_reads,
        lookup,
        &all_domains(ws),
        &crate::data_sources::joined_columns(ws),
    )
}

/// Plan with explicit reference scopes, domain labels and joined model columns.
/// Use [Scope::plan] for standalone rules without data sources.
pub fn plan_scope_with(
    scope: &Scope,
    observed_reads: &[Map<String, Value>],
    lookup: &ScopeLookup,
    labels: &IndexMap<String, String>,
    joined_columns: &[String],
) -> Result<ScopePlan> {
    let wants_models = scope.applies_to_domain("models");
    let wants_jobs = scope.applies_to_domain("jobs");
    let name_of = |key: &String| labels.get(key).cloned().unwrap_or_else(|| key.clone());
    if !wants_models && !wants_jobs {
        let names: Vec<String> = scope.applies_to().iter().map(name_of).collect();
        return Ok(ScopePlan {
            scope: scope.clone(),
            models: false,
            jobs: false,
            note: Some(format!(
                "“{}” applies to {} only.",
                scope.name,
                names.join(" and ")
            )),
        });
    }
    let mut job_fields: BTreeSet<String> = BTreeSet::new();
    for row in observed_reads {
        job_fields.extend(row.keys().cloned());
    }
    let job_fields: Vec<String> = job_fields.into_iter().collect();
    let model_fields: Vec<String> = MODEL_FIELDS
        .iter()
        .chain(PROFILE_FIELDS)
        .map(|s| s.to_string())
        .chain(joined_columns.iter().cloned())
        .collect();
    let model_missing = scope.unknown_fields(&model_fields, lookup)?;
    let job_missing = scope.unknown_fields(&job_fields, lookup)?;
    let models_ok = wants_models && model_missing.is_empty();
    let jobs_ok = wants_jobs && !observed_reads.is_empty() && job_missing.is_empty();
    let source_domains: Vec<String> = scope
        .applies_to()
        .into_iter()
        .filter(|k| k.starts_with(crate::data_sources::PREFIX))
        .collect();
    if !models_ok && !jobs_ok && !source_domains.is_empty() {
        let names: Vec<String> = source_domains.iter().map(name_of).collect();
        return Ok(ScopePlan {
            scope: scope.clone(),
            models: false,
            jobs: false,
            note: Some(format!(
                "“{}” has nothing to filter here: its fields come from {}.",
                scope.name,
                names.join(" and ")
            )),
        });
    }
    let listed = |names: &[String]| {
        names
            .iter()
            .map(|n| quoted(n))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !models_ok && !jobs_ok {
        if observed_reads.is_empty() || !wants_jobs {
            scope.require_fields(
                &model_fields,
                "pipeline models (no job history is loaded)",
                lookup,
            )?;
        }
        let mut sorted_jobs = job_fields.clone();
        sorted_jobs.sort_by_key(|a| fold(a));
        return Err(ScopeError::UnknownField(format!(
            "scope {} cannot be applied: pipeline models have no {}, and job history has no {}. Model fields: {}. Job fields: {}",
            quoted(&scope.name),
            listed(&model_missing),
            listed(&job_missing),
            model_fields.join(", "),
            if sorted_jobs.is_empty() { "none loaded".to_string() } else { sorted_jobs.join(", ") }
        )));
    }
    let mut note = None;
    if models_ok && !jobs_ok && !observed_reads.is_empty() && wants_jobs {
        note = Some(format!(
            "Job history was not filtered: it has no {}.",
            listed(&job_missing)
        ));
    } else if jobs_ok && !models_ok && wants_models {
        note = Some(format!(
            "Applied to job history only: models have no {}.",
            listed(&model_missing)
        ));
    }
    Ok(ScopePlan {
        scope: scope.clone(),
        models: models_ok,
        jobs: jobs_ok,
        note,
    })
}

// ---------------------------------------------------------------------------------- storage

fn with_domains(scopes: Vec<Scope>, columns: &IndexMap<String, Vec<String>>) -> Vec<Scope> {
    let lookup = lookup_of(&scopes);
    scopes
        .into_iter()
        .map(|scope| {
            if scope.applies_to.is_some() {
                return scope;
            }
            let domains = match scope.expanded_rule(&lookup) {
                Ok(rule) => infer_domains(&rule.fields(), columns),
                Err(_) => DOMAINS.iter().map(|(k, _)| k.to_string()).collect(),
            };
            Scope::new(scope.name, scope.rule, Some(domains))
        })
        .collect()
}

/// All saved scopes, in the order they were saved. Older ones are migrated to rules and their
/// `applies_to` filled in (and saved back when the settings file can be written).
pub fn list_scopes(ws: &Workspace) -> Vec<Scope> {
    let stored = ws.section(SECTION, json!([]));
    let domains = all_domains(ws);
    let mut scopes = Vec::new();
    let mut migrated = false;
    for item in stored.as_array().into_iter().flatten() {
        let Ok(scope) = parse_scope_with(item, &domains) else {
            continue;
        };
        migrated = migrated || item.get("rule").is_none() || item.get("applies_to").is_none();
        scopes.push(scope);
    }
    if migrated {
        scopes = with_domains(scopes, &crate::data_sources::field_columns(ws));
        let _ = ws.set_section(
            SECTION,
            Value::Array(scopes.iter().map(Scope::to_json).collect()),
        );
    }
    scopes
}

/// The saved scopes as a lookup.
pub fn saved_lookup(ws: &Workspace) -> ScopeLookup {
    lookup_of(&list_scopes(ws))
}

pub fn get_scope(ws: &Workspace, name: &str) -> Option<Scope> {
    let key = fold(name.trim());
    list_scopes(ws).into_iter().find(|s| fold(&s.name) == key)
}

/// Save `scopes` (replacing every saved one) and return them as stored (with `applies_to`).
/// References are checked: an unknown scope or a cycle is refused.
pub fn save_scopes(ws: &Workspace, scopes: Vec<Scope>) -> Result<Vec<Scope>> {
    if scopes.len() > MAX_SCOPES {
        return Err(invalid(format!("at most {MAX_SCOPES} scopes can be saved")));
    }
    let scopes = prepare_scopes(scopes, &crate::data_sources::field_columns(ws))?;
    ws.set_section(
        SECTION,
        Value::Array(scopes.iter().map(Scope::to_json).collect()),
    )
    .map_err(ScopeError::State)?;
    Ok(scopes)
}

/// Validate names and references and infer missing domains from expanded rules.
/// Columns are keyed by source domain, as in [crate::data_sources::field_columns].
pub fn prepare_scopes(
    scopes: Vec<Scope>,
    columns: &IndexMap<String, Vec<String>>,
) -> Result<Vec<Scope>> {
    let names: Vec<String> = scopes.iter().map(|s| fold(&s.name)).collect();
    if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return Err(invalid("scope names must be unique"));
    }
    let lookup = lookup_of(&scopes);
    for scope in &scopes {
        expand_rule(&scope.rule, &lookup, &[fold(&scope.name)])
            .map_err(|e| invalid(format!("scope {}: {e}", quoted(&scope.name))))?;
    }
    Ok(with_domains(scopes, columns))
}

/// Add a scope, or replace the saved one with the same name (ignoring case).
pub fn save_scope(ws: &Workspace, scope: Scope) -> Result<()> {
    let key = fold(&scope.name);
    let mut scopes: Vec<Scope> = list_scopes(ws)
        .into_iter()
        .filter(|s| fold(&s.name) != key)
        .collect();
    scopes.push(scope);
    save_scopes(ws, scopes).map(|_| ())
}

/// Delete a scope; refused while another scope refers to it. `Ok(false)` when there was none.
pub fn delete_scope(ws: &Workspace, name: &str) -> Result<bool> {
    let key = fold(name.trim());
    let scopes = list_scopes(ws);
    let kept: Vec<Scope> = scopes
        .iter()
        .filter(|s| fold(&s.name) != key)
        .cloned()
        .collect();
    if kept.len() == scopes.len() {
        return Ok(false);
    }
    let users: Vec<String> = kept
        .iter()
        .filter(|s| s.references().iter().any(|r| fold(r) == key))
        .map(|s| quoted(&s.name))
        .collect();
    if !users.is_empty() {
        return Err(invalid(format!(
            "scope {} is used by {}; remove it from those first",
            quoted(name.trim()),
            users.join(", ")
        )));
    }
    save_scopes(ws, kept)?;
    Ok(true)
}

/// Remove data domains (a deleted data source) from every saved scope's `applies_to`; refused when
/// a scope would then apply to nothing.
pub fn drop_domains(ws: &Workspace, keys: &[String]) -> Result<()> {
    let gone: BTreeSet<&String> = keys.iter().collect();
    let scopes = list_scopes(ws);
    let mut changed = false;
    let mut out = Vec::new();
    for scope in scopes {
        let domains = scope.applies_to();
        if domains.iter().any(|d| gone.contains(d)) {
            let left: Vec<String> = domains.into_iter().filter(|d| !gone.contains(d)).collect();
            if left.is_empty() {
                return Err(invalid(format!(
                    "scope {} applies only to this data source; change it first",
                    quoted(&scope.name)
                )));
            }
            changed = true;
            out.push(Scope::new(scope.name, scope.rule, Some(left)));
        } else {
            out.push(scope);
        }
    }
    if changed {
        ws.set_section(
            SECTION,
            Value::Array(out.iter().map(Scope::to_json).collect()),
        )
        .map_err(ScopeError::State)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn describes_nested_groups() {
        let rule = parse_rule(&json!({"all": [
            {"field": "submitter", "op": "in", "value": ["ana", "bo"]},
            {"any": [{"field": "dataset", "op": "prefix", "value": "raw"},
                     {"not": {"field": "project", "op": "eq", "value": "sandbox"}}]}
        ]}))
        .unwrap();
        assert_eq!(
            rule.describe(),
            "submitter is one of [ana, bo] AND (dataset starts with raw OR NOT project equals sandbox)"
        );
        let scope = Scope::new("s", rule, None);
        let lookup = ScopeLookup::new();
        assert!(scope
            .matches(
                &record(json!({"submitter": "ana", "dataset": "raw_x", "project": "sandbox"})),
                &lookup
            )
            .unwrap());
        assert!(!scope
            .matches(
                &record(json!({"submitter": "bo", "dataset": "core", "project": "sandbox"})),
                &lookup
            )
            .unwrap());
    }
}
