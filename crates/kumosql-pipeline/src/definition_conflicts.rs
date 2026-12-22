//! One business term, several definitions: the same column name computed differently in
//! different models.
//!
//! Mirrors `kumosql.definition_conflicts`. A *term* is a column name, case ignored (`variants`
//! also groups `revenue_usd` and `total_revenue` with `revenue`). Every model output with that
//! name, and every Malloy dimension and measure of that name, is a *definition*. Each definition
//! has the column's canonical meaning (`col:` for a source column, `agg:SUM(...)` for an
//! aggregate, `expr:...` otherwise; the table profiles give them, through [`Profiles`]), the
//! table's row filters and its grain. Definitions with the same meaning are one definition; for an
//! aggregate the row filters are part of the meaning. A `SUM` of a column over the same rows (a
//! roll-up), `WHERE c` written as `SUM(CASE WHEN c THEN x END)`, and a value-keeping cast count as
//! the same definition too.
//!
//! A term with two or more definitions is a *conflict*, ranked `computed` (an aggregate, an
//! expression, a window or a constant) before `passthrough` (different source columns); a conflict
//! saved `differs` records already explain comes after one nobody looked at. Key-like and
//! housekeeping names are skipped unless asked for. What differs is a structural diff of the two
//! canonical expressions, never a proof. A definition whose meaning is unknown is counted, never
//! compared. Everything is offline and read-only.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use kumosql_sql::ast::{Expr, FunctionArg, Literal, UnaryOperator};
use kumosql_sql::expr_to_sql;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::malloy::{
    find_closing, lex_malloy_spans, read_malloy, MalloySource, MalloyToken, MalloyTokenKind,
};
use crate::pipeline::Pipeline;
use crate::table_profile::{profile_pipeline, profile_query, DeclaredGrains, TableProfile};
use crate::types::ModelKind;

pub const FORMAT: &str = "definition-conflicts-1";
pub const DEFINITIONS_SHOWN: usize = 5;
pub const TABLES_SHOWN: usize = 4;
pub const MAX_MALLOY_FILES: usize = 500;
pub const MAX_MALLOY_FILE: u64 = 1_000_000;
pub const TIERS: [&str; 2] = ["computed", "passthrough"];
const COMPUTED: [&str; 5] = ["aggregate", "window", "expression", "constant", "union"];

// ------------------------------------------------------------------------------ names

const KEY_NAMES: [&str; 36] = [
    "id",
    "uuid",
    "guid",
    "pk",
    "sk",
    "key",
    "rn",
    "row_number",
    "row_num",
    "hash",
    "row_hash",
    "created_at",
    "updated_at",
    "deleted_at",
    "inserted_at",
    "modified_at",
    "loaded_at",
    "ingested_at",
    "extracted_at",
    "synced_at",
    "processed_at",
    "load_date",
    "load_ts",
    "created",
    "updated",
    "created_on",
    "updated_on",
    "created_date",
    "updated_date",
    "created_by",
    "updated_by",
    "is_deleted",
    "valid_from",
    "valid_to",
    "batch_id",
    "run_id",
];
const KEY_SUFFIXES: [&str; 8] = [
    "_id", "_ids", "_key", "_pk", "_sk", "_uuid", "_guid", "_hash",
];
const KEY_PREFIXES: [&str; 4] = ["_", "dbt_", "etl_", "meta_"];
const VARIANT_SUFFIXES: [&str; 10] = [
    "_usd", "_eur", "_gbp", "_jpy", "_local", "_amount", "_amt", "_value", "_total", "_sum",
];
const VARIANT_PREFIXES: [&str; 2] = ["total_", "sum_"];

/// Whether a column name is a key or a housekeeping column (`id`, `order_id`, `created_at`).
pub fn is_key_like(name: &str) -> bool {
    let folded = name.to_lowercase();
    KEY_NAMES.contains(&folded.as_str())
        || KEY_SUFFIXES.iter().any(|s| folded.ends_with(s))
        || KEY_PREFIXES.iter().any(|p| folded.starts_with(p))
}

/// The term a column name belongs to: the name in lower case; with `variants`, without a unit or
/// total affix.
pub fn term_of(name: &str, variants: bool) -> String {
    let mut folded = name.to_lowercase().trim_matches('`').to_string();
    if !variants {
        return folded;
    }
    for prefix in VARIANT_PREFIXES {
        if folded.starts_with(prefix) && folded.len() - prefix.len() >= 3 {
            folded = folded[prefix.len()..].to_string();
            break;
        }
    }
    for suffix in VARIANT_SUFFIXES {
        if folded.ends_with(suffix) && folded.len() - suffix.len() >= 3 {
            folded = folded[..folded.len() - suffix.len()].to_string();
            break;
        }
    }
    folded
}

// ------------------------------------------------------------------------------ definitions

/// One column (or Malloy field) that bears a term's name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Definition {
    /// Model key, or `file:source` for a Malloy source.
    pub table: String,
    pub column: String,
    /// `model` or `malloy`.
    pub origin: String,
    pub meaning: Option<String>,
    /// aggregate, window, expression, constant, union, passthrough or unknown.
    pub kind: String,
    /// The table's row filters, in meaning form.
    pub filters: Vec<String>,
    /// What one row is, when known.
    pub grain: Option<String>,
    /// Why the meaning is unknown.
    pub reason: Option<String>,
    /// Passed through from an upstream table with this meaning.
    pub carried: bool,
    /// As the model or the Malloy file writes it.
    pub written: Option<String>,
    /// A Malloy measure: computed at whatever grouping a query asks for.
    pub measure: bool,
}

impl Definition {
    /// Whether rows are combined, so which rows are kept is part of the meaning.
    pub fn aggregated(&self) -> bool {
        self.meaning
            .as_deref()
            .is_some_and(|m| m.contains("agg:") || m.starts_with("window:"))
    }
}

/// The kind of a meaning.
pub fn kind_of(meaning: Option<&str>) -> &'static str {
    let Some(m) = meaning else {
        return "unknown";
    };
    if m.starts_with("col:") || m.starts_with("field(") {
        return "passthrough";
    }
    for (prefix, kind) in [
        ("agg:", "aggregate"),
        ("window:", "window"),
        ("const:", "constant"),
        ("union(", "union"),
    ] {
        if m.starts_with(prefix) {
            return kind;
        }
    }
    if m.starts_with("expr:") && m.contains("agg:") {
        return "aggregate";
    }
    "expression"
}

/// One attribute of a table profile.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttributeProfile {
    pub column: String,
    /// The canonical meaning, when known.
    pub meaning: Option<String>,
    pub reason: Option<String>,
    /// `passthrough`, `renamed`, `computed`, ...
    pub transform: String,
}

/// The parts of a table profile this check reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableProfileFacts {
    pub attributes: Vec<AttributeProfile>,
    /// The row filters, in meaning form.
    pub filters: Vec<String>,
    /// What one row is (`customer_id, day`, `single row`), when known.
    pub grain: Option<String>,
}

/// Where meanings come from, normally the pipeline's table profiles.
pub trait Profiles {
    /// The profile of a model.
    fn model(&self, key: &str) -> Option<TableProfileFacts>;
    /// Profiles of several queries at once, by the caller's key.
    fn queries(&self, _queries: &BTreeMap<String, String>) -> BTreeMap<String, TableProfileFacts> {
        BTreeMap::new()
    }
}

fn facts_of(profile: &TableProfile) -> TableProfileFacts {
    TableProfileFacts {
        attributes: profile
            .attributes
            .iter()
            .map(|a| AttributeProfile {
                column: a.column.clone(),
                meaning: a.meaning.clone().filter(|_| a.status == "known"),
                reason: a.reason.clone(),
                transform: a.transform.clone().unwrap_or_default(),
            })
            .collect(),
        filters: profile.row_scope.filters.clone(),
        grain: profile.grain.known().then(|| {
            if profile.grain.keys.is_empty() {
                "single row".to_string()
            } else {
                profile.grain.keys.join(", ")
            }
        }),
    }
}

impl Profiles for BTreeMap<String, TableProfile> {
    fn model(&self, key: &str) -> Option<TableProfileFacts> {
        self.get(key).map(facts_of)
    }
}

/// Every table profile of a pipeline, and the profile of any query over it. Malloy fields are
/// compared through such queries, so [`check_project`] with Malloy sources needs this rather
/// than a map of saved profiles.
pub struct PipelineProfiles<'p> {
    pipeline: &'p Pipeline,
    declared: DeclaredGrains,
    models: BTreeMap<String, TableProfile>,
}

impl<'p> PipelineProfiles<'p> {
    /// Profile every model of `pipeline`, with the grains a caller states for its sources.
    pub fn new(pipeline: &'p Pipeline, declared: DeclaredGrains) -> Self {
        PipelineProfiles {
            models: profile_pipeline(pipeline, &declared),
            pipeline,
            declared,
        }
    }
}

impl Profiles for PipelineProfiles<'_> {
    fn model(&self, key: &str) -> Option<TableProfileFacts> {
        self.models.model(key)
    }

    fn queries(&self, queries: &BTreeMap<String, String>) -> BTreeMap<String, TableProfileFacts> {
        queries
            .iter()
            .map(|(key, sql)| {
                let profile = profile_query(self.pipeline, sql, &self.declared);
                (key.clone(), facts_of(&profile))
            })
            .collect()
    }
}

impl Pipeline {
    /// Compare output definitions using the pipeline's own column meanings and row filters.
    /// For custom profiles, Malloy sources or saved equivalences use [`check_project`].
    pub fn definition_conflicts(&self) -> Report {
        let profiles = PipelineProfiles::new(self, Default::default());
        check_project(self, &profiles, &[], &Options::default())
    }
}

fn sqlx_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"__sqlx_token_(\d+)__").expect("valid"))
}

/// The Dataform expression behind each `__sqlx_token_N__` a meaning or filter carries: replaced
/// when the model and every model it reads agree on what number `N` stands for, else unknown.
struct Placeholders<'p> {
    pipeline: &'p Pipeline,
    texts: HashMap<String, BTreeMap<usize, BTreeSet<String>>>,
}

impl<'p> Placeholders<'p> {
    fn closure(&mut self, key: &str) -> &BTreeMap<usize, BTreeSet<String>> {
        if !self.texts.contains_key(key) {
            let upstream = self.pipeline.upstream();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            let mut todo = vec![key.to_string()];
            while let Some(item) = todo.pop() {
                if !seen.insert(item.clone()) {
                    continue;
                }
                todo.extend(upstream.get(&item).into_iter().flatten().cloned());
            }
            let mut found: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
            for item in &seen {
                if let Some(model) = self.pipeline.models.get(item) {
                    for (number, text) in model.masked_expressions.iter().enumerate() {
                        found
                            .entry(number)
                            .or_default()
                            .insert(text.split_whitespace().collect::<Vec<_>>().join(" "));
                    }
                }
            }
            self.texts.insert(key.to_string(), found);
        }
        &self.texts[key]
    }

    fn resolve(
        &mut self,
        key: &str,
        meaning: &str,
        filters: &[String],
    ) -> Option<(String, Vec<String>)> {
        if !meaning.contains("__sqlx_token_")
            && !filters.iter().any(|f| f.contains("__sqlx_token_"))
        {
            return Some((meaning.to_string(), filters.to_vec()));
        }
        let texts = self.closure(key).clone();
        let pipeline = self.pipeline;
        let mut failed = false;
        let mut swap = |text: &str| {
            sqlx_token_re()
                .replace_all(text, |caps: &regex::Captures<'_>| {
                    // A loaded project's placeholder names one expression wherever it is.
                    if let Some(found) = pipeline.masked_names.get(&caps[0].to_ascii_lowercase()) {
                        // As written: whitespace can sit inside a string.
                        return found.replace("\r\n", "\n");
                    }
                    let n: usize = caps[1].parse().unwrap_or(usize::MAX);
                    match texts.get(&n) {
                        Some(options) if options.len() == 1 => {
                            options.iter().next().expect("one").clone()
                        }
                        _ => {
                            failed = true;
                            caps[0].to_string()
                        }
                    }
                })
                .into_owned()
        };
        let meaning = swap(meaning);
        let mut filters: Vec<String> = filters.iter().map(|f| swap(f)).collect();
        filters.sort();
        (!failed).then_some((meaning, filters))
    }
}

/// A definition for every output column of every model that builds a table (assertions and bare
/// operations are left out).
pub fn model_definitions(pipeline: &Pipeline, profiles: &dyn Profiles) -> Vec<Definition> {
    model_definitions_matching(pipeline, profiles, None)
}

/// Like [`model_definitions`], but only profiles models that output at least one column whose
/// normalized term is in `terms`, and returns only definitions for those terms.
pub fn model_definitions_for(
    pipeline: &Pipeline,
    profiles: &dyn Profiles,
    terms: &BTreeSet<String>,
) -> Vec<Definition> {
    if terms.is_empty() {
        return Vec::new();
    }
    model_definitions_matching(pipeline, profiles, Some(terms))
}

fn model_definitions_matching(
    pipeline: &Pipeline,
    profiles: &dyn Profiles,
    terms: Option<&BTreeSet<String>>,
) -> Vec<Definition> {
    let mut found = Vec::new();
    let mut placeholders = Placeholders {
        pipeline,
        texts: HashMap::new(),
    };
    for (key, model) in &pipeline.models {
        if model.kind == ModelKind::Assertion
            || (model.kind == ModelKind::Operations && !model.has_output)
        {
            continue;
        }
        if let Some(wanted) = terms {
            let has_match = pipeline
                .output_columns(key)
                .iter()
                .any(|c| wanted.contains(&term_of(c, false)));
            if !has_match {
                continue;
            }
        }
        let Some(profile) = profiles.model(key) else {
            continue;
        };
        for attribute in &profile.attributes {
            if let Some(wanted) = terms {
                if !wanted.contains(&term_of(&attribute.column, false)) {
                    continue;
                }
            }
            let meaning = attribute.meaning.clone();
            let kind = kind_of(meaning.as_deref()).to_string();
            let carried = matches!(
                attribute.transform.as_str(),
                "passthrough" | "renamed" | "rename"
            ) && COMPUTED.contains(&kind.as_str());
            let mut definition = Definition {
                table: key.clone(),
                column: attribute.column.clone(),
                origin: "model".into(),
                reason: if meaning.is_some() {
                    None
                } else {
                    Some(attribute.reason.clone().unwrap_or_else(|| "unknown".into()))
                },
                meaning: meaning.clone(),
                kind,
                filters: profile.filters.clone(),
                grain: profile.grain.clone(),
                carried,
                written: None,
                measure: false,
            };
            if let Some(m) = &meaning {
                let filters: Vec<String> = if definition.aggregated() {
                    definition.filters.clone()
                } else {
                    Vec::new()
                };
                match placeholders.resolve(key, m, &filters) {
                    None => {
                        definition.meaning = None;
                        definition.kind = "unknown".into();
                        definition.reason = Some("a Dataform ${...} placeholder in its meaning or row filters stands for different expressions in this model and the models it reads, so it cannot be compared".into());
                    }
                    Some((resolved, resolved_filters)) => {
                        let aggregated = definition.aggregated();
                        definition.meaning = Some(resolved);
                        if aggregated {
                            definition.filters = resolved_filters;
                        }
                    }
                }
            }
            found.push(definition);
        }
    }
    found
}

// ------------------------------------------------------------------------------ Malloy

/// `amount.sum() { where: status = 'paid' }` as `("amount.sum()", Some("status = 'paid'"))`: the
/// block that ends `text`, when `where:` is the first thing in it.
pub fn split_filter(text: &str) -> (String, Option<String>) {
    let unsplit = || (text.to_string(), None);
    let Ok((tokens, spans)) = lex_malloy_spans(text) else {
        return unsplit();
    };
    let Some(last) = tokens.len().checked_sub(1) else {
        return unsplit();
    };
    let open = (0..last).find(|&i| {
        tokens[i].is("{") && tokens[last].is("}") && find_closing(&tokens, i) == Some(last)
    });
    match open {
        Some(open)
            if tokens[open + 1].word_is("where")
                && tokens.get(open + 2).is_some_and(|t| t.is(":")) =>
        {
            let condition = text[spans[open + 2].end..spans[last].start]
                .trim()
                .trim_end_matches([',', ';'])
                .trim();
            (
                text[..spans[open].start].trim().to_string(),
                Some(condition.to_string()),
            )
        }
        _ => unsplit(),
    }
}

const MALLOY_REJECT: [&str; 11] = ["?", "@", "->", "::", "~", "!~", "|", "{", "}", "[", "]"];
const MALLOY_REJECT_WORDS: [&str; 5] = ["ungrouped", "all", "exclude", "source", "now"];
const MALLOY_KEYWORDS: [&str; 14] = [
    "and", "or", "not", "null", "true", "false", "is", "like", "in", "case", "when", "then",
    "else", "end",
];

fn malloy_aggregate(name: &str) -> Option<&'static str> {
    Some(match name.to_lowercase().as_str() {
        "sum" => "SUM",
        "avg" => "AVG",
        "min" => "MIN",
        "max" => "MAX",
        _ => return None,
    })
}

/// A field of a Malloy source by name: `(kind, expression)`.
type Fields = BTreeMap<String, (String, String)>;

/// A Malloy dimension, measure or filter as BigQuery SQL over the source's table, or why that is
/// beyond this reader.
pub fn malloy_sql(text: &str, fields: &Fields, trail: &[String]) -> Result<String, String> {
    if trail.len() > 6 {
        return Err("fields refer to each other too deeply".into());
    }
    let (tokens, spans) = lex_malloy_spans(text)?;
    if tokens.is_empty() {
        return Err("an empty expression".into());
    }
    let is_word = |t: &MalloyToken| t.kind == MalloyTokenKind::Word;
    if is_word(&tokens[0]) && tokens[0].text == "pick" {
        return pick(text, fields, trail);
    }
    let punct = |i: usize, p: &str| {
        tokens
            .get(i)
            .is_some_and(|t| t.kind == MalloyTokenKind::Punct && t.text == p)
    };
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    let with = |name: &str| {
        let mut t = trail.to_vec();
        t.push(name.to_string());
        t
    };
    let untranslated = |what: &str| format!("uses {what}, which this reader does not translate");
    while i < tokens.len() {
        let token = &tokens[i];
        let value = token.text.as_str();
        let word = is_word(token);
        if token.kind == MalloyTokenKind::At {
            return Err(untranslated("@"));
        }
        if (token.kind == MalloyTokenKind::Punct && MALLOY_REJECT.contains(&value))
            || (word && MALLOY_REJECT_WORDS.contains(&value.to_lowercase().as_str()))
        {
            return Err(untranslated(value));
        }
        if word && value.eq_ignore_ascii_case("pick") {
            return Err("a pick inside a larger expression".into());
        }
        if word && punct(i + 1, ".") {
            let method = tokens.get(i + 2);
            let closes = punct(i + 3, "(") && punct(i + 4, ")");
            let aggregate = method
                .filter(|m| is_word(m))
                .and_then(|m| malloy_aggregate(&m.text));
            if let (Some(agg), true) = (aggregate, closes) {
                let mut argument = kumosql_sql::quote_backtick_ident_escaped(value);
                if let Some((other_kind, expression)) = fields.get(value) {
                    if other_kind != "dimension"
                        || trail.iter().any(|t| t == value)
                        || split_filter(expression).1.is_some()
                    {
                        return Err(format!(
                            "aggregates {value}, which this reader does not inline"
                        ));
                    }
                    argument = format!("({})", malloy_sql(expression, fields, &with(value))?);
                }
                out.push(format!("{agg}({argument})"));
                i += 5;
                continue;
            }
            return Err(format!(
                "reads {value}.{}, a joined field or method this reader does not translate",
                method.map_or("", |m| m.text.as_str())
            ));
        }
        if word && punct(i + 1, "(") {
            if value.eq_ignore_ascii_case("count") {
                let close = find_closing(&tokens, i + 1).ok_or("a bracket that never closes")?;
                if close == i + 2 {
                    out.push("COUNT(*)".into());
                } else {
                    let inner = &text[spans[i + 2].start..spans[close - 1].end];
                    out.push(format!(
                        "COUNT(DISTINCT {})",
                        malloy_sql(inner, fields, trail)?
                    ));
                }
                i = close + 1;
                continue;
            }
            out.push(
                malloy_aggregate(value)
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_uppercase()),
            );
            i += 1;
            continue;
        }
        if word && fields.contains_key(value) && !trail.iter().any(|t| t == value) {
            let (base, cond) = split_filter(&fields[value].1);
            if cond.is_some() {
                return Err(format!("refers to {value}, a field with its own filter"));
            }
            out.push(format!("({})", malloy_sql(&base, fields, &with(value))?));
            i += 1;
            continue;
        }
        if token.kind == MalloyTokenKind::Quoted
            || (word && !MALLOY_KEYWORDS.contains(&value.to_lowercase().as_str()))
        {
            out.push(kumosql_sql::quote_backtick_ident_escaped(value));
        } else {
            // as written: a string keeps its quotes and escapes
            out.push(text[spans[i].clone()].to_string());
        }
        i += 1;
    }
    let sql = out.join(" ").replace("( ", "(").replace(" )", ")");
    let tree = kumosql_sql::parse_expr(&sql)
        .map_err(|_| "the translated expression did not parse".to_string())?;
    Ok(expr_to_sql(&tree))
}

/// `pick 'a' when c1 pick 'b' when c2 else 'z'` as a CASE.
fn pick(text: &str, fields: &Fields, trail: &[String]) -> Result<String, String> {
    let (tokens, spans) = lex_malloy_spans(text)?;
    let mut depth = 0i32;
    let mut marks: Vec<(String, usize)> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if t.kind == MalloyTokenKind::Punct && t.text == "(" {
            depth += 1;
        } else if t.kind == MalloyTokenKind::Punct && t.text == ")" {
            depth -= 1;
        }
        let word = t.text.to_lowercase();
        if depth == 0
            && t.kind == MalloyTokenKind::Word
            && ["pick", "when", "else"].contains(&word.as_str())
        {
            marks.push((word, i));
        }
    }
    // the text between mark `n` and the next one
    let body = |n: usize| {
        let start = marks[n].1 + 1;
        let end = marks.get(n + 1).map_or(tokens.len(), |m| m.1);
        if start < end {
            &text[spans[start].start..spans[end - 1].end]
        } else {
            ""
        }
    };
    let mut branches: Vec<(String, String)> = Vec::new();
    let mut default = "NULL".to_string();
    for (n, (word, _)) in marks.iter().enumerate() {
        if word == "pick" {
            if marks.get(n + 1).is_none_or(|m| m.0 != "when") || body(n).is_empty() {
                return Err("a pick this reader does not translate".into());
            }
            branches.push((
                malloy_sql(body(n), fields, trail)?,
                malloy_sql(body(n + 1), fields, trail)?,
            ));
        } else if word == "else" {
            default = malloy_sql(body(n), fields, trail)?;
        }
    }
    if branches.is_empty() {
        return Err("a pick with no branch".into());
    }
    let whens: Vec<String> = branches
        .iter()
        .map(|(v, c)| format!("WHEN {c} THEN {v}"))
        .collect();
    Ok(format!("CASE {} ELSE {default} END", whens.join(" ")))
}

fn resolve_table(pipeline: &Pipeline, name: &str) -> String {
    let written = name.trim().trim_matches('`').to_string();
    let folded = written.to_lowercase();
    let keys: Vec<&String> = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .collect();
    let exact: Vec<&&String> = keys.iter().filter(|k| k.to_lowercase() == folded).collect();
    if exact.len() == 1 {
        return (*exact[0]).clone();
    }
    if let Some(r) = pipeline.resolve(&written) {
        if pipeline.models.contains_key(&r) || pipeline.sources.contains_key(&r) {
            return r;
        }
    }
    let parts = folded.split('.').count();
    let tail: Vec<&&String> = keys
        .iter()
        .filter(|k| {
            let ks: Vec<String> = k.to_lowercase().split('.').map(str::to_string).collect();
            ks[ks.len().saturating_sub(parts)..].join(".") == folded
        })
        .collect();
    if tail.len() == 1 {
        (*tail[0]).clone()
    } else {
        written
    }
}

/// What [`read_malloy_folders`] read: `(file, source)` pairs, and `(what, reason)` it could not.
pub type MalloyFolders = (Vec<(String, MalloySource)>, Vec<(String, String)>);

/// `(file, source)` for every source of every `.malloy` file under `folders`, and what could not
/// be read (`(what, reason)`).
pub fn read_malloy_folders(folders: &[&Path]) -> MalloyFolders {
    let mut texts: Vec<(String, String)> = Vec::new();
    let mut unknown = Vec::new();
    for folder in folders {
        let mut files: Vec<std::path::PathBuf> = walkdir::WalkDir::new(folder)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_type().is_file()
                    && e.path()
                        .extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("malloy"))
            })
            .map(|e| e.path().to_path_buf())
            .collect();
        files.sort();
        if files.len() > MAX_MALLOY_FILES {
            unknown.push((
                kumosql_core::fs_paths::display_path(folder).to_string(),
                format!(
                    "{} Malloy files; only the first {MAX_MALLOY_FILES} were read",
                    files.len()
                ),
            ));
        }
        for path in files.iter().take(MAX_MALLOY_FILES) {
            let name = path
                .strip_prefix(folder)
                .unwrap_or(path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            match kumosql_core::fs_paths::metadata(path) {
                Ok(m) if m.len() > MAX_MALLOY_FILE => {
                    unknown.push((name, "a Malloy file over 1 MB was not read".into()))
                }
                _ => match kumosql_core::fs_paths::read_to_string(path) {
                    Ok(text) => texts.push((name, text)),
                    Err(_) => unknown.push((name, "the Malloy file could not be read".into())),
                },
            }
        }
    }
    let mut known: BTreeMap<String, MalloySource> = BTreeMap::new();
    for (_, text) in &texts {
        for source in read_malloy(text, &BTreeMap::new()).sources {
            known.insert(source.name.clone(), source);
        }
    }
    let mut found = Vec::new();
    for (name, text) in &texts {
        let sources = read_malloy(text, &known);
        unknown.extend(
            sources
                .unknown
                .iter()
                .map(|(w, r)| (format!("{name}: {w}"), r.clone())),
        );
        found.extend(sources.sources.into_iter().map(|s| (name.clone(), s)));
    }
    (found, unknown)
}

/// A definition for every Malloy dimension and measure, with its meaning in the same form as a
/// model column's: each field becomes a small SQL query over its source's table, profiled together.
pub fn malloy_definitions(
    pipeline: &Pipeline,
    sources: &[(String, MalloySource)],
    profiles: &dyn Profiles,
) -> Vec<Definition> {
    let mut queries: BTreeMap<String, String> = BTreeMap::new();
    let mut pending: Vec<(String, Definition)> = Vec::new();
    let mut found = Vec::new();
    for (file, source) in sources {
        let label = format!("{file}:{}", source.name);
        let fields: Fields = source
            .fields
            .iter()
            .map(|f| (f.name.clone(), (f.kind.clone(), f.expression.clone())))
            .collect();
        if fields.is_empty() {
            continue;
        }
        let base_definition = |name: &str, kind: &str, expression: &str| Definition {
            table: label.clone(),
            column: name.to_string(),
            origin: "malloy".into(),
            kind: "unknown".into(),
            written: Some(expression.to_string()),
            measure: kind == "measure",
            ..Definition::default()
        };
        let Some(table) = &source.table else {
            for f in &source.fields {
                let mut d = base_definition(&f.name, &f.kind, &f.expression);
                d.reason = Some("the table of the Malloy source is unknown".into());
                found.push(d);
            }
            continue;
        };
        let key = resolve_table(pipeline, table);
        let mut where_: Vec<String> = Vec::new();
        let mut where_problem: Option<String> = None;
        for condition in &source.filters {
            match malloy_sql(condition, &fields, &[]) {
                Ok(sql) => where_.push(format!("({sql})")),
                Err(e) => {
                    where_problem =
                        Some(format!("the source's where: could not be translated ({e})"))
                }
            }
        }
        for f in &source.fields {
            let measure = f.kind == "measure";
            let mut definition = base_definition(&f.name, &f.kind, &f.expression);
            if !measure {
                definition.grain = source
                    .primary_key
                    .as_ref()
                    .map(|k| format!("{k} (primary_key)"));
            }
            let (base, cond) = split_filter(&f.expression);
            let others: Fields = fields
                .iter()
                .filter(|(k, _)| **k != f.name)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let translated = malloy_sql(&base, &others, &[]).and_then(|select| {
                let mut conditions = if measure { where_.clone() } else { Vec::new() };
                if let (true, Some(c)) = (measure, &cond) {
                    conditions.push(format!("({})", malloy_sql(c, &fields, &[])?));
                }
                Ok((select, conditions))
            });
            let (select, conditions) = match translated {
                Ok(t) => t,
                Err(e) => {
                    definition.reason = Some(format!("Malloy expression not translated: {e}"));
                    found.push(definition);
                    continue;
                }
            };
            if let (true, Some(problem)) = (measure, &where_problem) {
                definition.reason = Some(problem.clone());
                found.push(definition);
                continue;
            }
            let query_key = queries.len().to_string();
            let mut sql = format!("SELECT {select} AS `{}` FROM `{key}`", f.name);
            if !conditions.is_empty() {
                sql.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
            }
            queries.insert(query_key.clone(), sql);
            pending.push((query_key, definition));
        }
    }
    let profiled = if queries.is_empty() {
        BTreeMap::new()
    } else {
        profiles.queries(&queries)
    };
    for (query_key, mut definition) in pending {
        let attribute = profiled
            .get(&query_key)
            .and_then(|p| p.attributes.first().cloned());
        match attribute.as_ref().and_then(|a| a.meaning.clone()) {
            None => {
                definition.reason = Some(
                    attribute
                        .and_then(|a| a.reason)
                        .unwrap_or_else(|| "the Malloy field could not be profiled".into()),
                );
            }
            Some(meaning) => {
                definition.kind = kind_of(Some(&meaning)).into();
                definition.meaning = Some(meaning);
                definition.filters = profiled[&query_key].filters.clone();
            }
        }
        found.push(definition);
    }
    found
}

// ------------------------------------------------------------------------------ comparing

const SOURCE_COLUMN: &str = r"col:(?:\[[A-Z_][A-Z0-9_]*\]|[^\s()|,\[\]])+";

fn column_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"(?:field\({SOURCE_COLUMN}, [A-Za-z0-9_.]+\)|{SOURCE_COLUMN})"
        ))
        .expect("valid")
    })
}

fn field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"field\((col:[^,()]+), ([A-Za-z0-9_.]+)\)").expect("valid"))
}

fn template_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{[^{}]*\}").expect("valid"))
}

/// Remove `agg:`, `expr:`, `window:`, `const:`, `opaque:` markers not inside a word or string.
fn strip_prefixes(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:agg|expr|window|const|opaque):").expect("valid"));
    let mut out = String::new();
    let mut last = 0;
    for m in re.find_iter(text) {
        let prev = text[..m.start()].chars().next_back();
        if prev.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '\'') {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

fn short_column(text: &str) -> String {
    if let Some(c) = field_re()
        .captures(text)
        .filter(|c| c[0].len() == text.len())
    {
        return format!("{}.{}", short_column(&c[1]), &c[2]);
    }
    let body = text.strip_prefix("col:").unwrap_or(text);
    let parts: Vec<&str> = body.split('.').collect();
    if parts.len() >= 4 {
        parts[1..].join(".")
    } else {
        parts.join(".")
    }
}

/// A meaning as an analyst reads it: no `col:`/`agg:` markers, table names without their project.
pub fn show(meaning: Option<&str>) -> String {
    let Some(m) = meaning else {
        return "?".into();
    };
    let text = field_re().replace_all(m, |c: &regex::Captures<'_>| short_column(&c[0]));
    let text = column_re().replace_all(&text, |c: &regex::Captures<'_>| short_column(&c[0]));
    strip_prefixes(&text)
}

pub fn show_filter(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^('(?:[^']|'')*'|-?\d+(?:\.\d+)?|NULL|TRUE|FALSE) (=|<>|!=) (.+)$")
            .expect("valid")
    });
    let shown = show(Some(text));
    match re.captures(&shown) {
        Some(c) => format!("{} {} {}", &c[3], &c[2], &c[1]),
        None => shown,
    }
}

fn placeholder(column: &str) -> String {
    format!(
        "__kc_{}__",
        &hex::encode(Sha256::digest(column.as_bytes()))[..10]
    )
}

/// A meaning parsed as SQL, its columns replaced by placeholders.
pub fn tree_of(meaning: Option<&str>) -> (Option<Expr>, BTreeMap<String, String>) {
    let mut names = BTreeMap::new();
    let Some(m) = meaning.filter(|m| !m.is_empty() && !m.starts_with("union(")) else {
        return (None, names);
    };
    let text = template_re()
        .replace_all(m, |c: &regex::Captures<'_>| {
            let holder = placeholder(&c[0]);
            names.insert(holder.clone(), c[0].to_string());
            holder
        })
        .into_owned();
    let mut swap = |c: &regex::Captures<'_>| {
        let holder = placeholder(&c[0]);
        names.insert(holder.clone(), short_column(&c[0]));
        holder
    };
    let text = field_re().replace_all(&text, &mut swap).into_owned();
    let text = column_re().replace_all(&text, &mut swap).into_owned();
    let text = strip_prefixes(&text);
    (kumosql_sql::parse_expr(&text).ok(), names)
}

fn bare(node: &Expr) -> &Expr {
    node.unnested()
}

fn same(a: &Expr, b: &Expr) -> bool {
    expr_to_sql(bare(a)) == expr_to_sql(bare(b))
}

fn is_atom(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_) | Expr::Parameter(_)
    )
}

/// What a node is besides its children: two nodes with different heads differ as a whole.
fn head(e: &Expr) -> String {
    match e {
        Expr::BinaryOp { op, .. } => format!("bin:{}", op.as_str()),
        Expr::UnaryOp { op, .. } => format!("un:{op:?}"),
        Expr::Function(f) => format!(
            "fn:{}:{}:{}:{}",
            f.upper_name(),
            f.distinct,
            f.over.is_some(),
            f.args
                .iter()
                .filter(|a| !matches!(a, FunctionArg::Expr(_)))
                .count()
        ),
        Expr::Cast {
            data_type, safe, ..
        } => format!(
            "cast:{}:{safe}",
            kumosql_sql::printer::data_type_to_sql(data_type)
        ),
        Expr::IsNull { negated, .. } => format!("isnull:{negated}"),
        Expr::IsBool { value, negated, .. } => format!("isbool:{value:?}:{negated}"),
        Expr::InList { negated, list, .. } => format!("in:{negated}:{}", list.len()),
        Expr::Between { negated, .. } => format!("between:{negated}"),
        Expr::Like { negated, .. } => format!("like:{negated}"),
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            format!(
                "case:{}:{}:{}",
                operand.is_some(),
                branches.len(),
                else_result.is_some()
            )
        }
        Expr::Extract { .. } => "extract".into(),
        other => format!("{:?}", std::mem::discriminant(other)),
    }
}

/// A pair that differs, with the aggregate it is the direct argument of (upper name).
type Pair<'e> = (&'e Expr, &'e Expr, Option<String>);

/// The smallest pairs of sub-expressions in which `a` and `b` differ (empty when the same).
fn diff<'e>(
    a: &'e Expr,
    b: &'e Expr,
    parent: Option<String>,
    out: &mut Vec<Pair<'e>>,
    limit: usize,
) {
    let (a, b) = (bare(a), bare(b));
    if out.len() >= limit || same(a, b) {
        return;
    }
    if std::mem::discriminant(a) != std::mem::discriminant(b) || is_atom(a) || head(a) != head(b) {
        out.push((a, b, parent));
        return;
    }
    let (ca, cb) = (a.children(), b.children());
    if ca.len() != cb.len() {
        out.push((a, b, parent));
        return;
    }
    let here = match a {
        Expr::Function(f) => Some(f.upper_name()),
        _ => None,
    };
    for (x, y) in ca.into_iter().zip(cb) {
        diff(x, y, here.clone(), out, limit);
    }
}

fn function_args(e: &Expr) -> Option<(String, Vec<&Expr>)> {
    match e {
        Expr::Function(f) => Some((
            f.upper_name(),
            f.args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(x) => Some(x),
                    _ => None,
                })
                .collect(),
        )),
        _ => None,
    }
}

fn is_null(e: &Expr) -> bool {
    matches!(bare(e), Expr::Literal(Literal::Null))
}

fn is_count_star(e: &Expr) -> bool {
    matches!(bare(e), Expr::Function(f) if f.upper_name() == "COUNT" && f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard)))
}

/// `c` when `wrapped` keeps `plain` only where `c` holds (`CASE WHEN c THEN x END`,
/// `IF(c, x, NULL)`, `COUNTIF(c)` for `COUNT(*)`).
fn condition_of<'e>(plain: &'e Expr, wrapped: &'e Expr) -> Option<&'e Expr> {
    let (plain, wrapped) = (bare(plain), bare(wrapped));
    if let Expr::Case {
        operand: None,
        branches,
        else_result,
    } = wrapped
    {
        if branches.len() == 1 && else_result.as_deref().is_none_or(is_null) {
            let value = &branches[0].result;
            let star = matches!(plain, Expr::Identifier(i) if i.value == "*")
                || matches!(bare(value), Expr::Literal(_)) && is_count_star(plain);
            if same(value, plain) || star {
                return Some(&branches[0].condition);
            }
        }
    }
    if let Some((name, args)) = function_args(wrapped) {
        if name == "IF"
            && args.len() >= 2
            && args.get(2).is_none_or(|d| is_null(d))
            && same(args[1], plain)
        {
            return Some(args[0]);
        }
        if (name == "COUNTIF" || name == "COUNT_IF") && is_count_star(plain) && !args.is_empty() {
            return Some(args[0]);
        }
    }
    None
}

/// The value `wrapped` puts in place of NULL when it is `COALESCE(plain, v)` / `IFNULL(plain, v)`.
fn null_default<'e>(plain: &'e Expr, wrapped: &'e Expr) -> Option<&'e Expr> {
    let (name, args) = function_args(bare(wrapped))?;
    (matches!(name.as_str(), "COALESCE" | "IFNULL") && args.len() == 2 && same(args[0], plain))
        .then(|| args[1])
}

const KEEPING_CASTS: [&str; 8] = [
    "STRING",
    "NUMERIC",
    "BIGNUMERIC",
    "DECIMAL",
    "BIGDECIMAL",
    "FLOAT64",
    "FLOAT",
    "DOUBLE",
];
const NULL_SKIPPING: [&str; 6] = ["SUM", "AVG", "MIN", "MAX", "COUNT", "APPROX_COUNT_DISTINCT"];

fn cast_of(a: &Expr, b: &Expr) -> Option<String> {
    for (outer, inner) in [(bare(a), bare(b)), (bare(b), bare(a))] {
        if let Expr::Cast {
            expr, data_type, ..
        } = outer
        {
            if same(expr, inner) {
                return Some(kumosql_sql::printer::data_type_to_sql(data_type).to_uppercase());
            }
        }
    }
    None
}

/// Definitions with the same meaning (and, for an aggregate, the same row filters).
#[derive(Debug, Clone)]
pub struct Group {
    pub meaning: String,
    pub filters: Vec<String>,
    pub kind: String,
    pub members: Vec<Definition>,
    tree: Option<Expr>,
    names: BTreeMap<String, String>,
}

impl Group {
    pub fn aggregated(&self) -> bool {
        self.meaning.contains("agg:") || self.meaning.starts_with("window:")
    }

    fn filter_sets(&self) -> Vec<BTreeSet<String>> {
        let mut out: Vec<BTreeSet<String>> = Vec::new();
        for m in &self.members {
            let set: BTreeSet<String> = m.filters.iter().cloned().collect();
            if !out.contains(&set) {
                out.push(set);
            }
        }
        out
    }
}

/// How two groups of one term relate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub same: bool,
    /// same, rollup, filter_placement, cast, filter, constant, nulls, aggregate, column, expression
    pub kind: String,
    pub text: String,
    pub cost: usize,
}

fn relation(same: bool, kind: &str, text: String, cost: usize) -> Relation {
    Relation {
        same,
        kind: kind.into(),
        text,
        cost,
    }
}

fn order_of(kind: &str) -> usize {
    match kind {
        "same" | "rollup" | "filter_placement" => 0,
        "cast" | "constant" | "nulls" => 1,
        "filter" => 2,
        "aggregate" => 3,
        "column" => 4,
        "expression" => 5,
        _ => 9,
    }
}

fn render(node: &Expr, names: &BTreeMap<String, String>) -> String {
    let mut text = expr_to_sql(node);
    for (holder, name) in names {
        text = text
            .replace(&format!("`{holder}`"), name)
            .replace(holder.as_str(), name);
    }
    text
}

fn clip(text: &str, limit: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        joined
    } else {
        format!(
            "{}...",
            joined
                .chars()
                .take(limit.saturating_sub(3))
                .collect::<String>()
        )
    }
}

fn filter_phrase(
    extra_a: &BTreeSet<String>,
    extra_b: &BTreeSet<String>,
    la: &str,
    lb: &str,
) -> String {
    let shown = |s: &BTreeSet<String>| {
        s.iter()
            .map(|f| show_filter(f))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let (a, b) = (shown(extra_a), shown(extra_b));
    match (extra_a.is_empty(), extra_b.is_empty()) {
        (false, true) => format!("WHERE {} (in {la} only)", clip(&a, 120)),
        (true, false) => format!("WHERE {} (in {lb} only)", clip(&b, 120)),
        _ => format!(
            "WHERE {} in {la}, WHERE {} in {lb}",
            clip(&a, 80),
            clip(&b, 80)
        ),
    }
}

fn matches_filter(condition: &Expr, filters: &BTreeSet<String>) -> bool {
    let trees: Vec<Option<Expr>> = filters.iter().map(|f| tree_of(Some(f)).0).collect();
    if trees.iter().any(Option::is_none) || trees.len() != 1 {
        return false;
    }
    same(condition, trees[0].as_ref().expect("checked"))
}

/// How two groups of one term relate: the same definition seen two ways, or how they differ.
pub fn compare(a: &Group, b: &Group, la: &str, lb: &str) -> Relation {
    let mut names = a.names.clone();
    names.extend(b.names.clone());
    let filters_matter = a.aggregated() || b.aggregated();
    let set_of = |g: &Group| -> BTreeSet<String> {
        if g.aggregated() {
            g.filters.iter().cloned().collect()
        } else {
            g.filter_sets().into_iter().next().unwrap_or_default()
        }
    };
    let (fa, fb) = (set_of(a), set_of(b));
    // a SUM of a column over the rows that hold it: the same definition at a coarser grain
    for (big, small, lbig, lsmall) in [(a, b, la, lb), (b, a, lb, la)] {
        if let (Some(tree), Some(small_tree)) = (big.tree.as_ref().map(bare), small.tree.as_ref()) {
            if let Some((name, args)) = function_args(tree) {
                if name == "SUM"
                    && !small.aggregated()
                    && args.len() == 1
                    && same(args[0], small_tree)
                {
                    let sets = small.filter_sets();
                    let big_set: BTreeSet<String> = big.filters.iter().cloned().collect();
                    if sets.contains(&big_set) {
                        return relation(
                            true,
                            "rollup",
                            format!("{lbig} is the SUM of {lsmall} over the same rows"),
                            0,
                        );
                    }
                    let other = sets.into_iter().next().unwrap_or_default();
                    let extra = filter_phrase(
                        &big_set.difference(&other).cloned().collect(),
                        &other.difference(&big_set).cloned().collect(),
                        lbig,
                        lsmall,
                    );
                    return relation(
                        false,
                        "filter",
                        format!("differ only in {extra}; {lbig} sums the values of {lsmall}"),
                        1,
                    );
                }
            }
        }
    }
    let minus = |x: &BTreeSet<String>, y: &BTreeSet<String>| -> BTreeSet<String> {
        x.difference(y).cloned().collect()
    };
    let (Some(ta), Some(tb)) = (&a.tree, &b.tree) else {
        let filters = if filters_matter && fa != fb {
            format!(
                "; and in {}",
                filter_phrase(&minus(&fa, &fb), &minus(&fb, &fa), la, lb)
            )
        } else {
            String::new()
        };
        return relation(
            false,
            "expression",
            format!(
                "differ: {} vs {}{filters}",
                clip(&show(Some(&a.meaning)), 70),
                clip(&show(Some(&b.meaning)), 70)
            ),
            9,
        );
    };
    let mut pairs: Vec<Pair<'_>> = Vec::new();
    diff(ta, tb, None, &mut pairs, 6);
    let extra_filters = filters_matter && fa != fb;
    let cost = pairs.len() + usize::from(extra_filters);
    if pairs.is_empty() {
        if !extra_filters {
            return relation(true, "same", "the same expression".into(), 0);
        }
        return relation(
            false,
            "filter",
            format!(
                "differ only in {}",
                filter_phrase(&minus(&fa, &fb), &minus(&fb, &fa), la, lb)
            ),
            cost,
        );
    }
    let casts: Vec<Option<String>> = pairs.iter().map(|(x, y, _)| cast_of(x, y)).collect();
    if casts.iter().all(Option::is_some) && !extra_filters {
        let casts: Vec<String> = casts.into_iter().flatten().collect();
        let keeps = |c: &String| KEEPING_CASTS.contains(&c.split('(').next().unwrap_or(c));
        if casts.iter().all(keeps) {
            return relation(true, "cast", "the same values in another type".into(), 0);
        }
        let mut changing: Vec<String> = casts.into_iter().filter(|c| !keeps(c)).collect();
        changing.sort();
        changing.dedup();
        return relation(
            false,
            "cast",
            format!(
                "differ only in a cast to {}, which can change the values",
                changing.join(", ")
            ),
            cost,
        );
    }
    if pairs.len() == 1 && !extra_filters {
        let (x, y, _) = &pairs[0];
        for (plain, wrapped, lwrapped) in [(*x, *y, lb), (*y, *x, la)] {
            if let Some(default) = null_default(plain, wrapped) {
                return relation(
                    false,
                    "nulls",
                    format!(
                        "differ only in NULL handling: {lwrapped} replaces NULL with {}",
                        clip(&render(default, &names), 40)
                    ),
                    cost,
                );
            }
        }
    }
    if pairs.len() == 1 {
        let (x, y, parent) = &pairs[0];
        for (plain, wrapped, lplain, lwrapped, fplain, fwrapped) in
            [(*x, *y, la, lb, &fa, &fb), (*y, *x, lb, la, &fb, &fa)]
        {
            let Some(condition) = condition_of(plain, wrapped) else {
                continue;
            };
            let shown = show_filter(&render(condition, &names));
            let countif = function_args(bare(wrapped))
                .is_some_and(|(n, _)| n == "COUNTIF" || n == "COUNT_IF");
            let skips_nulls = countif
                || parent
                    .as_deref()
                    .is_some_and(|p| NULL_SKIPPING.contains(&p));
            let only_plain = minus(fplain, fwrapped);
            if filters_matter
                && skips_nulls
                && !only_plain.is_empty()
                && matches_filter(condition, &only_plain)
                && fwrapped.is_subset(fplain)
            {
                return relation(true, "filter_placement", format!("the same filter written as WHERE in {lplain} and as CASE WHEN {shown} in {lwrapped}"), 0);
            }
            let rest = if extra_filters {
                format!(
                    "; and in {}",
                    filter_phrase(
                        &minus(fplain, fwrapped),
                        &minus(fwrapped, fplain),
                        lplain,
                        lwrapped
                    )
                )
            } else {
                String::new()
            };
            return relation(
                false,
                "filter",
                format!(
                    "differ only in a filter: {lwrapped} keeps only {} inside the aggregate{rest}",
                    clip(&shown, 100)
                ),
                cost,
            );
        }
    }
    let rest = if extra_filters {
        format!(
            "; and in {}",
            filter_phrase(&minus(&fa, &fb), &minus(&fb, &fa), la, lb)
        )
    } else {
        String::new()
    };
    let is_constant = |e: &Expr| {
        matches!(bare(e), Expr::Literal(_))
            || matches!(bare(e), Expr::UnaryOp { op: UnaryOperator::Minus, expr } if matches!(**expr, Expr::Literal(_)))
    };
    if pairs
        .iter()
        .all(|(x, y, _)| is_constant(x) && is_constant(y))
    {
        let shown = pairs
            .iter()
            .take(3)
            .map(|(x, y, _)| format!("{} vs {}", render(x, &names), render(y, &names)))
            .collect::<Vec<_>>()
            .join(", ");
        let only = if rest.is_empty() { "only " } else { "" };
        return relation(
            false,
            "constant",
            format!("differ {only}in a constant: {shown}{rest}"),
            cost,
        );
    }
    if pairs.len() == 1 {
        let (x, y, _) = &pairs[0];
        if let (Some((nx, ax)), Some((ny, ay))) = (function_args(bare(x)), function_args(bare(y))) {
            let agg = |n: &str| crate::lineage::AGGREGATES.contains(&n);
            if agg(&nx)
                && agg(&ny)
                && nx != ny
                && ax.len() == 1
                && ay.len() == 1
                && same(ax[0], ay[0])
            {
                return relation(
                    false,
                    "aggregate",
                    format!(
                        "{nx} in {la} vs {ny} in {lb} of {}{rest}",
                        clip(&render(ax[0], &names), 60)
                    ),
                    cost,
                );
            }
        }
    }
    let is_column = |e: &Expr| matches!(bare(e), Expr::Identifier(_) | Expr::CompoundIdentifier(_));
    if pairs.iter().all(|(x, y, _)| is_column(x) && is_column(y)) {
        let shown = pairs
            .iter()
            .take(3)
            .map(|(x, y, _)| format!("{} vs {}", render(x, &names), render(y, &names)))
            .collect::<Vec<_>>()
            .join(", ");
        return relation(
            false,
            "column",
            format!("different source columns: {shown}{rest}"),
            cost,
        );
    }
    let (x, y, _) = &pairs[0];
    let more = if pairs.len() > 1 {
        format!(" (+{} more)", pairs.len() - 1)
    } else {
        String::new()
    };
    relation(
        false,
        "expression",
        format!(
            "differ in {} vs {}{more}{rest}",
            clip(&render(x, &names), 60),
            clip(&render(y, &names), 60)
        ),
        cost,
    )
}

// ------------------------------------------------------------------------------ grouping

/// One definition of a term as shown: groups that are the same definition.
#[derive(Debug, Clone)]
pub struct Entry {
    pub number: usize,
    pub groups: Vec<Group>,
}

impl Entry {
    pub fn lead(&self) -> &Group {
        &self.groups[0]
    }

    pub fn members(&self) -> Vec<&Definition> {
        self.groups.iter().flat_map(|g| g.members.iter()).collect()
    }

    pub fn to_json(&self) -> Value {
        let lead = self.lead();
        let mut tables = Vec::new();
        for (i, group) in self.groups.iter().enumerate() {
            for m in &group.members {
                tables.push(json!({"table": m.table, "column": m.column, "origin": m.origin, "grain": m.grain,
                    "measure": m.measure, "carried": m.carried,
                    "as": if i == 0 { Value::Null } else { json!(show(Some(&group.meaning))) }, "written": m.written}));
            }
        }
        json!({"number": self.number, "expression": show(Some(&lead.meaning)), "meaning": lead.meaning, "kind": lead.kind,
               "filters": if lead.aggregated() { lead.filters.iter().map(|f| show_filter(f)).collect::<Vec<_>>() } else { Vec::new() },
               "tables": tables})
    }
}

/// One term and its definitions.
#[derive(Debug, Clone)]
pub struct Term {
    pub term: String,
    pub names: Vec<String>,
    pub definitions: Vec<Entry>,
    pub unknown: Vec<Definition>,
    /// `{between: [a, b], kind, text}`.
    pub differences: Vec<Value>,
    pub declared: Vec<Value>,
}

impl Term {
    pub fn conflict(&self) -> bool {
        self.definitions.len() >= 2
    }

    pub fn tables(&self) -> usize {
        let mut set: BTreeSet<&str> = self
            .definitions
            .iter()
            .flat_map(|e| e.members())
            .map(|m| m.table.as_str())
            .collect();
        set.extend(self.unknown.iter().map(|m| m.table.as_str()));
        set.len()
    }

    pub fn tier(&self) -> Option<&'static str> {
        if !self.conflict() {
            return None;
        }
        Some(
            if self
                .definitions
                .iter()
                .any(|e| COMPUTED.contains(&e.lead().kind.as_str()))
            {
                "computed"
            } else {
                "passthrough"
            },
        )
    }

    pub fn acknowledged(&self) -> bool {
        let covered: BTreeSet<u64> = self
            .declared
            .iter()
            .filter(|d| matches!(d["status"].as_str(), Some("differs") | Some("missing")))
            .flat_map(|d| d["definitions"].as_array().cloned().unwrap_or_default())
            .filter_map(|v| v.as_u64())
            .collect();
        self.conflict()
            && self
                .definitions
                .iter()
                .all(|e| covered.contains(&(e.number as u64)))
    }

    pub fn generic(&self) -> bool {
        let known: BTreeSet<&str> = self
            .definitions
            .iter()
            .flat_map(|e| e.members())
            .map(|m| m.table.as_str())
            .collect();
        self.definitions.len() >= 4 && (self.definitions.len() as f64) >= 0.6 * known.len() as f64
    }

    fn rank(&self) -> (usize, bool, bool, i64, i64, String) {
        let tier = self
            .tier()
            .and_then(|t| TIERS.iter().position(|x| *x == t))
            .unwrap_or(9);
        (
            tier,
            self.generic(),
            self.acknowledged(),
            -(self.tables() as i64),
            -(self.definitions.len() as i64),
            self.term.clone(),
        )
    }

    /// One line: `revenue: 3 definitions in 5 tables (computed); 2 vs 1 differ only in WHERE ...`.
    pub fn summary(&self) -> String {
        let n = self.definitions.len();
        let t = self.tables();
        let mut head = format!(
            "{}: {n} definition{} in {t} table{}",
            self.term,
            if n != 1 { "s" } else { "" },
            if t != 1 { "s" } else { "" }
        );
        if let Some(tier) = self.tier() {
            head.push_str(&format!(
                " ({tier}{})",
                if self.generic() {
                    ", likely a generic name"
                } else {
                    ""
                }
            ));
        }
        if let Some(first) = self.differences.first() {
            head.push_str(&format!(
                "; {} vs {}: {}",
                first["between"][0],
                first["between"][1],
                first["text"].as_str().unwrap_or("")
            ));
        }
        head
    }

    pub fn to_json(&self) -> Value {
        json!({"term": self.term, "names": self.names, "conflict": self.conflict(), "tier": self.tier(),
               "tables": self.tables(), "generic_name": self.generic(),
               "definitions": self.definitions.iter().map(Entry::to_json).collect::<Vec<_>>(),
               "differences": self.differences, "declared": self.declared, "acknowledged": self.acknowledged(),
               "unknown_definitions": self.unknown.iter().map(|m| json!({"table": m.table, "column": m.column, "origin": m.origin, "reason": m.reason})).collect::<Vec<_>>()})
    }
}

/// Every term of a project.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub terms: BTreeMap<String, Term>,
    pub skipped_key_like: usize,
    /// `(what, reason)`.
    pub unknown: Vec<(String, String)>,
    pub definitions: usize,
}

impl Report {
    pub fn conflicts(&self) -> Vec<&Term> {
        let mut found: Vec<&Term> = self.terms.values().filter(|t| t.conflict()).collect();
        found.sort_by_key(|t| t.rank());
        found
    }

    pub fn shared(&self) -> Vec<&Term> {
        self.terms.values().filter(|t| t.tables() >= 2).collect()
    }

    pub fn counts(&self) -> Value {
        let conflicts = self.conflicts();
        let shared = self.shared();
        json!({
            "definitions": self.definitions,
            "terms_in_several_tables": shared.len(),
            "conflicts": conflicts.len(),
            "computed": conflicts.iter().filter(|t| t.tier() == Some("computed")).count(),
            "passthrough": conflicts.iter().filter(|t| t.tier() == Some("passthrough")).count(),
            "consistent": shared.iter().filter(|t| !t.conflict() && !t.definitions.is_empty()).count(),
            "unchecked": shared.iter().filter(|t| !t.conflict() && !t.unknown.is_empty() && t.definitions.len() + t.unknown.len() >= 2).count(),
            "key_like_skipped": self.skipped_key_like,
        })
    }

    pub fn to_json(&self, limit: Option<usize>) -> Value {
        let conflicts = self.conflicts();
        let shown: Vec<&&Term> = conflicts.iter().take(limit.unwrap_or(usize::MAX)).collect();
        json!({"format": FORMAT, "counts": self.counts(),
               "conflicts": shown.iter().map(|t| t.to_json()).collect::<Vec<_>>(),
               "conflicts_shown": format!("{} of {}", shown.len(), conflicts.len()),
               "unknown": self.unknown.iter().map(|(w, r)| json!({"what": w, "reason": r})).collect::<Vec<_>>()})
    }
}

/// A saved equivalence entry (`left`, `right`, `columns`, `whole`, `status`, `explanation`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Declaration {
    left: Option<String>,
    right: Option<String>,
    columns: Vec<(Option<String>, Option<String>)>,
    whole: bool,
    status: String,
    explanation: Option<String>,
}

fn declarations(items: &[Value]) -> Vec<Declaration> {
    let folded = |v: &Value| {
        v.as_str()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase().trim_matches('`').to_string())
    };
    items
        .iter()
        .filter_map(|d| d.as_object())
        .map(|d| Declaration {
            left: d.get("left").and_then(folded),
            right: d.get("right").and_then(folded),
            columns: d
                .get("columns")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| p.as_array().filter(|a| a.len() == 2))
                .map(|p| {
                    (
                        p[0].as_str().map(str::to_lowercase),
                        p[1].as_str().map(str::to_lowercase),
                    )
                })
                .collect(),
            whole: d.get("whole").and_then(Value::as_bool).unwrap_or(false),
            status: d
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("equal")
                .to_string(),
            explanation: d
                .get("explanation")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
        .collect()
}

fn names_table(declared: Option<&str>, key: &str) -> bool {
    let Some(d) = declared else {
        return false;
    };
    let key = key.to_lowercase();
    key == d || key.ends_with(&format!(".{d}"))
}

fn declared_for(term: &Term, declarations: &[Declaration]) -> Vec<Value> {
    let mut found = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    let entries = &term.definitions;
    for (i, first) in entries.iter().enumerate() {
        for second in &entries[i + 1..] {
            for a in first.members() {
                for b in second.members() {
                    if a.origin != "model" || b.origin != "model" {
                        continue;
                    }
                    for item in declarations {
                        for (x, y) in [(a, b), (b, a)] {
                            if !(names_table(item.left.as_deref(), &x.table)
                                && names_table(item.right.as_deref(), &y.table))
                            {
                                continue;
                            }
                            let pair =
                                (Some(x.column.to_lowercase()), Some(y.column.to_lowercase()));
                            if !item.columns.contains(&pair) && !(item.whole && pair.0 == pair.1) {
                                continue;
                            }
                            if !seen.insert((x.table.clone(), y.table.clone(), item.status.clone()))
                            {
                                continue;
                            }
                            let verb = match item.status.as_str() {
                                "equal" => "declared equal",
                                "differs" => "recorded as differing",
                                "missing" => "recorded as missing",
                                other => other,
                            };
                            let mut text = format!(
                                "{}.{} and {}.{} are {verb} in the saved equivalences",
                                x.table, x.column, y.table, y.column
                            );
                            if item.status == "equal" {
                                text.push_str(", yet their definitions differ (an assumption about the data, not a proof)");
                            }
                            if let Some(e) = &item.explanation {
                                text.push_str(&format!(" [{e}]"));
                            }
                            let in_first = first.members().iter().any(|m| std::ptr::eq(*m, x));
                            let numbers = if in_first {
                                [first.number, second.number]
                            } else {
                                [second.number, first.number]
                            };
                            found.push(json!({"left": x.table, "right": y.table, "columns": [x.column, y.column],
                                "definitions": numbers, "status": item.status, "explanation": item.explanation, "text": text}));
                        }
                    }
                }
            }
        }
    }
    found
}

/// Options of [`find_conflicts`].
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub include_keys: bool,
    pub variants: bool,
    /// Saved equivalence entries (JSON objects).
    pub equivalences: Vec<Value>,
    /// Only these terms (key-like names among them are kept).
    pub only: Option<Vec<String>>,
}

/// Group `definitions` by term and compare the definitions of each term.
pub fn find_conflicts(
    definitions: Vec<Definition>,
    options: &Options,
    unknown: Vec<(String, String)>,
) -> Report {
    let wanted: Option<BTreeSet<String>> = options
        .only
        .as_ref()
        .map(|o| o.iter().map(|n| term_of(n, options.variants)).collect());
    let saved = declarations(&options.equivalences);
    let mut by_term: BTreeMap<String, Vec<Definition>> = BTreeMap::new();
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    let mut count = 0;
    for d in definitions {
        let term = term_of(&d.column, options.variants);
        if let Some(w) = &wanted {
            if !w.contains(&term) {
                continue;
            }
        } else if !options.include_keys && (is_key_like(&d.column) || is_key_like(&term)) {
            skipped.insert(term);
            continue;
        }
        by_term.entry(term).or_default().push(d);
        count += 1;
    }
    let terms = by_term
        .into_iter()
        .map(|(term, items)| {
            let t = build_term(&term, items, &saved);
            (term, t)
        })
        .collect();
    Report {
        terms,
        skipped_key_like: skipped.len(),
        unknown,
        definitions: count,
    }
}

fn build_term(term: &str, items: Vec<Definition>, saved: &[Declaration]) -> Term {
    let mut ordered: Vec<Group> = Vec::new();
    let mut index: HashMap<(String, Vec<String>), usize> = HashMap::new();
    let unknown: Vec<Definition> = items
        .iter()
        .filter(|d| d.meaning.is_none())
        .cloned()
        .collect();
    for d in items.iter().filter(|d| d.meaning.is_some()) {
        let meaning = d.meaning.clone().expect("filtered");
        let mut filters = if d.aggregated() {
            d.filters.clone()
        } else {
            Vec::new()
        };
        filters.sort();
        let key = (meaning.clone(), filters.clone());
        let at = *index.entry(key).or_insert_with(|| {
            let (tree, names) = tree_of(Some(&meaning));
            ordered.push(Group {
                meaning: meaning.clone(),
                filters,
                kind: d.kind.clone(),
                members: Vec::new(),
                tree,
                names,
            });
            ordered.len() - 1
        });
        ordered[at].members.push(d.clone());
    }
    let mut parent: Vec<usize> = (0..ordered.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    if ordered.len() <= 60 {
        for i in 0..ordered.len() {
            for j in i + 1..ordered.len() {
                let (ri, rj) = (root(&mut parent, i), root(&mut parent, j));
                if ri != rj && compare(&ordered[i], &ordered[j], "the first", "the second").same {
                    parent[rj] = ri;
                }
            }
        }
    }
    let mut clusters: BTreeMap<usize, Vec<Group>> = BTreeMap::new();
    for (i, group) in ordered.iter().enumerate() {
        let r = root(&mut parent, i);
        clusters.entry(r).or_default().push(group.clone());
    }
    let lead_order = |g: &Group| {
        (
            !g.aggregated(),
            !COMPUTED.contains(&g.kind.as_str()),
            usize::MAX - g.members.len(),
            g.meaning.clone(),
        )
    };
    let mut merged: Vec<Vec<Group>> = clusters
        .into_values()
        .map(|mut gs| {
            gs.sort_by_key(lead_order);
            gs
        })
        .collect();
    merged.sort_by_key(|gs| {
        (
            usize::MAX - gs.iter().map(|g| g.members.len()).sum::<usize>(),
            !COMPUTED.contains(&gs[0].kind.as_str()),
            gs[0].meaning.clone(),
        )
    });
    let entries: Vec<Entry> = merged
        .into_iter()
        .enumerate()
        .map(|(n, groups)| Entry {
            number: n + 1,
            groups,
        })
        .collect();
    let mut names: Vec<String> = items
        .iter()
        .map(|d| d.column.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    let mut result = Term {
        term: term.to_string(),
        names,
        definitions: entries,
        unknown,
        differences: Vec::new(),
        declared: Vec::new(),
    };
    if result.definitions.len() >= 2 {
        for later in &result.definitions[1..] {
            let mut best: Option<((usize, usize, usize), usize, Relation)> = None;
            for earlier in &result.definitions[..later.number - 1] {
                let r = compare(
                    later.lead(),
                    earlier.lead(),
                    &later.number.to_string(),
                    &earlier.number.to_string(),
                );
                let rank = (r.cost, order_of(&r.kind), earlier.number);
                if best.as_ref().is_none_or(|b| rank < b.0) {
                    best = Some((rank, earlier.number, r));
                }
            }
            if let Some((_, earlier, r)) = best {
                result.differences.push(
                    json!({"between": [later.number, earlier], "kind": r.kind, "text": r.text}),
                );
            }
        }
        result.declared = declared_for(&result, saved);
    }
    result
}

/// Every definition conflict of a loaded project (and its Malloy sources).
pub fn check_project(
    pipeline: &Pipeline,
    profiles: &dyn Profiles,
    malloy: &[(String, MalloySource)],
    options: &Options,
) -> Report {
    let mut definitions = model_definitions(pipeline, profiles);
    definitions.extend(malloy_definitions(pipeline, malloy, profiles));
    find_conflicts(definitions, options, Vec::new())
}

/// A model key without its project (`ds.orders`); a Malloy label as it is.
pub fn short(key: &str) -> String {
    if key.contains(':') {
        return key.to_string();
    }
    let parts: Vec<&str> = key.split('.').collect();
    parts[parts.len().saturating_sub(2)..].join(".")
}

/// `1. SUM(raw.orders.amount) WHERE ...: ds.rev_a (per customer_id), ds.down (carried)`.
pub fn entry_line(entry: &Entry, limit: usize, width: usize) -> String {
    let lead = entry.lead();
    let mut text = format!(
        "{}. {}",
        entry.number,
        clip(&show(Some(&lead.meaning)), width)
    );
    if lead.aggregated() && !lead.filters.is_empty() {
        text.push_str(&format!(
            " WHERE {}",
            clip(
                &lead
                    .filters
                    .iter()
                    .map(|f| show_filter(f))
                    .collect::<Vec<_>>()
                    .join(" AND "),
                width
            )
        ));
    }
    let mut tables = Vec::new();
    for (i, group) in entry.groups.iter().enumerate() {
        for m in &group.members {
            let mut notes = Vec::new();
            if m.measure {
                notes.push("Malloy measure".to_string());
            } else if let Some(g) = &m.grain {
                notes.push(format!("per {g}"));
            }
            if m.carried {
                notes.push("carried".into());
            }
            if i > 0 {
                notes.push(format!("as {}", show(Some(&group.meaning))));
            }
            let note = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join("; "))
            };
            tables.push(format!("{}{note}", short(&m.table)));
        }
    }
    let mut shown = tables
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if tables.len() > limit {
        shown.push_str(&format!(", +{} more", tables.len() - limit));
    }
    format!("{text}: {shown}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(table: &str, column: &str, meaning: &str, filters: &[&str]) -> Definition {
        Definition {
            table: table.into(),
            column: column.into(),
            origin: "model".into(),
            meaning: Some(meaning.into()),
            kind: kind_of(Some(meaning)).into(),
            filters: filters.iter().map(|s| s.to_string()).collect(),
            ..Definition::default()
        }
    }

    #[test]
    fn names_and_kinds() {
        assert!(is_key_like("order_id") && is_key_like("_loaded_at") && is_key_like("id"));
        assert!(!is_key_like("revenue"));
        assert_eq!(term_of("Total_Revenue_USD", true), "revenue");
        assert_eq!(term_of("Total_Revenue_USD", false), "total_revenue_usd");
        assert_eq!(kind_of(Some("agg:SUM(col:p.d.t.x)")), "aggregate");
        assert_eq!(kind_of(Some("col:p.d.t.x")), "passthrough");
        assert_eq!(kind_of(None), "unknown");
        assert_eq!(
            show(Some("agg:SUM(col:p.raw.orders.amount)")),
            "SUM(raw.orders.amount)"
        );
        assert_eq!(
            show_filter("'paid' = col:p.raw.orders.status"),
            "raw.orders.status = 'paid'"
        );
    }

    #[test]
    fn a_filter_difference_and_a_rollup() {
        let report = find_conflicts(
            vec![
                d(
                    "p.ds.rev_a",
                    "revenue",
                    "agg:SUM(col:p.raw.orders.amount)",
                    &["col:p.raw.orders.status = 'paid'"],
                ),
                d(
                    "p.ds.rev_b",
                    "revenue",
                    "agg:SUM(col:p.raw.orders.amount)",
                    &[],
                ),
                d("p.ds.flat", "amount", "col:p.raw.orders.amount", &[]),
                d(
                    "p.ds.sum",
                    "amount",
                    "agg:SUM(col:p.raw.orders.amount)",
                    &[],
                ),
                d("p.ds.x", "order_id", "col:p.raw.orders.id", &[]),
                d("p.ds.y", "order_id", "col:p.raw.orders.order_id", &[]),
            ],
            &Options::default(),
            Vec::new(),
        );
        assert_eq!(report.skipped_key_like, 1);
        let conflicts = report.conflicts();
        assert_eq!(
            conflicts.len(),
            1,
            "{:#?}",
            report.terms.keys().collect::<Vec<_>>()
        );
        let revenue = conflicts[0];
        assert_eq!(revenue.term, "revenue");
        assert_eq!(revenue.tier(), Some("computed"));
        assert!(
            revenue.summary().contains("differ only in WHERE"),
            "{}",
            revenue.summary()
        );
        assert!(
            !report.terms["amount"].conflict(),
            "a SUM over the same rows is a roll-up"
        );
    }

    #[test]
    fn filter_placement_cast_constant_and_columns() {
        let rel = |a: &str, af: &[&str], b: &str, bf: &[&str]| {
            let report = find_conflicts(
                vec![d("p.d.a", "m", a, af), d("p.d.b", "m", b, bf)],
                &Options::default(),
                Vec::new(),
            );
            let term = &report.terms["m"];
            (
                term.conflict(),
                term.differences
                    .first()
                    .map(|x| x["kind"].as_str().unwrap_or("").to_string()),
            )
        };
        let placed = rel(
            "agg:SUM(col:p.d.t.x)",
            &["col:p.d.t.paid"],
            "agg:SUM(CASE WHEN col:p.d.t.paid THEN col:p.d.t.x END)",
            &[],
        );
        assert_eq!(placed, (false, None), "WHERE c is CASE WHEN c inside SUM");
        assert!(
            !rel("expr:CAST(col:p.d.t.x AS STRING)", &[], "col:p.d.t.x", &[]).0,
            "a value-keeping cast"
        );
        assert_eq!(
            rel("expr:col:p.d.t.x * 1.1", &[], "expr:col:p.d.t.x * 1", &[])
                .1
                .as_deref(),
            Some("constant")
        );
        assert_eq!(
            rel("col:p.d.t.x", &[], "col:p.d.t.y", &[]).1.as_deref(),
            Some("column")
        );
        assert_eq!(
            rel("agg:SUM(col:p.d.t.x)", &[], "agg:AVG(col:p.d.t.x)", &[])
                .1
                .as_deref(),
            Some("aggregate")
        );
        assert_eq!(
            rel("expr:COALESCE(col:p.d.t.x, 0)", &[], "col:p.d.t.x", &[])
                .1
                .as_deref(),
            Some("nulls")
        );
    }

    #[test]
    fn malloy_translates_to_sql_or_says_why_not() {
        let fields: Fields = BTreeMap::from([
            (
                "net".to_string(),
                ("dimension".to_string(), "amount - discount".to_string()),
            ),
            (
                "paid".to_string(),
                (
                    "measure".to_string(),
                    "amount.sum() { where: status = 'paid' }".to_string(),
                ),
            ),
        ]);
        assert_eq!(
            malloy_sql("amount.sum()", &fields, &[]).unwrap(),
            "SUM(`amount`)"
        );
        assert_eq!(
            malloy_sql("net.sum()", &fields, &[]).unwrap(),
            "SUM((`amount` - `discount`))"
        );
        assert_eq!(malloy_sql("count()", &fields, &[]).unwrap(), "COUNT(*)");
        assert!(
            malloy_sql("pick 'big' when amount > 100 else 'small'", &fields, &[])
                .unwrap()
                .starts_with("CASE WHEN")
        );
        assert!(malloy_sql("customers.name", &fields, &[]).is_err());
        assert!(malloy_sql("paid * 2", &fields, &[])
            .unwrap_err()
            .contains("its own filter"));
        assert_eq!(
            split_filter("amount.sum() { where: status = 'paid' }")
                .1
                .as_deref(),
            Some("status = 'paid'")
        );
    }

    #[test]
    fn malloy_text_is_split_by_the_malloy_lexer() {
        let none = Fields::new();
        assert_eq!(
            malloy_sql("amount * 1e3", &none, &[]).unwrap(),
            "`amount` * 1e3"
        );
        assert_eq!(
            malloy_sql("status <> 'paid'", &none, &[]).unwrap(),
            "`status` != 'paid'"
        );
        assert_eq!(
            split_filter("concat('{ where: ', note) { where: paid }"),
            (
                "concat('{ where: ', note)".to_string(),
                Some("paid".to_string())
            )
        );
    }

    #[test]
    fn saved_differs_records_are_shown_and_acknowledge_the_conflict() {
        let equivalences = vec![
            json!({"left": "ds.rev_a", "right": "ds.rev_b", "columns": [["revenue", "revenue"]], "status": "differs", "explanation": "paid only"}),
        ];
        let report = find_conflicts(
            vec![
                d(
                    "p.ds.rev_a",
                    "revenue",
                    "agg:SUM(col:p.raw.orders.amount)",
                    &["col:p.raw.orders.status = 'paid'"],
                ),
                d(
                    "p.ds.rev_b",
                    "revenue",
                    "agg:SUM(col:p.raw.orders.amount)",
                    &[],
                ),
            ],
            &Options {
                equivalences,
                ..Options::default()
            },
            Vec::new(),
        );
        let term = &report.terms["revenue"];
        assert_eq!(term.declared.len(), 1);
        assert!(term.declared[0]["text"]
            .as_str()
            .unwrap()
            .contains("recorded as differing"));
        assert!(term.acknowledged());
        assert!(entry_line(&term.definitions[0], TABLES_SHOWN, 120)
            .starts_with("1. SUM(raw.orders.amount)"));
    }
}
