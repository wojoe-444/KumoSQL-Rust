//! A comparable description of each table: grain, attribute meaning and row scope.
//!
//! Text similarity finds copied SQL. It misses two tables that answer the same question with
//! different SQL. A [`TableProfile`] describes what a table *is*, independent of names and
//! formatting, so profiles of two tables can be compared:
//!
//! * [`Grain`]: the output columns that identify one row (`derived` from the query, `declared`
//!   by the caller or the project with its origin, or `unknown` with a reason).
//! * [`AttributeMeaning`]: what each output column contains, as a canonical string built from
//!   column lineage (`col:<table>.<column>` for a source column, `field(col:..., a.b)` for a path
//!   inside one, `agg:SUM(col:...)` for an aggregate, `expr:...` for anything else).
//! * [`RowScope`]: the normalized filter conjuncts that limit which rows are kept.
//!
//! Nothing is guessed. Whatever cannot be determined is `unknown` with a reason, and a profile is
//! `complete` only when all three parts are known.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::{ColumnRef, LineageStatus, Model, ModelKind, Pipeline, SchemaFile, Target, Transform};
use kumosql_sql::ast::*;
use kumosql_sql::catalog::{volatility, Volatility};
use kumosql_sql::printer::expr_to_sql;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::sqlutil::{
    self, column_parts, column_qualifier_and_name, has_aggregate, is_aggregate_call,
    replace_columns, split_and, split_and_opt, Vars,
};

mod metric_source;
pub use metric_source::{
    meaning_text, meaning_tree, normal_meaning, FilterKind, GroupKeys, JoinFact, MetricResolver,
    Resolved, ScopeFacts, ScopeFilter, SelectRef,
};

const QUERY_KEY: &str = "__proposed_query__";
const MAX_DEPTH: usize = 12;
const MAX_STACK: usize = 160;
/// The meaning of the `NULL` a by-name set operation writes for a column an operand lacks, as a
/// written `SELECT NULL` reads.
const PADDED_NULL: &str = "const:NULL";

/// How a source column meaning is written, for code that searches meanings for the columns they
/// read. A table name may hold `[PLACEHOLDER]` parts; an array index such as `[0]` ends it.
pub const SOURCE_COLUMN: &str = r"col:(?:\[[A-Z_][A-Z0-9_]*\]|[^\s()|,\[\]])+";

/// A field path inside a source column.
pub fn field_column_pattern() -> String {
    format!(r"field\({SOURCE_COLUMN}, [A-Za-z0-9_.]+\)")
}

/// A column meaning: a field path or a source column.
pub fn column_meaning_pattern() -> String {
    format!("(?:{}|{SOURCE_COLUMN})", field_column_pattern())
}

fn column_meaning_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&column_meaning_pattern()).expect("valid regex"))
}

/// Every column meaning (`col:...` or `field(col:..., ...)`) a meaning or filter text reads.
pub fn meaning_columns(text: &str) -> Vec<String> {
    column_meaning_re()
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

fn is_field_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parse_field_meaning(s: &str) -> Option<(&str, &str)> {
    let inner = s.strip_prefix("field(")?.strip_suffix(')')?;
    let (col, path) = inner.split_once(", ")?;
    if !col.starts_with("col:") || col.len() <= 4 {
        return None;
    }
    if path.is_empty()
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return None;
    }
    Some((col, path))
}

// --------------------------------------------------------------------- results

/// How a grain is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrainStatus {
    /// Read from the query.
    Derived,
    /// Stated by somebody (the caller, a config, an assertion, Malloy or docs); see `origin`.
    Declared,
    Unknown,
}

impl GrainStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GrainStatus::Derived => "derived",
            GrainStatus::Declared => "declared",
            GrainStatus::Unknown => "unknown",
        }
    }
}

/// The output columns that identify one row.
///
/// `keys` are output column names, sorted case-insensitively. An empty `keys` with a known
/// status means the table has a single row. A declared grain carries its `origin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grain {
    pub keys: Vec<String>,
    pub status: GrainStatus,
    pub reason: Option<String>,
    /// What states a declared grain, in words (`declared uniqueKey in the config of orders`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

impl Default for Grain {
    fn default() -> Self {
        Grain::unknown("unknown")
    }
}

impl Grain {
    /// What one row is, in words (`customer_id, day`, `single row`), when known.
    pub fn in_words(&self) -> Option<String> {
        self.known().then(|| {
            if self.keys.is_empty() {
                "single row".to_string()
            } else {
                self.keys.join(", ")
            }
        })
    }

    pub fn unknown(reason: impl Into<String>) -> Self {
        Grain {
            keys: Vec::new(),
            status: GrainStatus::Unknown,
            reason: Some(reason.into()),
            origin: None,
        }
    }

    pub fn derived(keys: Vec<String>) -> Self {
        Grain {
            keys: sorted_keys(&keys),
            status: GrainStatus::Derived,
            reason: None,
            origin: None,
        }
    }

    pub fn declared(keys: Vec<String>, origin: impl Into<String>) -> Self {
        Grain {
            keys: sorted_keys(&keys),
            status: GrainStatus::Declared,
            reason: None,
            origin: Some(origin.into()),
        }
    }

    pub fn known(&self) -> bool {
        matches!(self.status, GrainStatus::Derived | GrainStatus::Declared)
    }

    pub fn to_json(&self) -> Value {
        let mut v =
            json!({"keys": self.keys, "status": self.status.as_str(), "reason": self.reason});
        if let Some(origin) = &self.origin {
            v["origin"] = json!(origin);
        }
        v
    }
}

/// What one output column contains, independent of its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeMeaning {
    pub column: String,
    pub meaning: Option<String>,
    /// `known` or `unknown`.
    pub status: String,
    pub reason: Option<String>,
    pub sources: Vec<String>,
    pub transform: Option<String>,
    /// The meaning can be compared for equality but never for similarity.
    pub equality_only: bool,
}

impl AttributeMeaning {
    /// The meaning, when it is known.
    pub fn known_meaning(&self) -> Option<&str> {
        self.meaning.as_deref().filter(|_| self.status == "known")
    }

    pub fn unknown(column: impl Into<String>, reason: impl Into<String>) -> Self {
        AttributeMeaning {
            column: column.into(),
            meaning: None,
            status: "unknown".into(),
            reason: Some(reason.into()),
            sources: Vec::new(),
            transform: None,
            equality_only: false,
        }
    }

    pub fn known(column: impl Into<String>, meaning: impl Into<String>) -> Self {
        let meaning = meaning.into();
        AttributeMeaning {
            column: column.into(),
            equality_only: is_equality_only(&meaning),
            meaning: Some(meaning),
            status: "known".into(),
            reason: None,
            sources: Vec::new(),
            transform: None,
        }
    }

    pub fn is_known(&self) -> bool {
        self.status == "known" && self.meaning.is_some()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "column": self.column,
            "meaning": self.meaning,
            "status": self.status,
            "reason": self.reason,
            "sources": self.sources,
            "transform": self.transform,
            "equality_only": self.equality_only,
        })
    }
}

fn is_equality_only(meaning: &str) -> bool {
    ["expr:", "window:", "union(", "field("]
        .iter()
        .any(|p| meaning.starts_with(p))
}

/// The normalized filter conjuncts that limit which rows a table holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowScope {
    pub filters: Vec<String>,
    pub comparable: bool,
    pub reason: Option<String>,
}

impl Default for RowScope {
    fn default() -> Self {
        RowScope {
            filters: Vec::new(),
            comparable: true,
            reason: None,
        }
    }
}

impl RowScope {
    pub fn not_comparable(reason: impl Into<String>) -> Self {
        RowScope {
            filters: Vec::new(),
            comparable: false,
            reason: Some(reason.into()),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"filters": self.filters, "comparable": self.comparable, "reason": self.reason})
    }
}

/// Grain, attribute meanings and row scope of one table or query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableProfile {
    pub table: String,
    pub grain: Grain,
    pub attributes: Vec<AttributeMeaning>,
    pub row_scope: RowScope,
    pub complete: bool,
}

impl TableProfile {
    pub fn new(
        table: impl Into<String>,
        grain: Grain,
        attributes: Vec<AttributeMeaning>,
        row_scope: RowScope,
    ) -> Self {
        let complete = grain.known()
            && !attributes.is_empty()
            && attributes.iter().all(|a| a.status == "known")
            && row_scope.comparable;
        TableProfile {
            table: table.into(),
            grain,
            attributes,
            row_scope,
            complete,
        }
    }

    /// The attribute of an output column (case-insensitive).
    pub fn attribute(&self, column: &str) -> Option<&AttributeMeaning> {
        self.attributes
            .iter()
            .find(|a| a.column.eq_ignore_ascii_case(column))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "table": self.table,
            "complete": self.complete,
            "grain": self.grain.to_json(),
            "attributes": self.attributes.iter().map(AttributeMeaning::to_json).collect::<Vec<_>>(),
            "row_scope": self.row_scope.to_json(),
        })
    }
}

/// A grain somebody states for a table, with where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredGrain {
    pub columns: Vec<String>,
    pub origin: String,
}

impl DeclaredGrain {
    pub fn new(columns: Vec<String>, origin: impl Into<String>) -> Self {
        DeclaredGrain {
            columns,
            origin: origin.into(),
        }
    }

    /// A grain the caller assumes (`--assume-grain`).
    pub fn assumed(columns: Vec<String>) -> Self {
        DeclaredGrain::new(columns, "assumed by the caller (--assume-grain)")
    }
}

/// Grains declared by the caller, keyed by model or source table key.
pub type DeclaredGrains = BTreeMap<String, DeclaredGrain>;

/// Caller-assumed grains from plain column lists.
pub fn assumed_grains<I, K, C>(items: I) -> DeclaredGrains
where
    I: IntoIterator<Item = (K, C)>,
    K: Into<String>,
    C: IntoIterator,
    C::Item: Into<String>,
{
    items
        .into_iter()
        .map(|(k, cols)| {
            (
                k.into(),
                DeclaredGrain::assumed(cols.into_iter().map(Into::into).collect()),
            )
        })
        .collect()
}

// ------------------------------------------------------------------ public API

/// Profile one model of `pipeline` and only the upstream models it depends on.
pub fn profile_model(
    pipeline: &Pipeline,
    key: &str,
    declared: &DeclaredGrains,
) -> Option<TableProfile> {
    if !pipeline.models.contains_key(key) {
        return None;
    }
    let mut profiler = Profiler::new(pipeline, declared);
    Some(profiler.profile(key, None))
}

/// Profile every model of `pipeline`, keyed by model key. Never panics on odd input.
///
/// `declared` maps a model (or source table) key to the columns somebody declares unique.
pub fn profile_pipeline(
    pipeline: &Pipeline,
    declared: &DeclaredGrains,
) -> BTreeMap<String, TableProfile> {
    let mut keys: Vec<String> = Vec::with_capacity(pipeline.models.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(pipeline.models.len());
    for key in pipeline
        .topological_order()
        .iter()
        .filter(|k| pipeline.models.contains_key(*k))
        .chain(pipeline.models.keys())
    {
        if seen.insert(key.as_str()) {
            keys.push(key.clone());
        }
    }
    let workers = kumosql_core::parallel::worker_count(keys.len(), 32);
    if workers <= 1 {
        let mut profiler = Profiler::new(pipeline, declared);
        return keys
            .into_iter()
            .map(|key| {
                let profile = profiler.profile(&key, None);
                (key, profile)
            })
            .collect();
    }
    // Ensure lazy analysis cache is initialized before spawning workers.
    let _ = pipeline.topological_order();
    let chunk_size = keys.len().div_ceil(workers);
    let chunks: Vec<&[String]> = keys.chunks(chunk_size).collect();
    let results = kumosql_core::parallel::par_map_ordered(&chunks, 1, |chunk| {
        let mut profiler = Profiler::new(pipeline, declared);
        chunk
            .iter()
            .map(|key| (key.clone(), profiler.profile(key, None)))
            .collect::<Vec<_>>()
    });
    results.into_iter().flatten().collect()
}

/// Profile a query that is not in the pipeline, against the pipeline's tables.
///
/// Tables the query reads resolve to pipeline models and sources, so its profile is comparable
/// with theirs.
pub fn profile_query(pipeline: &Pipeline, sql: &str, declared: &DeclaredGrains) -> TableProfile {
    let mut key = QUERY_KEY.to_string();
    while pipeline.models.contains_key(&key) {
        key.push('_');
    }
    let scratch = scratch_pipeline(pipeline, sql, &key);
    let mut profiler = Profiler::new(&scratch, declared);
    profiler.profile(&key, Some("<query>"))
}

/// Profile a single SQL query (or DDL + query script) with an optional [`SchemaFile`] and
/// optional [`DeclaredGrains`], without requiring a [`Pipeline`].
pub fn profile_sql(
    sql: &str,
    schema: Option<&SchemaFile>,
    declared_grains: Option<&DeclaredGrains>,
) -> TableProfile {
    let pipeline = Pipeline::from_sql_with_schema(sql, schema);
    let empty = DeclaredGrains::new();
    let declared = declared_grains.unwrap_or(&empty);
    if pipeline.models.len() == 1 {
        let key = pipeline.models.keys().next().expect("one model").clone();
        let label = (key == "query").then_some("<query>");
        let mut profiler = Profiler::new(&pipeline, declared);
        return profiler.profile(&key, label);
    }
    if pipeline.models.contains_key("query") {
        let mut profiler = Profiler::new(&pipeline, declared);
        return profiler.profile("query", Some("<query>"));
    }
    if let Some(last_key) = pipeline
        .topological_order()
        .iter()
        .rev()
        .find(|k| pipeline.models.contains_key(*k))
    {
        let mut profiler = Profiler::new(&pipeline, declared);
        return profiler.profile(last_key, None);
    }
    profile_query(&pipeline, sql, declared)
}

/// A pipeline with the models `sql` reads (directly or not) and `sql` itself as model `key`.
pub(crate) fn scratch_pipeline(pipeline: &Pipeline, sql: &str, key: &str) -> Pipeline {
    let models = upstream_models(pipeline, sql);
    let mut scratch = Pipeline::new(
        models.into_values(),
        pipeline.sources.values().cloned(),
        pipeline.source_schema.clone(),
    );
    scratch.sources = pipeline.sources.clone();
    scratch.default_project = pipeline.default_project.clone();
    scratch.default_dataset = pipeline.default_dataset.clone();
    scratch.source_unique_keys = pipeline.source_unique_keys.clone();
    scratch.limits = pipeline.limits;
    let model = Model::new(Target::new("", "", key), ModelKind::Table, sql);
    scratch.models.insert(key.to_string(), model);
    scratch.invalidate();
    scratch
}

/// The models `sql` reads, directly or not; every model when that cannot be told.
fn upstream_models(pipeline: &Pipeline, sql: &str) -> BTreeMap<String, Model> {
    let Ok(statements) = kumosql_sql::parse_statements(sql) else {
        return pipeline.models.clone();
    };
    let mut stack: Vec<String> = Vec::new();
    for statement in &statements {
        for table in statement.referenced_tables() {
            if let Some(resolved) = pipeline.resolve(&table.dotted()) {
                if pipeline.models.contains_key(&resolved) {
                    stack.push(resolved);
                }
            }
        }
    }
    let upstream = pipeline.upstream();
    let mut keep: BTreeSet<String> = BTreeSet::new();
    while let Some(key) = stack.pop() {
        if keep.insert(key.clone()) {
            stack.extend(upstream.get(&key).into_iter().flatten().cloned());
        }
    }
    pipeline
        .models
        .iter()
        .filter(|(k, _)| keep.contains(*k))
        .map(|(k, m)| (k.clone(), m.clone()))
        .collect()
}

// ------------------------------------------------------------------- internals

type Unresolved = String;
type R<T> = Result<T, Unresolved>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SrcKind {
    Model,
    Table,
    Query,
    Opaque,
}

#[derive(Debug, Clone, Copy)]
enum QRef<'a> {
    Query(&'a Query),
    Set(&'a SetExpr),
}

enum Body<'a> {
    Select(&'a Select),
    SetOp(&'a SetExpr),
    Unsupported,
}

/// A chain of CTE scopes: each WITH sees all of its own CTEs and its parents'.
#[derive(Debug, Default)]
struct Scope<'a> {
    ctes: Vec<(String, &'a Query)>,
    parent: Option<Rc<Scope<'a>>>,
}

fn lookup_cte<'a>(env: &Rc<Scope<'a>>, name: &str) -> Option<(&'a Query, Rc<Scope<'a>>)> {
    let mut current = Some(env.clone());
    while let Some(scope) = current {
        if let Some((_, q)) = scope.ctes.iter().find(|(n, _)| n == name) {
            return Some((q, scope.clone()));
        }
        current = scope.parent.clone();
    }
    None
}

fn extend_env<'a>(query: &'a Query, env: &Rc<Scope<'a>>) -> Rc<Scope<'a>> {
    match &query.with {
        Some(with) if !with.ctes.is_empty() => Rc::new(Scope {
            ctes: with
                .ctes
                .iter()
                .map(|c| (c.name.value.to_lowercase(), c.query.as_ref()))
                .collect(),
            parent: Some(env.clone()),
        }),
        _ => env.clone(),
    }
}

fn unwrap<'a>(q: QRef<'a>, env: &Rc<Scope<'a>>) -> (Body<'a>, Rc<Scope<'a>>, bool) {
    let mut env = env.clone();
    let mut limited = false;
    let mut current = q;
    loop {
        match current {
            QRef::Query(query) => {
                if !query.pipes.is_empty() {
                    return (Body::Unsupported, env, limited);
                }
                env = extend_env(query, &env);
                limited |= query.limit.is_some();
                current = QRef::Set(&query.body);
            }
            QRef::Set(SetExpr::Query(inner)) => current = QRef::Query(inner),
            QRef::Set(SetExpr::Select(s)) => return (Body::Select(s), env, limited),
            QRef::Set(op @ SetExpr::SetOperation { .. }) => return (Body::SetOp(op), env, limited),
            QRef::Set(SetExpr::From(_)) => return (Body::Unsupported, env, limited),
        }
    }
}

fn branches(op: &SetExpr) -> Vec<QRef<'_>> {
    match op {
        SetExpr::SetOperation { left, right, .. } => {
            let mut out = branches_of(left);
            out.extend(branches_of(right));
            out
        }
        other => vec![QRef::Set(other)],
    }
}

fn branches_of(e: &SetExpr) -> Vec<QRef<'_>> {
    match e {
        SetExpr::SetOperation { .. } => branches(e),
        other => vec![QRef::Set(other)],
    }
}

fn is_by_name(op: &SetExpr) -> bool {
    matches!(
        op,
        SetExpr::SetOperation {
            corresponding: Some(_),
            ..
        }
    )
}

/// The output names of a by-name set operation whose operands write `left` and `right`, as
/// BigQuery lines them up. `by_name_set_operation` for one BigQuery rejects (or that has an
/// unnamed or repeated column), `unexpanded_star` when an operand's names are not all known.
fn by_name_columns(op: &SetExpr, left: &[String], right: &[String]) -> R<Vec<String>> {
    let refused = || "by_name_set_operation".to_string();
    let SetExpr::SetOperation {
        mode,
        corresponding: Some(matching),
        ..
    } = op
    else {
        return Err(refused());
    };
    // Without a mode, `BY NAME` and `STRICT CORRESPONDING` need the same columns on both sides,
    // and a plain `CORRESPONDING` keeps the common ones, as `INNER ... BY NAME` does.
    let (listed, mode) = match matching {
        Corresponding::ByName(on) => (on, *mode),
        Corresponding::Corresponding { strict: true, by } => {
            if mode.is_some() {
                return Err(refused());
            }
            (by, None)
        }
        Corresponding::Corresponding { strict: false, by } => {
            (by, Some(mode.unwrap_or(SetOpMode::Inner)))
        }
    };
    let lower = |names: &[String]| -> R<HashSet<String>> {
        if names.iter().any(|n| n == "*") {
            return Err("unexpanded_star".into());
        }
        let mut seen = HashSet::new();
        for name in names {
            if name.is_empty() || !seen.insert(name.to_lowercase()) {
                return Err(refused());
            }
        }
        Ok(seen)
    };
    let in_left = lower(left)?;
    let in_right = lower(right)?;
    let names: Vec<String> = if listed.is_empty() {
        match mode {
            None if in_left == in_right => left.to_vec(),
            None => return Err(refused()),
            Some(SetOpMode::Inner) => left
                .iter()
                .filter(|n| in_right.contains(&n.to_lowercase()))
                .cloned()
                .collect(),
            Some(SetOpMode::Left) if !in_left.is_disjoint(&in_right) => left.to_vec(),
            Some(SetOpMode::Left) => return Err(refused()),
            Some(SetOpMode::Full) => left
                .iter()
                .chain(
                    right
                        .iter()
                        .filter(|n| !in_left.contains(&n.to_lowercase())),
                )
                .cloned()
                .collect(),
        }
    } else {
        let mut out = Vec::new();
        for column in listed {
            let name = column.value.to_lowercase();
            let (l, r) = (in_left.contains(&name), in_right.contains(&name));
            let present = match mode {
                Some(SetOpMode::Full) => l || r,
                Some(SetOpMode::Left) => l,
                Some(SetOpMode::Inner) | None => l && r,
            };
            if !present {
                return Err(refused());
            }
            // the spelling of the first operand that has the column
            let written = left.iter().chain(right).find(|n| n.to_lowercase() == name);
            out.push(written.unwrap_or(&column.value).clone());
        }
        lower(&out)?;
        out
    };
    if names.is_empty() {
        return Err(refused());
    }
    Ok(names)
}

/// The item `#n` names: the one a positional set operation reads by its position, since it has no
/// name.
fn unnamed_item<'a>(ctx: &Ctx<'a>, name: &str) -> Option<&'a Expr> {
    let position: usize = name.strip_prefix('#')?.parse().ok()?;
    match ctx.projs.get(position)? {
        (_, Proj::Expr(expr)) => Some(*expr),
        _ => None,
    }
}

fn is_distinct_set(op: &SetExpr) -> bool {
    matches!(op, SetExpr::SetOperation { quantifier, .. } if *quantifier != SetQuantifier::All)
}

#[derive(Debug, Clone)]
struct Src<'a> {
    alias: String,
    kind: SrcKind,
    label: String,
    key: String,
    query: Option<&'a Query>,
    env: Option<Rc<Scope<'a>>>,
    names: Option<Vec<String>>,
    sampled: bool,
}

#[derive(Debug, Clone, Copy)]
enum JoinRef<'a> {
    Comma,
    Join(&'a Join),
}

#[derive(Debug, Clone)]
enum Proj<'a> {
    Expr(&'a Expr),
    Star {
        qualifier: String,
        options: &'a WildcardOptions,
    },
}

impl Proj<'_> {
    fn is_star(&self) -> bool {
        matches!(self, Proj::Star { .. })
    }
}

struct Ctx<'a> {
    select: &'a Select,
    srcs: Vec<Src<'a>>,
    joins: Vec<Option<JoinRef<'a>>>,
    projs: Vec<(String, Proj<'a>)>,
    names: Vec<String>,
}

impl<'a> Ctx<'a> {
    fn by_alias(&self, alias: &str) -> Option<&Src<'a>> {
        self.srcs
            .iter()
            .find(|s| !s.alias.is_empty() && s.alias == alias)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CacheKey {
    Model(String),
    Body(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Guard {
    Attr(String, String),
    Grain(String),
    Scope(String),
    QueryGrain(usize),
    QueryScope(usize),
    Src(usize, String),
}

/// Per model: each output column's lower-case name to the spelling its lineage records use.
type Spellings = HashMap<String, HashMap<String, String>>;

/// `r` with its column spelled as the model's lineage records it. BigQuery column names are
/// case-insensitive, so a reference may spell a model column in any case.
fn respell<'r>(p: &Pipeline, spellings: &mut Spellings, r: &'r ColumnRef) -> Cow<'r, ColumnRef> {
    if p.explain_lineage().contains_key(r) {
        return Cow::Borrowed(r);
    }
    let outputs = p.output_columns_ref(&r.table);
    if outputs.is_empty() {
        return Cow::Borrowed(r);
    }
    if !spellings.contains_key(&r.table) {
        let names = outputs
            .iter()
            .map(|n| (n.to_lowercase(), n.clone()))
            .collect();
        spellings.insert(r.table.clone(), names);
    }
    match spellings[&r.table].get(&r.column.to_lowercase()) {
        Some(name) if *name != r.column => Cow::Owned(ColumnRef::with_path(
            r.table.clone(),
            name.clone(),
            r.path.clone(),
        )),
        _ => Cow::Borrowed(r),
    }
}

#[derive(Clone)]
struct TraceSummary {
    sources: Rc<Vec<String>>,
    first_unknown: Option<String>,
    has_cycle: bool,
}

pub(crate) struct Profiler<'a> {
    p: &'a Pipeline,
    declared: HashMap<String, DeclaredGrain>,
    stated: BTreeMap<String, Vec<Vec<String>>>,
    stated_folded: HashMap<String, Option<Vec<Vec<String>>>>,
    struct_cols: HashSet<String>,
    untraced_tables: HashSet<&'a str>,
    ctxs: HashMap<usize, Rc<Ctx<'a>>>,
    grains: HashMap<CacheKey, Grain>,
    scopes: HashMap<CacheKey, RowScope>,
    attrs: HashMap<(String, String), Rc<AttributeMeaning>>,
    /// The output names of each by-name set operation, by the address of its node.
    set_columns: HashMap<usize, R<Rc<Vec<String>>>>,
    /// Whether a query holds a set operation anywhere, by the address of its node.
    set_queries: HashMap<usize, bool>,
    /// The one branch a set operation is read as, by the address of its node. Metric
    /// definitions choose them; table profiles read every branch.
    chosen: HashMap<usize, usize>,
    trace_summaries: HashMap<ColumnRef, TraceSummary>,
    spellings: Spellings,
    active: HashSet<Guard>,
    stack: usize,
    /// Read `CURRENT_DATE()` and its kin as ordinary functions instead of refusing the meaning
    /// (metric definitions keep time windows; table profiles stay deterministic).
    allow_clock: bool,
}

impl<'a> Profiler<'a> {
    pub(crate) fn new(pipeline: &'a Pipeline, declared: &DeclaredGrains) -> Self {
        let declared_map: HashMap<String, DeclaredGrain> = declared
            .iter()
            .map(|(k, v)| (k.to_lowercase(), v.clone()))
            .collect();
        let mut stated = BTreeMap::new();
        let mut stated_folded: HashMap<String, Option<Vec<Vec<String>>>> = HashMap::new();
        for (table, keys) in &pipeline.source_unique_keys {
            let usable: Vec<Vec<String>> = keys
                .iter()
                .filter(|k| !k.is_empty() && k.iter().all(|c| !c.is_empty()))
                .cloned()
                .collect();
            if !usable.is_empty() && pipeline.sources.contains_key(table) {
                stated.insert(table.clone(), usable.clone());
                let folded = table.to_lowercase();
                let value = if stated_folded.contains_key(&folded) {
                    None
                } else {
                    Some(usable)
                };
                stated_folded.insert(folded, value);
            }
        }
        let mut struct_cols = HashSet::new();
        for (table, columns) in &pipeline.source_schema {
            for (name, ty) in columns {
                let upper = ty.to_ascii_uppercase();
                if upper.starts_with("STRUCT") || upper.starts_with("RECORD") {
                    struct_cols.insert(format!("col:{table}.{}", name.to_lowercase()));
                }
            }
        }
        let mut untraced_tables: HashSet<&'a str> = HashSet::new();
        for key in pipeline.job_writers.keys() {
            if pipeline.writers_untraced(key) {
                untraced_tables.insert(key.as_str());
            }
        }
        Profiler {
            p: pipeline,
            declared: declared_map,
            stated,
            stated_folded,
            struct_cols,
            untraced_tables,
            ctxs: HashMap::new(),
            grains: HashMap::new(),
            scopes: HashMap::new(),
            attrs: HashMap::new(),
            set_columns: HashMap::new(),
            set_queries: HashMap::new(),
            chosen: HashMap::new(),
            trace_summaries: HashMap::new(),
            spellings: HashMap::new(),
            active: HashSet::new(),
            stack: 0,
            allow_clock: false,
        }
    }

    // ------------------------------------------------------------- profiles

    pub(crate) fn profile(&mut self, key: &str, label: Option<&str>) -> TableProfile {
        let grain = self.model_grain(key);
        let scope = self.model_scope(key);
        let cols: Vec<String> = self.p.output_columns_ref(key).to_vec();
        let attributes: Vec<AttributeMeaning> =
            cols.iter().map(|column| self.attr(key, column)).collect();
        TableProfile::new(label.unwrap_or(key), grain, attributes, scope)
    }

    fn enter(&mut self) -> bool {
        self.stack += 1;
        self.stack <= MAX_STACK
    }

    fn leave(&mut self) {
        self.stack -= 1;
    }

    // ------------------------------------------------------------- contexts

    fn make_src(&self, factor: &'a TableFactor, env: &Rc<Scope<'a>>) -> Src<'a> {
        let alias_of = |a: &Option<Ident>| a.as_ref().map(|i| i.value.to_lowercase());
        match factor {
            TableFactor::Table {
                name,
                alias,
                sample,
                ..
            } => {
                let parts = name.parts();
                let last = parts.last().cloned().unwrap_or_default().to_lowercase();
                let alias = alias_of(alias).unwrap_or_else(|| last.clone());
                if parts.len() == 1 {
                    if let Some((query, defined_in)) = lookup_cte(env, &last) {
                        return Src {
                            alias,
                            kind: SrcKind::Query,
                            label: last,
                            key: String::new(),
                            query: Some(query),
                            env: Some(defined_in),
                            names: None,
                            sampled: sample.is_some(),
                        };
                    }
                }
                let written = parts.join(".");
                let key = self
                    .p
                    .resolve(&written)
                    .or_else(|| self.p.schema_table(&written).map(|t| t.name))
                    .unwrap_or(written);
                let kind = if self.p.models.contains_key(&key) {
                    SrcKind::Model
                } else {
                    SrcKind::Table
                };
                Src {
                    alias,
                    kind,
                    label: key.clone(),
                    key,
                    query: None,
                    env: None,
                    names: None,
                    sampled: sample.is_some(),
                }
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample,
            } => {
                let alias = alias_of(alias).unwrap_or_default();
                Src {
                    label: if alias.is_empty() {
                        "subquery".into()
                    } else {
                        alias.clone()
                    },
                    alias,
                    kind: SrcKind::Query,
                    key: String::new(),
                    query: Some(subquery),
                    env: Some(env.clone()),
                    names: None,
                    sampled: sample.is_some(),
                }
            }
            TableFactor::Unnest {
                alias, with_offset, ..
            } => {
                let mut columns: Vec<String> =
                    alias.iter().map(|a| a.value.to_lowercase()).collect();
                if !columns.is_empty() {
                    if let Some(offset) = with_offset {
                        columns.push(
                            offset
                                .as_ref()
                                .map(|o| o.value.to_lowercase())
                                .unwrap_or_else(|| "offset".into()),
                        );
                    }
                }
                Src {
                    alias: String::new(),
                    kind: SrcKind::Opaque,
                    label: "unnest".into(),
                    key: String::new(),
                    query: None,
                    env: None,
                    names: if columns.is_empty() {
                        None
                    } else {
                        Some(columns)
                    },
                    sampled: false,
                }
            }
            other => {
                let alias = other
                    .alias()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_default();
                let label = if alias.is_empty() {
                    match other {
                        TableFactor::TableFunction { .. } => "table_function",
                        TableFactor::NestedJoin { .. } => "join",
                        TableFactor::Pivot { .. } => "pivot",
                        TableFactor::Unpivot { .. } => "unpivot",
                        TableFactor::MatchRecognize { .. } => "match_recognize",
                        TableFactor::Align { .. } => "align",
                        _ => "source",
                    }
                    .to_string()
                } else {
                    alias.clone()
                };
                Src {
                    alias,
                    kind: SrcKind::Opaque,
                    label,
                    key: String::new(),
                    query: None,
                    env: None,
                    names: None,
                    sampled: false,
                }
            }
        }
    }

    fn ctx(&mut self, select: &'a Select, env: &Rc<Scope<'a>>) -> Rc<Ctx<'a>> {
        let id = sqlutil::addr(select);
        if let Some(ctx) = self.ctxs.get(&id) {
            return ctx.clone();
        }
        let mut srcs = Vec::new();
        let mut joins = Vec::new();
        for (index, item) in select.from.iter().enumerate() {
            srcs.push(self.make_src(&item.relation, env));
            joins.push(if index == 0 {
                None
            } else {
                Some(JoinRef::Comma)
            });
            for join in &item.joins {
                srcs.push(self.make_src(&join.relation, env));
                joins.push(Some(JoinRef::Join(join)));
            }
        }
        let mut projs = Vec::new();
        let mut names = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(options) => {
                    projs.push((
                        String::new(),
                        Proj::Star {
                            qualifier: String::new(),
                            options,
                        },
                    ));
                    names.push("*".to_string());
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let q = column_parts(qualifier)
                        .and_then(|p| p.last().cloned())
                        .unwrap_or_default()
                        .to_lowercase();
                    projs.push((
                        String::new(),
                        Proj::Star {
                            qualifier: q,
                            options,
                        },
                    ));
                    names.push("*".to_string());
                }
                SelectItem::Expr { expr, .. } => {
                    let name = item.output_name().unwrap_or_default();
                    projs.push((name.to_lowercase(), Proj::Expr(expr)));
                    names.push(name);
                }
            }
        }
        let ctx = Rc::new(Ctx {
            select,
            srcs,
            joins,
            projs,
            names,
        });
        self.ctxs.insert(id, ctx.clone());
        ctx
    }

    fn output_names(&mut self, q: QRef<'a>, env: &Rc<Scope<'a>>) -> Vec<String> {
        let (body, env, _) = unwrap(q, env);
        match body {
            Body::SetOp(op) => match self.set_names(op, &env) {
                Ok(names) => names.to_vec(),
                Err(reason) if reason == "unexpanded_star" => vec!["*".into()],
                // A by-name operation BigQuery rejects: the first branch's names, so that a
                // column of it still leads to the reason.
                Err(_) => match branches(op).first() {
                    Some(first) => self.output_names(*first, &env),
                    None => vec!["*".into()],
                },
            },
            Body::Select(s) => {
                let ctx = self.ctx(s, &env);
                if !ctx.names.iter().any(|n| n == "*") {
                    return ctx.names.clone();
                }
                self.expanded_names(&ctx)
                    .unwrap_or_else(|| ctx.names.clone())
            }
            Body::Unsupported => vec!["*".into()],
        }
    }

    /// The output names of a set operation or of one of its operands: a positional operation
    /// takes the left operand's, a by-name operation lines both up.
    fn set_names(&mut self, e: &'a SetExpr, env: &Rc<Scope<'a>>) -> R<Rc<Vec<String>>> {
        let SetExpr::SetOperation { left, right, .. } = e else {
            return Ok(Rc::new(self.output_names(QRef::Set(e), env)));
        };
        if !is_by_name(e) {
            return self.set_names(left, env);
        }
        let id = sqlutil::addr(e);
        if let Some(names) = self.set_columns.get(&id) {
            return names.clone();
        }
        let left = self.set_names(left, env);
        let result = left.and_then(|left| {
            let right = self.set_names(right, env)?;
            by_name_columns(e, &left, &right).map(Rc::new)
        });
        self.set_columns.insert(id, result.clone());
        result
    }

    /// Where each written branch of a set operation gets the output column `name` (lower case),
    /// in written order: the branch and its own name for the column, or `None` when the branch
    /// lacks it and a by-name operation writes `NULL` for it.
    fn set_sources(
        &mut self,
        e: &'a SetExpr,
        env: &Rc<Scope<'a>>,
        name: &str,
    ) -> R<Vec<(QRef<'a>, Option<String>)>> {
        let SetExpr::SetOperation { left, right, .. } = e else {
            return Ok(vec![(QRef::Set(e), Some(name.to_string()))]);
        };
        let names = self.set_names(e, env)?;
        let by_name = is_by_name(e);
        if !by_name && names.iter().any(|n| n == "*") {
            return Err("unexpanded_star".into());
        }
        let Some(position) = names.iter().position(|n| n.to_lowercase() == name) else {
            return Err("unknown_column".into());
        };
        if by_name {
            let mut out = Vec::new();
            for side in [left, right] {
                if self
                    .set_names(side, env)?
                    .iter()
                    .any(|n| n.to_lowercase() == name)
                {
                    out.extend(self.set_sources(side, env, name)?);
                } else {
                    out.extend(branches_of(side).into_iter().map(|b| (b, None)));
                }
            }
            return Ok(out);
        }
        let own = self.set_names(right, env)?;
        if own.iter().any(|n| n == "*") || position >= own.len() {
            return Err("unexpanded_star".into());
        }
        let mut column = own[position].to_lowercase();
        if column.is_empty() {
            column = format!("#{position}");
        }
        let mut out = self.set_sources(left, env, name)?;
        out.extend(self.set_sources(right, env, &column)?);
        Ok(out)
    }

    /// The output names of a `SELECT` with each `*` replaced by the columns it stands for, in
    /// order. `None` when a `*` covers several sources or one whose columns are not all known.
    fn expanded_names(&mut self, ctx: &Rc<Ctx<'a>>) -> Option<Vec<String>> {
        let mut out = Vec::new();
        for (index, (_, proj)) in ctx.projs.iter().enumerate() {
            let Proj::Star { qualifier, options } = proj else {
                out.push(ctx.names[index].clone());
                continue;
            };
            let src = if !qualifier.is_empty() {
                ctx.by_alias(qualifier)?.clone()
            } else if ctx.srcs.len() == 1 {
                ctx.srcs[0].clone()
            } else {
                return None;
            };
            let columns: Vec<String> = match src.kind {
                SrcKind::Model => self.p.output_columns_ref(&src.key).to_vec(),
                SrcKind::Table => self.p.schema_columns(&src.key)?.keys().cloned().collect(),
                SrcKind::Query => {
                    // a recursive CTE reads itself
                    if !self.enter() {
                        self.leave();
                        return None;
                    }
                    let env = src.env.clone().unwrap_or_default();
                    let names = self.output_names(QRef::Query(src.query?), &env);
                    self.leave();
                    names
                }
                SrcKind::Opaque => return None,
            };
            if columns.is_empty() || columns.iter().any(|c| c == "*") {
                return None;
            }
            out.extend(columns.into_iter().filter(|column| {
                !options
                    .except
                    .iter()
                    .any(|e| e.value.eq_ignore_ascii_case(column))
            }));
        }
        Some(out)
    }

    // -------------------------------------------------------------- meaning

    fn ref_meaning(&mut self, r: &ColumnRef) -> AttributeMeaning {
        if self.p.models.contains_key(&r.table) {
            let attr = self.attr(&r.table, &r.column);
            if r.path.is_empty() || !attr.is_known() {
                return attr;
            }
            let meaning = attr.meaning.clone().unwrap_or_default();
            return match self.field(&meaning, &r.path) {
                Ok(m) => AttributeMeaning::known(r.column.clone(), m),
                Err(reason) => AttributeMeaning::unknown(r.column.clone(), reason),
            };
        }
        let base = format!("col:{}.{}", r.table, r.column.to_lowercase());
        match self.field(&base, &r.path) {
            Ok(m) => AttributeMeaning::known(r.column.clone(), m),
            Err(reason) => AttributeMeaning::unknown(r.column.clone(), reason),
        }
    }

    fn trace_summary(&mut self, r: &ColumnRef) -> TraceSummary {
        fn dfs<'p>(
            p: &'p Pipeline,
            untraced_tables: &HashSet<&'p str>,
            cache: &mut HashMap<ColumnRef, TraceSummary>,
            spellings: &mut Spellings,
            r: &ColumnRef,
            visiting: &mut HashSet<ColumnRef>,
        ) -> TraceSummary {
            let r = &*respell(p, spellings, r);
            if let Some(hit) = cache.get(r) {
                return hit.clone();
            }
            if !visiting.insert(r.clone()) {
                return TraceSummary {
                    sources: Rc::new(Vec::new()),
                    first_unknown: None,
                    has_cycle: true,
                };
            }
            let a = p.analysis();
            let (record, hop) = crate::pipeline::one_hop_cow(&a.records, r);
            let summary = match record {
                None => {
                    let mut reason = a.untraced_reason(r, &p.models);
                    if reason.is_none()
                        && !p.models.contains_key(&r.table)
                        && crate::view_definitions::is_opaque_view(p, &r.table)
                    {
                        reason = Some("opaque_view".to_string());
                    }
                    match reason {
                        Some(reason) => TraceSummary {
                            sources: Rc::new(Vec::new()),
                            first_unknown: Some(reason),
                            has_cycle: false,
                        },
                        None => TraceSummary {
                            sources: Rc::new(vec![r.to_string()]),
                            first_unknown: None,
                            has_cycle: false,
                        },
                    }
                }
                Some(record) => {
                    let mut first_unknown: Option<String> = None;
                    if record.status == LineageStatus::Unknown {
                        first_unknown =
                            Some(record.reason.clone().unwrap_or_else(|| "unknown".into()));
                    } else if untraced_tables.contains(r.table.as_str()) {
                        first_unknown = Some("job_writer_untraced".into());
                    } else if a.body_columns.contains(&record.column) {
                        first_unknown = Some("udf_reads_tables".into());
                    }
                    let mut has_cycle = false;
                    if hop.len() == 1 {
                        let dep = hop.iter().next().expect("one");
                        let child = dfs(p, untraced_tables, cache, spellings, dep, visiting);
                        has_cycle |= child.has_cycle;
                        if let Some(u) = child.first_unknown {
                            first_unknown = Some(match first_unknown {
                                Some(prev) => prev.min(u),
                                None => u,
                            });
                        }
                        visiting.remove(r);
                        let out = TraceSummary {
                            sources: child.sources,
                            first_unknown,
                            has_cycle,
                        };
                        if !has_cycle {
                            cache.insert(r.clone(), out.clone());
                        }
                        return out;
                    }
                    let mut merged: BTreeSet<String> = BTreeSet::new();
                    for dep in hop.iter() {
                        let child = dfs(p, untraced_tables, cache, spellings, dep, visiting);
                        has_cycle |= child.has_cycle;
                        if let Some(u) = child.first_unknown {
                            first_unknown = Some(match first_unknown {
                                Some(prev) => prev.min(u),
                                None => u,
                            });
                        }
                        for s in child.sources.iter() {
                            merged.insert(s.clone());
                        }
                    }
                    TraceSummary {
                        sources: Rc::new(merged.into_iter().collect()),
                        first_unknown,
                        has_cycle,
                    }
                }
            };
            visiting.remove(r);
            if !summary.has_cycle {
                cache.insert(r.clone(), summary.clone());
            }
            summary
        }

        let mut visiting = HashSet::new();
        let mut summary = dfs(
            self.p,
            &self.untraced_tables,
            &mut self.trace_summaries,
            &mut self.spellings,
            r,
            &mut visiting,
        );
        if summary.has_cycle {
            let full = self.p.trace_column(r);
            let sources: Vec<String> = full
                .sources
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let first_unknown = full.unknown.iter().map(|(_, reason)| reason.clone()).min();
            summary = TraceSummary {
                sources: Rc::new(sources),
                first_unknown,
                has_cycle: false,
            };
            self.trace_summaries.insert(r.clone(), summary.clone());
        }
        summary
    }

    fn attr_rc(&mut self, key: &str, column: &str) -> Rc<AttributeMeaning> {
        let lower_col = if column.bytes().any(|b| b.is_ascii_uppercase()) || !column.is_ascii() {
            column.to_lowercase()
        } else {
            column.to_string()
        };
        let cache_key = (key.to_string(), lower_col);
        if let Some(a) = self.attrs.get(&cache_key) {
            return Rc::clone(a);
        }
        let guard = Guard::Attr(cache_key.0.clone(), cache_key.1.clone());
        if self.active.contains(&guard) {
            return Rc::new(AttributeMeaning::unknown(column, "cycle"));
        }
        if !self.enter() {
            self.leave();
            return Rc::new(AttributeMeaning::unknown(column, "too_deep"));
        }
        self.active.insert(guard.clone());
        let result = Rc::new(self.compute_attr(key, column));
        self.active.remove(&guard);
        self.leave();
        self.attrs.insert(cache_key, Rc::clone(&result));
        result
    }

    fn attr(&mut self, key: &str, column: &str) -> AttributeMeaning {
        (*self.attr_rc(key, column)).clone()
    }

    fn compute_attr(&mut self, key: &str, column: &str) -> AttributeMeaning {
        if column == "*" {
            return AttributeMeaning::unknown(column, "unexpanded_star");
        }
        let asked = ColumnRef::new(key, column);
        let r = respell(self.p, &mut self.spellings, &asked);
        let column = r.column.as_str();
        if self.p.analysis().ends_at(key, column) {
            let mut a =
                AttributeMeaning::known(column, format!("col:{key}.{}", column.to_lowercase()));
            a.sources = vec![r.to_string()];
            a.transform = Some(Transform::Passthrough.as_str().to_string());
            return a;
        }
        let (transform_enum, is_unknown, record_reason, single_copy_source) = {
            let Some(record) = self.p.explain_lineage().get(&r) else {
                let reason = self
                    .p
                    .untraced_reason(&r)
                    .unwrap_or_else(|| "unknown_column".into());
                return AttributeMeaning::unknown(column, reason);
            };
            let single = if matches!(record.transform, Transform::Passthrough | Transform::Rename)
                && record.sources.len() == 1
            {
                record.sources.iter().next().cloned()
            } else {
                None
            };
            (
                record.transform,
                record.status == LineageStatus::Unknown,
                if record.status == LineageStatus::Unknown {
                    Some(record.reason.clone().unwrap_or_else(|| "unknown".into()))
                } else {
                    None
                },
                single,
            )
        };
        let transform = Some(transform_enum.as_str().to_string());
        if is_unknown {
            let mut a = AttributeMeaning::unknown(
                column,
                record_reason.unwrap_or_else(|| "unknown".into()),
            );
            a.transform = transform;
            return a;
        }
        let trace = self.trace_summary(&r);
        if let Some(reason) = trace.first_unknown {
            let mut a = AttributeMeaning::unknown(column, reason);
            a.transform = transform;
            return a;
        }
        let sources: Vec<String> = (*trace.sources).clone();
        let mut meaning: Option<String> = None;
        let mut problem: Option<String> = None;
        // A set operation inside the query can give a column with one source column other
        // branches without one (`NULL`, a constant), which only reading the query shows.
        if single_copy_source.is_some() && self.has_set_operation(key) {
            match self.model_column_meaning(key, column) {
                Ok(m) if m.starts_with("union(") || !self.chosen.is_empty() => meaning = Some(m),
                Err(reason) if reason == "by_name_set_operation" => problem = Some(reason),
                _ => {}
            }
        }
        if let Some(source) = single_copy_source.filter(|_| meaning.is_none() && problem.is_none())
        {
            let upstream = self.ref_meaning(&source);
            if upstream.is_known() {
                meaning = upstream.meaning;
            } else {
                problem = upstream.reason;
            }
        }
        if meaning.is_none() && problem.is_none() {
            match self.model_column_meaning(key, column) {
                Ok(m) => meaning = Some(m),
                Err(reason) => problem = Some(reason),
            }
        }
        let Some(meaning) = meaning else {
            let mut a =
                AttributeMeaning::unknown(column, problem.unwrap_or_else(|| "unresolved".into()));
            a.sources = sources;
            a.transform = transform;
            return a;
        };
        let mut a = AttributeMeaning::known(column, meaning);
        a.sources = sources;
        a.transform = transform;
        a
    }

    fn has_set_operation(&mut self, key: &str) -> bool {
        struct Finder(bool);
        impl Visitor for Finder {
            fn visit_query(&mut self, query: &Query) {
                self.0 |= matches!(query.body, SetExpr::SetOperation { .. });
            }
        }
        let Some(query) = self.p.model_query(key) else {
            return false;
        };
        *self
            .set_queries
            .entry(sqlutil::addr(query))
            .or_insert_with(|| {
                let mut finder = Finder(false);
                walk_query(query, &mut finder);
                finder.0
            })
    }

    fn model_column_meaning(&mut self, key: &str, column: &str) -> R<String> {
        let Some(query) = self.p.model_query(key) else {
            return Err("unparsed".into());
        };
        let env = Rc::new(Scope::default());
        self.query_out(QRef::Query(query), &env, &column.to_lowercase())
    }

    fn query_out(&mut self, q: QRef<'a>, env: &Rc<Scope<'a>>, name: &str) -> R<String> {
        if !self.enter() {
            self.leave();
            return Err("too_deep".into());
        }
        let result = self.query_out_inner(q, env, name);
        self.leave();
        result
    }

    fn query_out_inner(&mut self, q: QRef<'a>, env: &Rc<Scope<'a>>, name: &str) -> R<String> {
        let (body, env, _) = unwrap(q, env);
        match body {
            Body::Select(s) => {
                let ctx = self.ctx(s, &env);
                self.select_out(&ctx, name)
            }
            Body::SetOp(op) => {
                let mut found: BTreeSet<String> = BTreeSet::new();
                let mut parts = self.set_sources(op, &env, name)?;
                if let Some(&branch) = self.chosen.get(&sqlutil::addr(op)) {
                    parts = parts.into_iter().nth(branch).into_iter().collect();
                }
                for (branch, column) in parts {
                    found.insert(match column {
                        Some(column) => self.query_out(branch, &env, &column)?,
                        None => PADDED_NULL.to_string(),
                    });
                }
                if found.len() == 1 {
                    return Ok(found.into_iter().next().expect("one"));
                }
                Ok(format!(
                    "union({})",
                    found.into_iter().collect::<Vec<_>>().join("|")
                ))
            }
            Body::Unsupported => Err("unsupported_query".into()),
        }
    }

    fn select_out(&mut self, ctx: &Rc<Ctx<'a>>, name: &str) -> R<String> {
        if let Some(expr) = unnamed_item(ctx, name) {
            return self.render_meaning(expr, ctx, 0);
        }
        for (outname, proj) in &ctx.projs {
            if outname == name {
                if let Proj::Expr(expr) = proj {
                    return self.render_meaning(expr, ctx, 0);
                }
            }
        }
        for (_, proj) in &ctx.projs {
            let Proj::Star { qualifier, options } = proj else {
                continue;
            };
            if options
                .except
                .iter()
                .any(|c| c.value.eq_ignore_ascii_case(name))
            {
                continue;
            }
            if let Some(r) = options.replace.iter().find(|r| {
                r.alias
                    .as_ref()
                    .is_some_and(|a| a.value.eq_ignore_ascii_case(name))
            }) {
                return self.render_meaning(&r.expr, ctx, 0);
            }
            if !qualifier.is_empty() {
                let Some(src) = ctx.by_alias(qualifier).cloned() else {
                    return Err("unknown_qualifier".into());
                };
                return self.src_col(&src, name);
            }
            if ctx.srcs.len() == 1 {
                let src = ctx.srcs[0].clone();
                return self.src_col(&src, name);
            }
            return self.locate(ctx, name);
        }
        Err("unknown_column".into())
    }

    fn src_has(&mut self, src: &Src<'a>, name: &str) -> Option<bool> {
        match src.kind {
            SrcKind::Model => {
                let outs = self.p.output_columns_ref(&src.key);
                if !outs.is_empty() && !outs.iter().any(|o| o == "*") {
                    return Some(outs.iter().any(|o| o.eq_ignore_ascii_case(name)));
                }
                None
            }
            SrcKind::Table => {
                let schema = self.p.schema_columns(&src.key)?;
                if schema.is_empty() {
                    return None;
                }
                Some(schema.keys().any(|c| c.eq_ignore_ascii_case(name)))
            }
            SrcKind::Query => {
                let query = src.query?;
                let env = src.env.clone().unwrap_or_default();
                let names = self.output_names(QRef::Query(query), &env);
                if names.iter().any(|n| n == "*") {
                    return None;
                }
                Some(names.iter().any(|n| n.eq_ignore_ascii_case(name)))
            }
            SrcKind::Opaque => src.names.as_ref().map(|n| n.iter().any(|x| x == name)),
        }
    }

    /// The meaning of an unqualified column in a query with several sources.
    fn locate(&mut self, ctx: &Rc<Ctx<'a>>, name: &str) -> R<String> {
        let src = self.locate_src(ctx, name)?;
        self.src_col(&src, name)
    }

    /// The one source an unqualified column belongs to.
    fn locate_src(&mut self, ctx: &Rc<Ctx<'a>>, name: &str) -> R<Src<'a>> {
        let mut having = Vec::new();
        let mut unsure = Vec::new();
        for src in &ctx.srcs {
            match self.src_has(src, name) {
                Some(true) => having.push(src.clone()),
                None => unsure.push(src.clone()),
                Some(false) => {}
            }
        }
        if having.len() == 1 && unsure.is_empty() {
            return Ok(having.remove(0));
        }
        if having.is_empty() && unsure.len() == 1 {
            return Ok(unsure.remove(0));
        }
        Err("ambiguous_column".into())
    }

    fn src_col(&mut self, src: &Src<'a>, name: &str) -> R<String> {
        match src.kind {
            SrcKind::Model => {
                let attr = self.attr(&src.key, name);
                if !attr.is_known() {
                    return Err(attr.reason.unwrap_or_else(|| "unknown".into()));
                }
                Ok(attr.meaning.unwrap_or_default())
            }
            SrcKind::Table => Ok(format!("col:{}.{}", src.key, name)),
            SrcKind::Query => {
                let query = src.query.ok_or_else(|| "unsupported_source".to_string())?;
                let guard = Guard::Src(sqlutil::addr(query), name.to_string());
                if self.active.contains(&guard) {
                    return Err("recursive_cte".into());
                }
                self.active.insert(guard.clone());
                let env = src.env.clone().unwrap_or_default();
                let result = self.query_out(QRef::Query(query), &env, name);
                self.active.remove(&guard);
                result
            }
            SrcKind::Opaque => {
                if src
                    .names
                    .as_ref()
                    .is_some_and(|n| n.iter().any(|x| x == name))
                {
                    Err("unnest_element".into())
                } else {
                    Err("unsupported_source".into())
                }
            }
        }
    }

    fn col_meaning(
        &mut self,
        col: &Expr,
        ctx: &Rc<Ctx<'a>>,
        allow_alias: bool,
        depth: usize,
    ) -> R<String> {
        if depth > MAX_DEPTH {
            return Err("too_deep".into());
        }
        let parts = column_parts(col).ok_or_else(|| "unsupported_expression".to_string())?;
        self.col_meaning_parts(&parts, ctx, allow_alias, depth)
    }

    fn col_meaning_parts(
        &mut self,
        parts: &[String],
        ctx: &Rc<Ctx<'a>>,
        allow_alias: bool,
        depth: usize,
    ) -> R<String> {
        if depth > MAX_DEPTH {
            return Err("too_deep".into());
        }
        if parts.len() > 1 {
            return self.qualified_meaning(parts, ctx, allow_alias, depth);
        }
        let name = parts[0].to_lowercase();
        if allow_alias {
            for (outname, proj) in &ctx.projs {
                if let Proj::Expr(expr) = proj {
                    let plain = matches!(expr.unnested(), Expr::Identifier(i) if i.value.eq_ignore_ascii_case(&name));
                    if *outname == name && !plain {
                        return self.render_meaning(expr, ctx, depth + 1);
                    }
                }
            }
        }
        if ctx.srcs.len() == 1 {
            let src = ctx.srcs[0].clone();
            return self.src_col(&src, &name);
        }
        if ctx.srcs.is_empty() {
            return Err("unknown_column".into());
        }
        self.locate(ctx, &name)
    }

    /// `alias.column`, `alias.column.field...`, `column.field...` and `dataset.table.column...`.
    fn qualified_meaning(
        &mut self,
        parts: &[String],
        ctx: &Rc<Ctx<'a>>,
        allow_alias: bool,
        depth: usize,
    ) -> R<String> {
        let names: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        let first = names[0].clone();
        if let Some(src) = ctx.by_alias(&first).cloned() {
            let base = self.src_col(&src, &names[1])?;
            return self.field(&base, &parts[2..]);
        }
        if let Some((src, used)) = by_qualified_name(&names, ctx) {
            if self.src_has(&src, &first) == Some(true) {
                return Err("ambiguous_column".into());
            }
            let base = self.src_col(&src, &names[used])?;
            return self.field(&base, &parts[used + 1..]);
        }
        if ctx.srcs.is_empty() {
            return Err("unknown_qualifier".into());
        }
        if ctx
            .srcs
            .iter()
            .any(|s| s.names.as_ref().is_some_and(|n| n.contains(&first)))
        {
            return Err("unnest_element".into());
        }
        let base = self.col_meaning(&Expr::ident(&first), ctx, allow_alias, depth + 1)?;
        self.field(&base, &parts[1..])
    }

    /// `field(<base column>, a.b.c)`: the value at a path of field names inside one source
    /// column. Field names keep their case (a JSON field name is case-sensitive) unless the
    /// source schema says the column is a STRUCT.
    fn field(&self, base: &str, path: &[String]) -> R<String> {
        if path.is_empty() {
            return Ok(base.to_string());
        }
        if !path.iter().all(|n| is_field_name(n)) {
            return Err("nested_field".into());
        }
        let (column, head) = match parse_field_meaning(base) {
            Some((col, p)) => (col, Some(p)),
            None => (base, None),
        };
        if !column.starts_with("col:") {
            return Err("nested_field".into());
        }
        let mut names: Vec<String> = Vec::with_capacity(path.len() + usize::from(head.is_some()));
        if let Some(h) = head {
            names.push(h.to_string());
        }
        names.extend(path.iter().cloned());
        if self.is_struct(column) {
            for n in &mut names {
                *n = n.to_lowercase();
            }
        }
        Ok(format!("field({column}, {})", names.join(".")))
    }

    fn is_struct(&self, column: &str) -> bool {
        if self.struct_cols.is_empty() {
            return false;
        }
        if column.bytes().any(|b| b.is_ascii_uppercase()) || !column.is_ascii() {
            // Preserve exact table-case prefix matching when table name has uppercase chars
            if let Some(dot) = column.rfind('.') {
                let mut key = String::with_capacity(column.len());
                key.push_str(&column[..=dot]);
                key.push_str(&column[dot + 1..].to_lowercase());
                return self.struct_cols.contains(&key);
            }
            return false;
        }
        self.struct_cols.contains(column)
    }

    /// `(kind, text)` with columns replaced by their meanings.
    fn render(
        &mut self,
        expr: &Expr,
        ctx: &Rc<Ctx<'a>>,
        allow_alias: bool,
        depth: usize,
    ) -> R<(String, String)> {
        let expr = expr.unnested();
        if matches!(expr, Expr::Literal(_)) {
            return Ok(("const".into(), expr_to_sql(expr)));
        }
        if let Some(parts) = column_parts(expr) {
            return Ok((
                "col".into(),
                self.col_meaning_parts(&parts, ctx, allow_alias, depth)?,
            ));
        }
        let allow_clock = self.allow_clock;
        fn scan_expr(e: &Expr, allow_clock: bool) -> Result<(), &'static str> {
            match e {
                Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::InSubquery { .. }
                | Expr::ArraySubquery(_)
                | Expr::LikeQuantified {
                    patterns: LikePatterns::Subquery(_),
                    ..
                } => return Err("subquery_expression"),
                Expr::Function(f) if is_nondeterministic(f, allow_clock) => {
                    return Err("non_deterministic")
                }
                Expr::Lambda { .. } => return Err("lambda_expression"),
                _ => {}
            }
            match e.visit_children_cf(&mut |child| match scan_expr(child, allow_clock) {
                Ok(()) => std::ops::ControlFlow::Continue(()),
                Err(msg) => std::ops::ControlFlow::Break(msg),
            }) {
                std::ops::ControlFlow::Continue(()) => Ok(()),
                std::ops::ControlFlow::Break(msg) => Err(msg),
            }
        }
        if let Err(reason) = scan_expr(expr, allow_clock) {
            return Err(reason.into());
        }
        let mut vars = Vars::new();
        let mut copy = expr.clone();
        let mut replaced = 0usize;
        {
            let vars_ref = &mut vars;
            let replaced_ref = &mut replaced;
            replace_columns(&mut copy, &mut |col: &Expr| -> R<Expr> {
                let meaning = self.col_meaning(col, ctx, allow_alias, depth)?;
                *replaced_ref += 1;
                Ok(meaning_node(vars_ref, &meaning))
            })?;
        }
        let mut wrapped = 0usize;
        transform_wrap(&mut copy, &mut vars, &mut wrapped);
        if wrapped > 0 {
            if let Some(text) = vars.text_of(&copy) {
                let kind = if text.starts_with("window:") {
                    "window"
                } else {
                    "agg"
                };
                return Ok((kind.into(), text.to_string()));
            }
        }
        let text = vars.canon_sql(&copy);
        let kind = if replaced > 0 || wrapped > 0 {
            "expr"
        } else {
            "const"
        };
        Ok((kind.into(), text))
    }

    fn render_meaning(&mut self, expr: &Expr, ctx: &Rc<Ctx<'a>>, depth: usize) -> R<String> {
        let (kind, text) = self.render(expr, ctx, false, depth)?;
        if matches!(kind.as_str(), "col" | "agg" | "window") {
            Ok(text)
        } else {
            Ok(format!("{kind}:{text}"))
        }
    }

    fn filter_text(&mut self, conjunct: &Expr, ctx: &Rc<Ctx<'a>>) -> R<String> {
        let (kind, text) = self.render(conjunct, ctx, true, 0)?;
        if matches!(kind.as_str(), "col" | "agg" | "window" | "expr") {
            Ok(text)
        } else {
            Ok(format!("const:{text}"))
        }
    }

    // ---------------------------------------------------------------- grain

    pub(crate) fn model_grain(&mut self, key: &str) -> Grain {
        if let Some(d) = self.declared.get(&key.to_lowercase()) {
            return Grain::declared(d.columns.clone(), d.origin.clone());
        }
        let cache_key = CacheKey::Model(key.to_string());
        if let Some(g) = self.grains.get(&cache_key) {
            return g.clone();
        }
        let guard = Guard::Grain(key.to_string());
        if self.active.contains(&guard) {
            return Grain::unknown("cycle");
        }
        if !self.enter() {
            self.leave();
            return Grain::unknown("too_deep");
        }
        self.active.insert(guard.clone());
        let mut result = match self.p.models.get(key) {
            Some(model) if model.is_query() => match self.p.model_query(key) {
                Some(query) => {
                    let env = Rc::new(Scope::default());
                    self.query_grain(QRef::Query(query), &env)
                }
                None => Grain::unknown("unparsed"),
            },
            _ => Grain::unknown("not_a_query"),
        };
        self.active.remove(&guard);
        self.leave();
        if !result.known() {
            if let Some(asserted) = self.asserted_grain(key) {
                result = asserted;
            }
        }
        self.grains.insert(cache_key, result.clone());
        result
    }

    /// The model's own `assertions: {uniqueKey}`, used only where the query does not show its
    /// grain. Each column must be an output column (or one an unexpanded `*` may give).
    fn asserted_grain(&self, key: &str) -> Option<Grain> {
        let model = self.p.models.get(key)?;
        if model.unique_keys.is_empty() {
            return None;
        }
        let written = self.p.output_columns(key);
        let outputs: HashMap<String, String> = written
            .iter()
            .filter(|n| *n != "*")
            .map(|n| (n.to_lowercase(), n.clone()))
            .collect();
        let unparsed = written.is_empty() && model.is_query() && self.p.model_query(key).is_none();
        let star = written.iter().any(|n| n == "*");
        let column = |name: &str| -> Option<String> {
            if let Some(found) = outputs.get(&name.to_lowercase()) {
                return Some(found.clone());
            }
            if unparsed || (star && self.star_may_give(key, name)) {
                return Some(name.to_string());
            }
            None
        };
        let mut usable: Vec<Vec<String>> = Vec::new();
        for columns in &model.unique_keys {
            let found: Vec<Option<String>> = columns.iter().map(|c| column(c)).collect();
            if !found.is_empty() && found.iter().all(Option::is_some) {
                let mut seen: Vec<(String, String)> = Vec::new();
                for c in found.into_iter().flatten() {
                    let lower = c.to_lowercase();
                    if let Some(entry) = seen.iter_mut().find(|(l, _)| *l == lower) {
                        entry.1 = c;
                    } else {
                        seen.push((lower, c));
                    }
                }
                usable.push(seen.into_iter().map(|(_, c)| c).collect());
            }
        }
        let best = shortest_key(&usable)?;
        Some(Grain::declared(
            best,
            format!("declared uniqueKey in the config of {}", model.name),
        ))
    }

    fn star_may_give(&self, key: &str, column: &str) -> bool {
        let Some(query) = self.p.model_query(key) else {
            return false;
        };
        let Some(select) = sqlutil::first_select(query) else {
            return false;
        };
        select.projection.iter().any(|item| match item {
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => !o
                .except
                .iter()
                .any(|c| c.value.eq_ignore_ascii_case(column)),
            _ => false,
        })
    }

    /// The key the project's declaration of a table states, for a table it does not build.
    fn stated_grain(&self, table: &str) -> Option<Grain> {
        let mut keys = self.stated.get(table).cloned();
        if keys.is_none()
            && !self.p.sources.contains_key(table)
            && !self.p.models.contains_key(table)
        {
            keys = self
                .stated_folded
                .get(&table.to_lowercase())
                .cloned()
                .flatten();
        }
        let keys = keys?;
        let schema = self.p.source_schema.get(table).filter(|s| !s.is_empty());
        let columns: Option<HashMap<String, String>> =
            schema.map(|s| s.keys().map(|c| (c.to_lowercase(), c.clone())).collect());
        let mut usable = Vec::new();
        for k in &keys {
            if let Some(cols) = &columns {
                if !k.iter().all(|c| cols.contains_key(&c.to_lowercase())) {
                    continue;
                }
            }
            let mut seen: Vec<(String, String)> = Vec::new();
            for c in k {
                let lower = c.to_lowercase();
                let spelled = columns
                    .as_ref()
                    .and_then(|cols| cols.get(&lower).cloned())
                    .unwrap_or_else(|| c.clone());
                if let Some(entry) = seen.iter_mut().find(|(l, _)| *l == lower) {
                    entry.1 = spelled;
                } else {
                    seen.push((lower, spelled));
                }
            }
            usable.push(seen.into_iter().map(|(_, c)| c).collect::<Vec<_>>());
        }
        let best = shortest_key(&usable)?;
        let short = table.rsplit('.').next().unwrap_or(table);
        Some(Grain::declared(
            best,
            format!("declared uniqueKey in the declaration of {short}"),
        ))
    }

    fn src_grain(&mut self, src: &Src<'a>) -> Grain {
        match src.kind {
            SrcKind::Model => self.model_grain(&src.key),
            SrcKind::Table => {
                if let Some(d) = self.declared.get(&src.key.to_lowercase()) {
                    return Grain::declared(d.columns.clone(), d.origin.clone());
                }
                if let Some(stated) = self.stated_grain(&src.key) {
                    return stated;
                }
                Grain::unknown(if src.key.contains('*') {
                    "wildcard_table"
                } else {
                    "source_without_grain"
                })
            }
            SrcKind::Query => match src.query {
                Some(q) => {
                    let env = src.env.clone().unwrap_or_default();
                    self.query_grain(QRef::Query(q), &env)
                }
                None => Grain::unknown("unsupported_source"),
            },
            SrcKind::Opaque => Grain::unknown("unsupported_source"),
        }
    }

    fn query_grain(&mut self, q: QRef<'a>, env: &Rc<Scope<'a>>) -> Grain {
        let (body, env, _) = unwrap(q, env);
        let id = match &body {
            Body::Select(s) => sqlutil::addr(*s),
            Body::SetOp(op) => sqlutil::addr(*op),
            Body::Unsupported => return Grain::unknown("unsupported_query"),
        };
        let cache_key = CacheKey::Body(id);
        if let Some(g) = self.grains.get(&cache_key) {
            return g.clone();
        }
        let guard = Guard::QueryGrain(id);
        if self.active.contains(&guard) {
            return Grain::unknown("recursive_cte");
        }
        if !self.enter() {
            self.leave();
            return Grain::unknown("too_deep");
        }
        self.active.insert(guard.clone());
        let result = match body {
            Body::Select(s) => {
                let ctx = self.ctx(s, &env);
                self.select_grain(&ctx)
            }
            Body::SetOp(op) => {
                if !is_distinct_set(op) {
                    Grain::unknown("union_mixed_grain")
                } else {
                    match self.set_names(op, &env) {
                        Ok(names) if names.iter().any(|n| n == "*") => {
                            Grain::unknown("unexpanded_star")
                        }
                        Ok(names) => Grain::derived(names.to_vec()),
                        Err(reason) => Grain::unknown(reason),
                    }
                }
            }
            Body::Unsupported => Grain::unknown("unsupported_query"),
        };
        self.active.remove(&guard);
        self.leave();
        self.grains.insert(cache_key, result.clone());
        result
    }

    fn select_grain(&mut self, ctx: &Rc<Ctx<'a>>) -> Grain {
        let select = ctx.select;
        if ctx
            .projs
            .iter()
            .any(|(_, p)| matches!(p, Proj::Expr(e) if is_set_returning(e)))
        {
            return Grain::unknown("set_returning_select");
        }
        let distinct = select.distinct;
        if let Some(group) = &select.group_by {
            let exprs: Vec<&Expr> = match group {
                GroupBy::All => ctx
                    .projs
                    .iter()
                    .filter_map(|(_, p)| match p {
                        Proj::Expr(e) if !has_aggregate(e) => Some(*e),
                        _ => None,
                    })
                    .collect(),
                GroupBy::Items(items) => {
                    if items.iter().any(|i| !matches!(i, GroupByItem::Expr(_))) {
                        return Grain::unknown("grouping_sets");
                    }
                    items
                        .iter()
                        .filter_map(|i| match i {
                            GroupByItem::Expr(e) => Some(e),
                            _ => None,
                        })
                        .collect()
                }
            };
            if let Some(keys) = self.map_out(&exprs, ctx, true) {
                return Grain::derived(keys);
            }
            if distinct && !ctx.names.iter().any(|n| n == "*") {
                return Grain::derived(ctx.names.clone());
            }
            return Grain::unknown("grain_not_in_output");
        }
        if ctx
            .projs
            .iter()
            .any(|(_, p)| matches!(p, Proj::Expr(e) if has_aggregate(e)))
        {
            return Grain::derived(Vec::new());
        }
        if let Some(partition) = self.qualify_partition(ctx) {
            let refs: Vec<&Expr> = partition.iter().collect();
            if let Some(keys) = self.map_out(&refs, ctx, false) {
                return Grain::derived(keys);
            }
        }
        if distinct {
            if ctx.names.iter().any(|n| n == "*") {
                return Grain::unknown("unexpanded_star");
            }
            return Grain::derived(ctx.names.clone());
        }
        self.passthrough_grain(ctx)
    }

    fn passthrough_grain(&mut self, ctx: &Rc<Ctx<'a>>) -> Grain {
        if ctx.srcs.is_empty() {
            return Grain::derived(Vec::new());
        }
        let base = ctx.srcs[0].clone();
        let base_grain = self.effective_grain(&base, ctx);
        if !base_grain.known() {
            return Grain::unknown(
                base_grain
                    .reason
                    .unwrap_or_else(|| "input_grain_unknown".into()),
            );
        }
        for index in 1..ctx.srcs.len() {
            if let Some(problem) = self.fan_out(ctx, index) {
                return Grain::unknown(problem);
            }
        }
        match self.carry_keys(&base, &base_grain.keys, ctx) {
            Some(keys) => Grain::derived(keys),
            None => Grain::unknown("grain_not_in_output"),
        }
    }

    /// A source's grain, tightened when this select keeps only its `ROW_NUMBER() = 1` rows.
    fn effective_grain(&mut self, src: &Src<'a>, ctx: &Rc<Ctx<'a>>) -> Grain {
        if src.kind == SrcKind::Query {
            if let Some(q) = src.query {
                let env = src.env.clone().unwrap_or_default();
                let (body, inner_env, _) = unwrap(QRef::Query(q), &env);
                if let Body::Select(inner) = body {
                    let inner_ctx = self.ctx(inner, &inner_env);
                    for conjunct in split_and_opt(ctx.select.where_clause.as_ref()) {
                        let Some(target) = row_one_target(conjunct) else {
                            continue;
                        };
                        let Some((qualifier, name)) = column_qualifier_and_name(target) else {
                            continue;
                        };
                        if column_parts(target).map_or(0, |p| p.len()) > 2 {
                            continue;
                        }
                        if !qualifier.is_empty() && qualifier.to_lowercase() != src.alias {
                            continue;
                        }
                        if qualifier.is_empty()
                            && ctx.srcs.len() > 1
                            && self.src_has(src, &name.to_lowercase()) != Some(true)
                        {
                            continue;
                        }
                        for (outname, proj) in &inner_ctx.projs {
                            if let Proj::Expr(expr) = proj {
                                if *outname == name.to_lowercase() {
                                    if let Some(partition) = row_number_partition(expr) {
                                        let refs: Vec<&Expr> = partition.iter().collect();
                                        if let Some(keys) = self.map_out(&refs, &inner_ctx, false) {
                                            return Grain::derived(keys);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        self.src_grain(src)
    }

    fn qualify_partition(&self, ctx: &Rc<Ctx<'a>>) -> Option<Vec<Expr>> {
        for conjunct in split_and_opt(ctx.select.qualify.as_ref()) {
            let Some(target) = row_one_target(conjunct) else {
                continue;
            };
            if let Expr::Identifier(id) = target {
                for (outname, proj) in &ctx.projs {
                    if let Proj::Expr(expr) = proj {
                        if *outname == id.value.to_lowercase() {
                            if let Some(p) = row_number_partition(expr) {
                                return Some(p);
                            }
                        }
                    }
                }
            }
            if let Some(p) = row_number_partition(target) {
                return Some(p);
            }
        }
        None
    }

    fn expr_key(&self, expr: &Expr, ctx: &Ctx<'a>) -> String {
        let single = if ctx.srcs.len() == 1 {
            Some(ctx.srcs[0].alias.clone())
        } else {
            None
        };
        let qualify = |qualifier: &str| -> String {
            if !qualifier.is_empty() {
                qualifier.to_lowercase()
            } else {
                single
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "?".into())
            }
        };
        let expr = expr.unnested();
        if let Some((q, name)) = column_qualifier_and_name(expr) {
            return format!("{}.{}", qualify(&q), name.to_lowercase());
        }
        let mut vars = Vars::new();
        let mut copy = expr.clone();
        let _ = replace_columns(&mut copy, &mut |col: &Expr| -> Result<Expr, ()> {
            let (q, name) = column_qualifier_and_name(col).unwrap_or_default();
            Ok(vars.var(format!("{}.{}", qualify(&q), name.to_lowercase())))
        });
        vars.canon_sql(&copy)
    }

    /// Output column names for each expression, or `None` when one is not selected.
    fn map_out(&self, exprs: &[&Expr], ctx: &Rc<Ctx<'a>>, group_by: bool) -> Option<Vec<String>> {
        let mut out = Vec::new();
        for expr in exprs {
            let expr = expr.unnested();
            let mut found: Option<String> = None;
            if group_by {
                if let Expr::Literal(Literal::Int(text)) = expr {
                    let position = text.parse::<usize>().ok()?.checked_sub(1)?;
                    if position < ctx.projs.len() && !ctx.projs[position].1.is_star() {
                        let name = ctx.names[position].clone();
                        if !name.is_empty() {
                            found = Some(name);
                        }
                    }
                    out.push(found?);
                    continue;
                }
            }
            if group_by {
                if let Expr::Identifier(id) = expr {
                    let name = id.value.to_lowercase();
                    for (index, (outname, proj)) in ctx.projs.iter().enumerate() {
                        if let Proj::Expr(p) = proj {
                            let plain = matches!(p.unnested(), Expr::Identifier(i) if i.value.to_lowercase() == *outname);
                            if *outname == name && !plain {
                                found = Some(ctx.names[index].clone());
                                break;
                            }
                        }
                    }
                }
            }
            if found.is_none() {
                let key = self.expr_key(expr, ctx);
                for (index, (outname, proj)) in ctx.projs.iter().enumerate() {
                    if let Proj::Expr(p) = proj {
                        if !outname.is_empty() && self.expr_key(p, ctx) == key {
                            found = Some(ctx.names[index].clone());
                            break;
                        }
                    }
                }
            }
            if found.is_none() && sqlutil::is_column(expr) {
                found = self.star_covers(expr, ctx);
            }
            out.push(found?);
        }
        Some(out)
    }

    fn star_covers(&self, column: &Expr, ctx: &Ctx<'a>) -> Option<String> {
        let (table, name_written) = column_qualifier_and_name(column)?;
        let name = name_written.to_lowercase();
        let table = table.to_lowercase();
        for (_, proj) in &ctx.projs {
            let Proj::Star { qualifier, options } = proj else {
                continue;
            };
            if !qualifier.is_empty() {
                if table != *qualifier {
                    continue;
                }
            } else if ctx.srcs.len() != 1 && ctx.by_alias(&table).is_none() {
                continue;
            }
            if options
                .except
                .iter()
                .any(|c| c.value.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            if options.replace.iter().any(|r| {
                r.alias
                    .as_ref()
                    .is_some_and(|a| a.value.eq_ignore_ascii_case(&name))
            }) {
                continue;
            }
            return Some(name_written);
        }
        None
    }

    fn carry_keys(&self, src: &Src<'a>, keys: &[String], ctx: &Ctx<'a>) -> Option<Vec<String>> {
        let mut out = Vec::new();
        for key in keys {
            let mut found: Option<String> = None;
            for (index, (_, proj)) in ctx.projs.iter().enumerate() {
                if let Proj::Expr(p) = proj {
                    let p = p.unnested();
                    if !sqlutil::is_column(p) || column_parts(p).map_or(0, |x| x.len()) > 2 {
                        continue;
                    }
                    let Some((qualifier, name)) = column_qualifier_and_name(p) else {
                        continue;
                    };
                    if name.eq_ignore_ascii_case(key) {
                        let qualifier = qualifier.to_lowercase();
                        if qualifier == src.alias || (qualifier.is_empty() && ctx.srcs.len() == 1) {
                            found = Some(ctx.names[index].clone());
                            break;
                        }
                    }
                }
            }
            if found.is_none() {
                let column = if src.alias.is_empty() {
                    Expr::ident(key)
                } else {
                    Expr::CompoundIdentifier(vec![
                        Ident::new(src.alias.clone()),
                        Ident::new(key.clone()),
                    ])
                };
                found = self.star_covers(&column, ctx);
            }
            out.push(found?);
        }
        Some(out)
    }

    fn fan_out(&mut self, ctx: &Rc<Ctx<'a>>, index: usize) -> Option<String> {
        self.fan_out_kind(ctx, index).map(|r| r.text)
    }

    /// Why the join of source `index` can multiply rows, and the join columns it pins.
    fn fan_out_kind(&mut self, ctx: &Rc<Ctx<'a>>, index: usize) -> Option<FanReason> {
        let src = ctx.srcs[index].clone();
        let label = if src.label.is_empty() {
            src.alias.clone()
        } else {
            src.label.clone()
        };
        let join = match ctx.joins[index] {
            None => {
                return Some(FanReason::new(
                    "not_a_plain_join",
                    format!("fan_out_join: {label} is not a plain join"),
                    Vec::new(),
                ))
            }
            Some(_) if src.kind == SrcKind::Opaque => {
                return Some(FanReason::new(
                    "not_a_plain_join",
                    format!("fan_out_join: {label} is not a plain join"),
                    Vec::new(),
                ))
            }
            Some(JoinRef::Comma) => {
                return Some(FanReason::new(
                    "join_can_multiply_rows",
                    format!("fan_out_join: {label} join can multiply rows"),
                    Vec::new(),
                ))
            }
            Some(JoinRef::Join(j)) => j,
        };
        if matches!(
            join.kind,
            JoinKind::Right | JoinKind::Full | JoinKind::Cross
        ) || join.natural
            || matches!(join.constraint, JoinConstraint::None)
        {
            return Some(FanReason::new(
                "join_can_multiply_rows",
                format!("fan_out_join: {label} join can multiply rows"),
                Vec::new(),
            ));
        }
        let mut pinned: BTreeSet<String> = BTreeSet::new();
        match &join.constraint {
            JoinConstraint::Using(cols) => {
                pinned.extend(cols.iter().map(|c| c.value.to_lowercase()));
            }
            JoinConstraint::On(on) => {
                for conjunct in split_and(on) {
                    let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } = conjunct
                    else {
                        continue;
                    };
                    for (mine, other) in [(left, right), (right, left)] {
                        let mine = mine.unnested();
                        let Some(parts) = column_parts(mine) else {
                            continue;
                        };
                        if parts.len() != 2
                            || src.alias.is_empty()
                            || parts[0].to_lowercase() != src.alias
                        {
                            continue;
                        }
                        let others = sqlutil::columns_of(other);
                        if others.iter().all(|c| {
                            column_parts(c)
                                .is_some_and(|p| p.len() >= 2 && p[0].to_lowercase() != src.alias)
                        }) {
                            pinned.insert(parts[1].to_lowercase());
                        }
                    }
                }
            }
            JoinConstraint::None => {}
        }
        let grain = self.effective_grain(&src, ctx);
        if !grain.known() {
            return Some(FanReason::new(
                "no_proven_unique_key",
                format!("fan_out_join: {label} has no known grain"),
                pinned.iter().cloned().collect(),
            ));
        }
        if !grain
            .keys
            .iter()
            .all(|k| pinned.contains(&k.to_lowercase()))
        {
            return Some(FanReason::new(
                "join_columns_do_not_cover_key",
                format!("fan_out_join: {label} is not joined on its grain"),
                pinned.iter().cloned().collect(),
            ));
        }
        None
    }

    // ---------------------------------------------------------------- scope

    pub(crate) fn model_scope(&mut self, key: &str) -> RowScope {
        let cache_key = CacheKey::Model(key.to_string());
        if let Some(s) = self.scopes.get(&cache_key) {
            return s.clone();
        }
        let guard = Guard::Scope(key.to_string());
        if self.active.contains(&guard) {
            return RowScope::not_comparable("cycle");
        }
        if !self.enter() {
            self.leave();
            return RowScope::not_comparable("too_deep");
        }
        self.active.insert(guard.clone());
        let result = match self.p.models.get(key) {
            Some(model) if model.is_query() => match self.p.model_query(key) {
                None => RowScope::not_comparable("unparsed"),
                Some(query) => {
                    let env = Rc::new(Scope::default());
                    let mut scope = self.query_scope(QRef::Query(query), &env);
                    if !model.masked_expressions.is_empty() && scope.comparable {
                        scope = RowScope {
                            filters: scope.filters,
                            comparable: false,
                            reason: Some("masked_expression".into()),
                        };
                    }
                    scope
                }
            },
            _ => RowScope::not_comparable("not_a_query"),
        };
        self.active.remove(&guard);
        self.leave();
        self.scopes.insert(cache_key, result.clone());
        result
    }

    fn src_scope(&mut self, src: &Src<'a>) -> RowScope {
        match src.kind {
            SrcKind::Model => self.model_scope(&src.key),
            SrcKind::Query => match src.query {
                Some(q) => {
                    let env = src.env.clone().unwrap_or_default();
                    self.query_scope(QRef::Query(q), &env)
                }
                None => RowScope::not_comparable("unsupported_source"),
            },
            SrcKind::Opaque => RowScope::not_comparable("unsupported_source"),
            SrcKind::Table => RowScope::default(),
        }
    }

    fn query_scope(&mut self, q: QRef<'a>, env: &Rc<Scope<'a>>) -> RowScope {
        let (body, env, limited) = unwrap(q, env);
        let id = match &body {
            Body::Select(s) => sqlutil::addr(*s),
            Body::SetOp(op) => sqlutil::addr(*op),
            Body::Unsupported => return RowScope::not_comparable("unsupported_query"),
        };
        let cache_key = CacheKey::Body(id);
        let mut result = if let Some(s) = self.scopes.get(&cache_key) {
            s.clone()
        } else {
            let guard = Guard::QueryScope(id);
            if self.active.contains(&guard) {
                return RowScope::not_comparable("recursive_cte");
            }
            if !self.enter() {
                self.leave();
                return RowScope::not_comparable("too_deep");
            }
            self.active.insert(guard.clone());
            let result = match body {
                Body::Select(s) => {
                    let ctx = self.ctx(s, &env);
                    self.select_scope(&ctx)
                }
                Body::SetOp(op) => self.set_scope(op, &env),
                Body::Unsupported => RowScope::not_comparable("unsupported_query"),
            };
            self.active.remove(&guard);
            self.leave();
            self.scopes.insert(cache_key, result.clone());
            result
        };
        if limited && result.comparable {
            result.comparable = false;
            result.reason = Some("limit".into());
        }
        result
    }

    fn set_scope(&mut self, op: &'a SetExpr, env: &Rc<Scope<'a>>) -> RowScope {
        let scopes: Vec<RowScope> = branches(op)
            .into_iter()
            .map(|b| self.query_scope(b, env))
            .collect();
        let comparable = scopes.iter().all(|s| s.comparable);
        let reason = scopes
            .iter()
            .find(|s| !s.comparable)
            .and_then(|s| s.reason.clone());
        let texts: BTreeSet<String> = scopes.iter().map(|s| s.filters.join(" AND ")).collect();
        let filters = if texts.len() == 1 {
            scopes[0].filters.clone()
        } else {
            vec![format!(
                "any_of({})",
                texts
                    .iter()
                    .map(|t| format!("[{t}]"))
                    .collect::<Vec<_>>()
                    .join(" | ")
            )]
        };
        RowScope {
            filters,
            comparable,
            reason,
        }
    }

    fn select_scope(&mut self, ctx: &Rc<Ctx<'a>>) -> RowScope {
        let select = ctx.select;
        let mut filters: BTreeSet<String> = BTreeSet::new();
        let mut problems: Vec<String> = Vec::new();
        for clause in [&select.where_clause, &select.having, &select.qualify] {
            for conjunct in split_and_opt(clause.as_ref()) {
                match self.filter_text(conjunct, ctx) {
                    Ok(text) => {
                        filters.insert(text);
                    }
                    Err(reason) => {
                        filters.insert(format!("opaque:{}", expr_to_sql(conjunct)));
                        problems.push(if reason == "non_deterministic" {
                            "non_deterministic_filter".into()
                        } else {
                            "opaque_filter".into()
                        });
                    }
                }
            }
        }
        for index in 0..ctx.srcs.len() {
            let src = ctx.srcs[index].clone();
            let join = ctx.joins[index];
            let left = matches!(join, Some(JoinRef::Join(j)) if j.kind == JoinKind::Left);
            if !left {
                let inherited = self.src_scope(&src);
                filters.extend(inherited.filters.iter().cloned());
                if !inherited.comparable {
                    problems.push(
                        inherited
                            .reason
                            .clone()
                            .unwrap_or_else(|| "input_not_comparable".into()),
                    );
                }
            }
            if let Some(JoinRef::Join(j)) = join {
                if !left {
                    self.join_filter(ctx, index, j, &mut filters, &mut problems);
                }
            }
        }
        if ctx.srcs.iter().any(|s| s.sampled) {
            problems.push("sampling".into());
        }
        RowScope {
            filters: filters.into_iter().collect(),
            comparable: problems.is_empty(),
            reason: problems.first().cloned(),
        }
    }

    fn join_filter(
        &mut self,
        ctx: &Rc<Ctx<'a>>,
        index: usize,
        join: &'a Join,
        filters: &mut BTreeSet<String>,
        problems: &mut Vec<String>,
    ) {
        let result: R<Option<String>> = match &join.constraint {
            JoinConstraint::On(on) => self.filter_text(on, ctx).map(|t| Some(format!("join:{t}"))),
            JoinConstraint::Using(cols) if !cols.is_empty() => {
                if index != 1 {
                    Err("ambiguous_column".into())
                } else {
                    let prior = ctx.srcs[0].clone();
                    let this = ctx.srcs[index].clone();
                    let mut parts = Vec::new();
                    let mut failed = None;
                    for ident in cols {
                        let name = ident.value.to_lowercase();
                        let left = self.src_col(&prior, &name);
                        let right = self.src_col(&this, &name);
                        match (left, right) {
                            (Ok(l), Ok(r)) => {
                                let mut vars = Vars::new();
                                let e = Expr::binary(vars.var(l), BinaryOperator::Eq, vars.var(r));
                                parts.push(vars.canon_sql(&e));
                            }
                            (Err(e), _) | (_, Err(e)) => {
                                failed = Some(e);
                                break;
                            }
                        }
                    }
                    match failed {
                        Some(e) => Err(e),
                        None => {
                            parts.sort();
                            Ok(Some(format!("join:{}", parts.join(" AND "))))
                        }
                    }
                }
            }
            _ => Ok(None),
        };
        match result {
            Ok(Some(text)) => {
                filters.insert(text);
            }
            Ok(None) => {}
            Err(_) => {
                let text = match &join.constraint {
                    JoinConstraint::On(on) => format!(
                        "JOIN {} ON {}",
                        kumosql_sql::printer::table_factor_to_sql(&join.relation),
                        expr_to_sql(on)
                    ),
                    JoinConstraint::Using(cols) => format!(
                        "JOIN {} USING ({})",
                        kumosql_sql::printer::table_factor_to_sql(&join.relation),
                        cols.iter()
                            .map(|c| c.value.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    JoinConstraint::None => format!(
                        "JOIN {}",
                        kumosql_sql::printer::table_factor_to_sql(&join.relation)
                    ),
                };
                filters.insert(format!("opaque:{text}"));
                problems.push("opaque_filter".into());
            }
        }
    }
}

/// Why a join can multiply the rows that reach it.
#[derive(Debug, Clone)]
struct FanReason {
    kind: &'static str,
    text: String,
    /// The columns of the joined side the join condition equates with the other side.
    keys: Vec<String>,
}

impl FanReason {
    fn new(kind: &'static str, text: String, keys: Vec<String>) -> Self {
        FanReason { kind, text, keys }
    }
}

fn by_qualified_name<'a>(parts: &[String], ctx: &Ctx<'a>) -> Option<(Src<'a>, usize)> {
    if parts.len() < 3 {
        return None;
    }
    let mut found = Vec::new();
    for src in &ctx.srcs {
        if !matches!(src.kind, SrcKind::Model | SrcKind::Table) || src.alias.is_empty() {
            continue;
        }
        let table: Vec<String> = src
            .key
            .to_lowercase()
            .split('.')
            .map(str::to_string)
            .collect();
        for used in [2usize, 3] {
            if parts.len() > used
                && table.len() >= used
                && table[table.len() - used..] == parts[..used]
                && Some(&src.alias) == table.last()
            {
                found.push((src.clone(), used));
            }
        }
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

fn is_nondeterministic(f: &Function, allow_clock: bool) -> bool {
    match volatility(&f.upper_name()) {
        Some(Volatility::PerRow | Volatility::User) => true,
        Some(Volatility::Clock) => !allow_clock,
        _ => false,
    }
}

fn is_set_returning(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Function(f) if f.upper_name() == "UNNEST")
}

fn is_call(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_uppercase() || bytes[i].is_ascii_digit() || bytes[i] == b'_')
    {
        i += 1;
    }
    if bytes.get(i) != Some(&b'(') {
        return false;
    }
    let mut depth = 0i32;
    for (index, ch) in text.char_indices().skip(i) {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return index + ch.len_utf8() == text.len();
        }
    }
    false
}

/// The node that stands for a column's meaning inside a larger expression: a composite `expr:`
/// meaning is parenthesised, so `SUM(margin)` over a view column reads the same as
/// `SUM(price - cost)` written out in place.
fn meaning_node(vars: &mut Vars, meaning: &str) -> Expr {
    if let Some(inner) = meaning.strip_prefix("expr:") {
        if is_call(inner) {
            return vars.var(inner);
        }
        return Expr::Nested(Box::new(vars.var(inner)));
    }
    vars.var(meaning)
}

/// `SUM(SUM(x))` is `SUM(x)` (likewise MIN, MAX and `SUM(COUNT(x))`), for a plain inner
/// aggregate written in an upstream model.
fn collapse_nested(f: &Function, vars: &Vars) -> Option<String> {
    if f.distinct || f.args.len() != 1 {
        return None;
    }
    let FunctionArg::Expr(arg) = &f.args[0] else {
        return None;
    };
    let inner = vars.text_of(arg)?;
    let rest = inner.strip_prefix("agg:")?;
    let paren = rest.find('(')?;
    let agg_name = &rest[..paren];
    if agg_name.is_empty()
        || !agg_name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let allowed: &[&str] = match sqlutil::base_function_name(f).as_str() {
        "SUM" => &["SUM", "COUNT"],
        "MIN" => &["MIN"],
        "MAX" => &["MAX"],
        _ => return None,
    };
    if rest[paren + 1..].starts_with("DISTINCT ") {
        return None;
    }
    allowed.contains(&agg_name).then(|| inner.to_string())
}

fn transform_wrap(e: &mut Expr, vars: &mut Vars, wrapped: &mut usize) {
    if let Expr::Function(f) = e {
        if f.over.is_some() {
            *wrapped += 1;
            let text = format!("window:{}", vars.canon_sql(e));
            *e = vars.var(text);
            return;
        }
        if is_aggregate_call(f) {
            *wrapped += 1;
            if let Some(collapsed) = collapse_nested(f, vars) {
                *e = vars.var(collapsed);
                return;
            }
            let mut node = e.clone();
            if let Expr::Function(g) = &mut node {
                if g.args.len() == 1 {
                    if let FunctionArg::Expr(Expr::Nested(inner)) = &g.args[0] {
                        if vars.text_of(inner).is_some() {
                            let unwrapped = (**inner).clone();
                            g.args[0] = FunctionArg::Expr(unwrapped);
                        }
                    }
                }
            }
            let text = format!("agg:{}", vars.canon_sql(&node));
            *e = vars.var(text);
            return;
        }
    }
    let _ = e.visit_children_mut_cf::<()>(&mut |child| {
        transform_wrap(child, vars, wrapped);
        std::ops::ControlFlow::Continue(())
    });
}

/// Output names sorted case-insensitively, duplicates removed.
pub fn sorted_keys(names: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for n in names {
        if !seen.contains(n) {
            seen.push(n.clone());
        }
    }
    seen.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
    seen
}

fn shortest_key(keys: &[Vec<String>]) -> Option<Vec<String>> {
    keys.iter()
        .min_by(|a, b| {
            let la: Vec<String> = sorted_lower(a);
            let lb: Vec<String> = sorted_lower(b);
            a.len().cmp(&b.len()).then(la.cmp(&lb))
        })
        .cloned()
}

fn sorted_lower(k: &[String]) -> Vec<String> {
    let mut v: Vec<String> = k.iter().map(|c| c.to_lowercase()).collect();
    v.sort();
    v
}

/// The expression compared to 1 in `x = 1`, `x <= 1` or `x < 2`.
fn row_one_target(conjunct: &Expr) -> Option<&Expr> {
    if let Expr::BinaryOp { left, op, right } = conjunct.unnested() {
        let limit = match op {
            BinaryOperator::Eq | BinaryOperator::LtEq => "1",
            BinaryOperator::Lt => "2",
            _ => return None,
        };
        if let Expr::Literal(Literal::Int(text)) = right.unnested() {
            if text == limit {
                return Some(left.unnested());
            }
        }
    }
    None
}

/// The `PARTITION BY` of a `ROW_NUMBER() OVER (...)` written with an inline window.
fn row_number_partition(e: &Expr) -> Option<Vec<Expr>> {
    if let Expr::Function(f) = e.unnested() {
        if f.upper_name() == "ROW_NUMBER" {
            if let Some(WindowType::Spec(spec)) = &f.over {
                if spec.base.is_none() {
                    return Some(spec.partition_by.clone());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_are_detected() {
        assert!(is_call("SUM(a)"));
        assert!(!is_call("SUM(a) + SUM(b)"));
        assert!(!is_call("a + b"));
    }

    #[test]
    fn meaning_columns_are_found() {
        let found = meaning_columns("agg:SUM(col:d.orders.amount) > field(col:d.t.payload, a.b)");
        assert_eq!(
            found,
            vec!["col:d.orders.amount", "field(col:d.t.payload, a.b)"]
        );
    }
}
