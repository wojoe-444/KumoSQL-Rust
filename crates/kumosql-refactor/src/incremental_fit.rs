//! Which full-refresh tables could become incremental, by which pattern, and what blocks the rest
//! (`incremental-report --advise`).
//!
//! Start with [`advise_query`] for SQL text, [`advise_queries`] for named queries, or
//! [`advise_sqlx`] and [`advise_sqlx_models`] for SQLX text. These run entirely in memory.
//! [`advise_project`] reads every `type: "table"` action under `definitions/` and asks, for each
//! table it reads (its *parent*), how an incremental run could recompute only what changed in
//! that parent:
//!
//! * `partition_aligned`: the table's partition column is the parent's partition (or watermark)
//!   column passed through row by row, directly or through `DATE()`, also through CTEs and
//!   subqueries, and every `GROUP BY`, window and `DISTINCT` that reads the parent includes it. A
//!   run rewrites only the newest partitions.
//! * `partition_other_column`: the declared partition column is another column of the parent (an
//!   `order_date` while the parent changes by `updated_at`), so the partitions a run rewrites are
//!   the ones the changed rows fall in, old and new.
//! * `keyed_merge`: every `GROUP BY`, window and `DISTINCT` that reads the parent is keyed by one
//!   parent column that is in the output, or the query keeps rows one by one together with the
//!   parent's unique key. A run recomputes only the keys that changed and merges on `uniqueKey`.
//! * `outer_join_dimension`: the parent is the nullable side of one `LEFT` or `RIGHT` join on one
//!   equality, in a plain row-by-row query. A run recomputes the rows whose join key changed.
//!
//! Each pattern needs the parent to have a *watermark*, a column that tells new or changed rows
//! from old ones: its `partitionBy` column, a `TIMESTAMP` column of the source schema, or a column
//! named like one (`*_at`, `*_ts`), in that order. A parent without one is the `no_watermark`
//! blocker. Whatever the analysis cannot show is a named blocker, never a guess.
//!
//! **This is advice, not a verdict.** Nothing here says an incremental version would equal the
//! table. For a single-parent table whose shape has a Dataform rendering, the advice sketches the
//! conversion (the `uniqueKey` and the `when(incremental(), ...)` condition) and asks
//! [`kumosql_analysis::incremental::prove`] about the sketch on the sources `incremental-report`
//! would infer ([`kumosql_analysis::incremental::infer_sources`]). When a proof rule applies, the
//! advice says the conversion is "checkable with incremental-report once converted"; otherwise it
//! says that only the counterexample search applies, which is bounded evidence.
//!
//! Cost figures (`table_bytes`) follow [`crate::savings`]: a modelled `estimate` with its
//! assumptions and an `upper_bound` are reported apart, never added, and nothing is `measured`
//! until a deployed change has before and after windows of real runs. Nothing here runs a query.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use indexmap::IndexMap;
use kumosql_analysis::incremental::{self, IncrementalModel, CONTRACTS};
use kumosql_analysis::sqlutil;
use kumosql_sql::ast::*;
use kumosql_sql::sqlx::{split_sqlx_sections, SqlxSectionKind};
use regex::Regex;
use serde_json::{json, Value as Json};

use crate::cost_model::MIN_BYTES_PER_TABLE;
use crate::savings::{SavingClaim, DEFAULT_UNIT};

pub const PATTERNS: [&str; 4] = [
    "partition_aligned",
    "partition_other_column",
    "keyed_merge",
    "outer_join_dimension",
];
pub const STATUSES: [&str; 4] = ["candidate", "partial", "blocked", "no_suggestion"];
pub const NOTICE: &str = "Suggestions only: nothing here says an incremental version equals the table; check a converted model with incremental-report.";

const OLD: &str = "TIMESTAMP '1970-01-01'";
const SELF: &str = "${self()}";

fn fix_for(code: &str) -> &'static str {
    match code {
        "aggregate_without_key" => "group by a key column that you also select, or by the partition column; a small table can stay a full refresh",
        "group_not_keyed" => "group by the partition column, or by one key column that you also select",
        "window_over_whole_table" | "window_not_keyed" => "PARTITION BY the partition column or one selected key column",
        "distinct_not_keyed" => "keep the partition column or a key column in the DISTINCT",
        "limit" => "avoid LIMIT/OFFSET; for the latest row per key use ROW_NUMBER() OVER (PARTITION BY key ...) = 1",
        "read_twice" => "read the changed table once: no self-join, no CTE over it used twice, no subquery over it beside the FROM",
        "subquery_expression" => "move the subquery over the changed table into a join or a separate model",
        "set_operation" => "split the branches into separate models, or keep the table a full refresh",
        "nullable_side" => "join the changed table with one equality, in a plain row-by-row SELECT",
        "no_watermark" => "give {parent} a load or update timestamp, or declare its partitionBy",
        "no_unique_key" => "keep a unique key of {parent} in the output (declare it as uniqueKey), or group by a selected key",
        "partition_outside_parent" => "derive the partition column from the changed table only",
        "unresolved_partition" => "select the partition column straight from the parent (no aggregate or struct on it), or key the model",
        "nondeterministic" => "move the random or clock-dependent part out of the query; a clock value as an output column is fine (name it in ignore_columns)",
        _ => "",
    }
}

// --------------------------------------------------------------------------- results

/// Why a pattern does not apply, concretely, and what would change that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    pub code: String,
    pub message: String,
    pub fix: String,
}

impl Blocker {
    pub fn to_json(&self) -> Json {
        json!({"code": self.code, "message": self.message, "fix": self.fix})
    }
}

fn blocker(code: &str, message: impl Into<String>, parent: &str) -> Blocker {
    Blocker {
        code: code.into(),
        message: message.into(),
        fix: fix_for(code).replace("{parent}", parent),
    }
}

/// How the table could follow changes in one parent: a pattern, or the blockers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EdgeFit {
    pub parent: String,
    pub pattern: Option<String>,
    pub detail: String,
    /// The table's partitionBy: declared, or suggested (`partition_suggested`).
    pub partition: Option<String>,
    pub partition_suggested: bool,
    /// Merge on these output columns; empty: append.
    pub unique_key: Vec<String>,
    pub watermark: Option<String>,
    pub watermark_basis: String,
    /// The parent column changes are recomputed by (keyed and outer-join patterns).
    pub key: Option<String>,
    pub key_basis: String,
    /// `outer_join_dimension`: the table whose rows are recomputed.
    pub preserved: Option<String>,
    pub blockers: Vec<Blocker>,
    pub notes: Vec<String>,
}

impl EdgeFit {
    fn new(parent: &str) -> Self {
        EdgeFit {
            parent: parent.into(),
            ..EdgeFit::default()
        }
    }

    pub fn fits(&self) -> bool {
        self.pattern.is_some() && self.blockers.is_empty()
    }

    pub fn to_json(&self) -> Json {
        let mut row = json!({
            "parent": self.parent, "pattern": self.pattern, "fits": self.fits(), "detail": self.detail,
            "partition": self.partition, "partition_suggested": self.partition_suggested,
            "unique_key": self.unique_key, "watermark": self.watermark,
            "watermark_basis": self.watermark_basis,
            "blockers": self.blockers.iter().map(Blocker::to_json).collect::<Vec<_>>(),
        });
        if let Some(key) = &self.key {
            row["key"] = json!(key);
            row["key_basis"] = json!(self.key_basis);
        }
        if let Some(p) = &self.preserved {
            row["preserved"] = json!(p);
        }
        if !self.notes.is_empty() {
            row["notes"] = json!(self.notes);
        }
        row
    }
}

/// The advice for one full-refresh table.
#[derive(Debug, Clone, PartialEq)]
pub struct FitAdvice {
    pub model: String,
    pub path: String,
    /// `candidate`, `partial`, `blocked` or `no_suggestion`.
    pub status: String,
    pub edges: Vec<EdgeFit>,
    /// About the whole query, whichever parent changes.
    pub blockers: Vec<Blocker>,
    pub notes: Vec<String>,
    /// The sketched conversion and which proof rules apply to it.
    pub check: Option<Json>,
    pub cost: Option<Json>,
}

impl FitAdvice {
    pub fn to_json(&self) -> Json {
        let patterns: serde_json::Map<String, Json> = self
            .edges
            .iter()
            .filter(|e| e.fits())
            .map(|e| (e.parent.clone(), json!(e.pattern)))
            .collect();
        json!({
            "model": self.model, "path": self.path, "status": self.status, "patterns": patterns,
            "parents": self.edges.iter().map(EdgeFit::to_json).collect::<Vec<_>>(),
            "blockers": self.blockers.iter().map(Blocker::to_json).collect::<Vec<_>>(),
            "check": self.check, "cost": self.cost, "notes": self.notes,
        })
    }

    /// Every blocker: the query's, then each parent's.
    pub fn all_blockers(&self) -> Vec<&Blocker> {
        self.blockers
            .iter()
            .chain(self.edges.iter().flat_map(|e| e.blockers.iter()))
            .collect()
    }
}

/// What the cost estimate assumes; printed with every figure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostAssumptions {
    /// Share of a parent's partitions with new or changed rows per run.
    pub changed_fraction: f64,
    /// `partition_other_column`: table partitions touched per changed parent partition.
    pub late_spread: f64,
    /// Keyed and outer-join: partitions holding the old and new rows of the changed keys.
    pub key_span: f64,
}

impl Default for CostAssumptions {
    fn default() -> Self {
        CostAssumptions {
            changed_fraction: 1.0 / 365.0,
            late_spread: 2.0,
            key_span: 3.0,
        }
    }
}

impl CostAssumptions {
    pub fn new(changed_fraction: f64, late_spread: f64, key_span: f64) -> Result<Self, String> {
        if !(changed_fraction > 0.0 && changed_fraction <= 1.0) {
            return Err("changed_fraction must be in (0, 1]".into());
        }
        if !(late_spread >= 0.0 && key_span >= 0.0) {
            return Err("late_spread and key_span cannot be negative".into());
        }
        Ok(CostAssumptions {
            changed_fraction,
            late_spread,
            key_span,
        })
    }

    pub fn with_changed_fraction(changed_fraction: f64) -> Result<Self, String> {
        let d = CostAssumptions::default();
        CostAssumptions::new(changed_fraction, d.late_spread, d.key_span)
    }

    pub fn to_json(&self) -> Json {
        json!({"changed_fraction": self.changed_fraction, "late_spread": self.late_spread, "key_span": self.key_span})
    }

    fn items(&self) -> [(&'static str, f64); 3] {
        [
            ("changed_fraction", self.changed_fraction),
            ("late_spread", self.late_spread),
            ("key_span", self.key_span),
        ]
    }
}

// --------------------------------------------------------------------------- project

/// One Dataform action as the advisor needs it. `kind` `source` is a table the project does not
/// define.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Action {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub sql: String,
    pub partition_by: Option<String>,
    pub unique_key: Vec<String>,
    pub error: String,
}

impl Action {
    fn source(name: &str) -> Self {
        Action {
            name: name.into(),
            kind: "source".into(),
            ..Action::default()
        }
    }

    /// Build an advisor [`Action`] from a loaded [`kumosql_pipeline::Model`].
    pub fn from_model(model: &kumosql_pipeline::Model) -> Self {
        let name = if !model.target.name.is_empty() {
            model.target.name.clone()
        } else if !model.name.is_empty() {
            model.name.clone()
        } else {
            model.key()
        };
        let (sql, ddl_partition) = if model.sql.trim().is_empty() {
            (String::new(), None)
        } else {
            match kumosql_sql::parse_statement(&model.sql) {
                Ok(Statement::CreateTable(ct)) => (
                    ct.query
                        .as_deref()
                        .map(kumosql_sql::query_to_sql)
                        .unwrap_or_default(),
                    ct.partition_by.as_ref().map(kumosql_sql::expr_to_sql),
                ),
                Ok(Statement::CreateView(cv)) => (
                    kumosql_sql::query_to_sql(&cv.query),
                    cv.partition_by.as_ref().map(kumosql_sql::expr_to_sql),
                ),
                _ => (model.sql.clone(), None),
            }
        };
        let error = if !sql.is_empty() && (sql.contains("${") || sql.contains("__sqlx_token_")) {
            "an interpolation that is not self(), ref(), when(incremental(), ...) or incremental() ? a : b".into()
        } else {
            String::new()
        };
        let unique_key = model
            .unique_keys
            .iter()
            .find(|k| k.len() == 1)
            .or_else(|| model.unique_keys.first())
            .cloned()
            .unwrap_or_default();
        Action {
            name,
            kind: model.kind.as_str().to_string(),
            path: model.path.clone().unwrap_or_default(),
            sql,
            partition_by: model.partition_by.clone().or(ddl_partition),
            unique_key,
            error,
        }
    }
}

fn string_re() -> &'static str {
    r#""(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`(?:[^`\\]|\\.)*`"#
}

fn js_string(token: &str) -> String {
    let t = token.trim();
    let b = t.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'\'' | b'"' | b'`') && b[b.len() - 1] == b[0] {
        return t[1..t.len() - 1].to_string();
    }
    t.to_string()
}

fn config_list(config: &str, key: &str) -> Vec<String> {
    let Ok(re) = Regex::new(&format!(r"\b{key}\s*:\s*\[([^\]]*)\]")) else {
        return Vec::new();
    };
    re.captures(config)
        .map(|c| {
            c[1].split(',')
                .map(js_string)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn sqlx_files(base: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = kumosql_core::fs_paths::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            sqlx_files(&path, out);
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlx"))
        {
            out.push(path);
        }
    }
}

/// The project's actions by lower-case name, in file order, with `${ref()}` resolved to the bare
/// table name.
pub fn read_project(root: &Path) -> IndexMap<String, Action> {
    static TYPE: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    static PARTITION: OnceLock<Regex> = OnceLock::new();
    let type_re =
        TYPE.get_or_init(|| Regex::new(r#"\btype\s*:\s*["'`](\w+)["'`]"#).expect("regex"));
    let name_re =
        NAME.get_or_init(|| Regex::new(r#"\bname\s*:\s*["']([^"']+)["']"#).expect("regex"));
    let partition_re = PARTITION.get_or_init(|| {
        Regex::new(&format!(r"\bpartitionBy\s*:\s*({})", string_re())).expect("regex")
    });
    let base = if root.join("definitions").is_dir() {
        root.join("definitions")
    } else {
        root.to_path_buf()
    };
    let mut files = Vec::new();
    sqlx_files(&base, &mut files);
    files.sort();
    let mut actions = IndexMap::new();
    for path in files {
        let Ok(bytes) = kumosql_core::fs_paths::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let Ok(sections) = split_sqlx_sections(&text) else {
            continue;
        };
        let config = sections
            .iter()
            .find(|s| s.kind == SqlxSectionKind::Config)
            .map(|s| s.text.clone())
            .unwrap_or_default();
        let Some(kind) = type_re.captures(&config).map(|c| c[1].to_lowercase()) else {
            continue;
        };
        let name = name_re
            .captures(&config)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| {
                path.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let mut action = Action {
            name: name.clone(),
            kind: kind.clone(),
            path: relative,
            partition_by: partition_re
                .captures(&config)
                .map(|c| js_string(&c[1]).trim().to_string()),
            unique_key: config_list(&config, "uniqueKey"),
            ..Action::default()
        };
        if matches!(kind.as_str(), "table" | "view" | "incremental") {
            let body: String = sections
                .iter()
                .filter(|s| s.kind == SqlxSectionKind::Sql)
                .map(|s| s.text.as_str())
                .collect::<String>()
                .trim()
                .to_string();
            let sql = incremental::resolve(&body, &name, false);
            let sql = sql.trim().trim_end_matches(';').trim().to_string();
            if sql.contains("${") {
                action.error = "an interpolation that is not self(), ref(), when(incremental(), ...) or incremental() ? a : b".into();
            } else {
                action.sql = sql;
            }
        }
        actions.insert(name.to_lowercase(), action);
    }
    actions
}

/// Source columns by table, as `--source-schema` gives them: `{table: [(column, type)]}`.
pub type SourceSchema = BTreeMap<String, Vec<(String, String)>>;

fn output_columns(action: &Action) -> Vec<(String, String)> {
    if action.sql.is_empty() {
        return Vec::new();
    }
    let Ok(q) = kumosql_sql::parse_query(&action.sql) else {
        return Vec::new();
    };
    let Some(select) = sqlutil::single_select(&q) else {
        return Vec::new();
    };
    if select.projection.iter().any(SelectItem::is_star) {
        return Vec::new();
    }
    select
        .projection
        .iter()
        .filter_map(|p| p.output_name())
        .map(|n| (n, String::new()))
        .collect()
}

fn known_columns(action: &Action, overrides: Option<&SourceSchema>) -> Vec<(String, String)> {
    if let Some(found) = overrides.and_then(|o| {
        if let Some((_, c)) = o
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&action.name))
        {
            return Some(c.clone());
        }
        if !action.name.contains('.') {
            let suffix = format!(".{}", action.name.to_lowercase());
            let mut matches = o
                .iter()
                .filter(|(name, _)| name.to_lowercase().ends_with(&suffix))
                .map(|(_, c)| c);
            if let (Some(first), None) = (matches.next(), matches.next()) {
                return Some(first.clone());
            }
        }
        None
    }) {
        return found;
    }
    output_columns(action)
}

/// A column named like a load or event time (`*_at`, `*_ts`, `created`, ...).
fn timestamp_name(column: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|_)(ts|timestamp|time|at)$|^(created|updated|modified|loaded|event)(_at|_time|_ts)?$")
            .expect("regex")
    })
    .is_match(&column.to_lowercase())
}

fn column_name(e: &Expr) -> Option<String> {
    sqlutil::column_parts(e.unnested()).and_then(|p| p.last().cloned())
}

/// `node` is a monotone non-decreasing truncation of column `tc` (`DATE(tc)`, `*_TRUNC(tc, part)`,
/// `CAST(tc AS DATE)`).
fn truncation_of(node: &Expr, tc: &str) -> bool {
    let arg = match node.unnested() {
        Expr::Function(f) if f.over.is_none() => {
            let n = f.upper_name();
            let ok = (n == "DATE" && f.args.len() == 1)
                || (matches!(
                    n.as_str(),
                    "TIMESTAMP_TRUNC" | "DATETIME_TRUNC" | "DATE_TRUNC"
                ) && f.args.len() == 2);
            match (ok, f.args.first()) {
                (true, Some(FunctionArg::Expr(e))) => e,
                _ => return false,
            }
        }
        Expr::Cast {
            expr,
            data_type: DataType::Date,
            time_zone: None,
            ..
        } => expr.as_ref(),
        _ => return false,
    };
    sqlutil::is_column(arg.unnested())
        && column_name(arg).is_some_and(|c| c.eq_ignore_ascii_case(tc))
}

fn over_watermark(node: &Expr, watermark: Option<&str>) -> bool {
    let Some(wm) = watermark else {
        return false;
    };
    (sqlutil::is_column(node.unnested())
        && column_name(node).is_some_and(|c| c.eq_ignore_ascii_case(wm)))
        || truncation_of(node, wm)
}

fn watermark_of(
    parent: &Action,
    columns: &[(String, String)],
    read: &[String],
) -> (Option<String>, String) {
    if let Some(pb) = &parent.partition_by {
        if let Ok(node) = kumosql_sql::parse_expr(pb) {
            let found = sqlutil::columns_of(&node);
            if found.len() == 1 {
                let name = column_name(found[0]).unwrap_or_default();
                if sqlutil::is_column(node.unnested()) || truncation_of(&node, &name) {
                    return (Some(name), "partitionBy".into());
                }
            }
        }
    }
    let read_lower: BTreeSet<String> = read.iter().map(|c| c.to_lowercase()).collect();
    let pick = |names: &[String]| -> String {
        names
            .iter()
            .find(|n| read_lower.contains(&n.to_lowercase()))
            .unwrap_or(&names[0])
            .clone()
    };
    let typed: Vec<String> = columns
        .iter()
        .filter(|(_, t)| {
            let t = t.to_uppercase();
            t.starts_with("TIMESTAMP") || t.starts_with("DATETIME")
        })
        .map(|(c, _)| c.clone())
        .collect();
    if !typed.is_empty() {
        return (Some(pick(&typed)), "source schema".into());
    }
    let mut named: Vec<String> = Vec::new();
    for c in columns.iter().map(|(c, _)| c).chain(read.iter()) {
        if timestamp_name(c) && !named.contains(c) {
            named.push(c.clone());
        }
    }
    if !named.is_empty() {
        return (Some(pick(&named)), "column name".into());
    }
    (None, String::new())
}

fn parent_key(
    parent: &Action,
    columns: &[(String, String)],
    read: &[String],
) -> (Option<String>, String) {
    if parent.unique_key.len() == 1 {
        return (
            Some(parent.unique_key[0].clone()),
            "declared uniqueKey".into(),
        );
    }
    let has_id = columns
        .iter()
        .map(|(c, _)| c)
        .chain(read.iter())
        .any(|c| c.eq_ignore_ascii_case("id"));
    if parent.unique_key.is_empty() && has_id {
        return (
            Some("id".into()),
            "assumed: a column named id, as incremental-report assumes".into(),
        );
    }
    (None, String::new())
}

// --------------------------------------------------------------------------- query analysis

/// What one `FROM` item of a scope reads.
#[derive(Debug, Clone)]
enum Src {
    /// A table (its own name, the last dotted part).
    Table(String),
    /// A CTE or a derived table.
    Scope(usize),
    /// Anything else (`UNNEST`, a table function, ...): never the parent.
    Other,
}

#[derive(Debug, Clone)]
struct Source<'q> {
    alias: String,
    src: Src,
    /// `None` for the first `FROM` item; the join kind for later ones (a comma is `Cross`).
    join: Option<JoinKind>,
    constraint: Option<&'q JoinConstraint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Root,
    Cte,
    Derived,
    Subquery,
    SetOperation,
    Branch,
}

#[derive(Debug, Clone)]
struct Scope<'q> {
    kind: Kind,
    select: Option<&'q Select>,
    has_limit: bool,
    sources: Vec<Source<'q>>,
    union: Vec<usize>,
}

struct Builder<'q> {
    scopes: Vec<Scope<'q>>,
    parent: String,
    occurrences: usize,
    failure: Option<String>,
}

fn select_exprs(s: &Select) -> Vec<&Expr> {
    let mut out: Vec<&Expr> = Vec::new();
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr, .. } => out.push(expr),
            SelectItem::QualifiedWildcard { qualifier, .. } => out.push(qualifier),
            SelectItem::Wildcard(_) => {}
        }
    }
    out.extend(s.where_clause.iter());
    if let Some(GroupBy::Items(items)) = &s.group_by {
        for item in items {
            group_item_exprs(item, &mut out);
        }
    }
    out.extend(s.having.iter());
    out.extend(s.qualify.iter());
    for w in &s.window {
        out.extend(w.spec.partition_by.iter());
        out.extend(w.spec.order_by.iter().map(|o| &o.expr));
    }
    out
}

fn group_item_exprs<'a>(item: &'a GroupByItem, out: &mut Vec<&'a Expr>) {
    match item {
        GroupByItem::Expr(e) => out.push(e),
        GroupByItem::Rollup(v) | GroupByItem::Cube(v) => out.extend(v.iter()),
        GroupByItem::GroupingSets(items) => {
            for i in items {
                group_item_exprs(i, out);
            }
        }
        GroupByItem::Empty => {}
    }
}

fn subqueries<'q>(e: &'q Expr, out: &mut Vec<&'q Query>) {
    sqlutil::walk(e, &mut |n: &'q Expr| match n {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => out.push(q),
        Expr::InSubquery { subquery, .. } => out.push(subquery),
        _ => {}
    });
}

impl<'q> Builder<'q> {
    fn push(&mut self, scope: Scope<'q>) -> usize {
        self.scopes.push(scope);
        self.scopes.len() - 1
    }

    fn query(&mut self, q: &'q Query, kind: Kind, ctes: &[(String, usize)]) -> usize {
        if q.is_pipe() {
            self.failure = Some("pipe syntax is not analysed".into());
        }
        let mut visible = ctes.to_vec();
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                let idx = self.query(&cte.query, Kind::Cte, &visible);
                visible.push((cte.name.value.to_lowercase(), idx));
            }
        }
        let idx = self.set_expr(&q.body, kind, &visible);
        if q.limit.is_some() {
            self.scopes[idx].has_limit = true;
        }
        idx
    }

    fn set_expr(&mut self, body: &'q SetExpr, kind: Kind, visible: &[(String, usize)]) -> usize {
        match body {
            SetExpr::Select(s) => self.select(s, kind, visible),
            SetExpr::Query(inner) => self.query(inner, kind, visible),
            SetExpr::SetOperation { left, right, .. } => {
                let l = self.set_expr(left, Kind::Branch, visible);
                let r = self.set_expr(right, Kind::Branch, visible);
                self.push(Scope {
                    kind: Kind::SetOperation,
                    select: None,
                    has_limit: false,
                    sources: Vec::new(),
                    union: vec![l, r],
                })
            }
            SetExpr::From(_) => {
                self.failure = Some("pipe syntax is not analysed".into());
                self.push(Scope {
                    kind,
                    select: None,
                    has_limit: false,
                    sources: Vec::new(),
                    union: Vec::new(),
                })
            }
        }
    }

    fn select(&mut self, s: &'q Select, kind: Kind, visible: &[(String, usize)]) -> usize {
        let mut sources = Vec::new();
        for (i, twj) in s.from.iter().enumerate() {
            let first = if i == 0 { None } else { Some(JoinKind::Cross) };
            self.factor(&twj.relation, first, None, visible, &mut sources);
            for join in &twj.joins {
                self.factor(
                    &join.relation,
                    Some(join.kind),
                    Some(&join.constraint),
                    visible,
                    &mut sources,
                );
                if let JoinConstraint::On(e) = &join.constraint {
                    let mut found = Vec::new();
                    subqueries(e, &mut found);
                    for q in found {
                        self.query(q, Kind::Subquery, visible);
                    }
                }
            }
        }
        let mut found = Vec::new();
        for e in select_exprs(s) {
            subqueries(e, &mut found);
        }
        for q in found {
            self.query(q, Kind::Subquery, visible);
        }
        self.push(Scope {
            kind,
            select: Some(s),
            has_limit: false,
            sources,
            union: Vec::new(),
        })
    }

    fn factor(
        &mut self,
        f: &'q TableFactor,
        join: Option<JoinKind>,
        constraint: Option<&'q JoinConstraint>,
        visible: &[(String, usize)],
        sources: &mut Vec<Source<'q>>,
    ) {
        match f {
            TableFactor::Table { name, alias, .. } => {
                let parts = name.parts();
                if parts.len() == 1 {
                    if let Some((_, idx)) = visible
                        .iter()
                        .rev()
                        .find(|(n, _)| *n == parts[0].to_lowercase())
                    {
                        sources.push(Source {
                            alias: alias
                                .as_ref()
                                .map(|a| a.value.clone())
                                .unwrap_or_else(|| parts[0].clone()),
                            src: Src::Scope(*idx),
                            join,
                            constraint,
                        });
                        return;
                    }
                }
                let base = name.base_name();
                if base.to_lowercase() == self.parent {
                    self.occurrences += 1;
                }
                sources.push(Source {
                    alias: alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| base.clone()),
                    src: Src::Table(base),
                    join,
                    constraint,
                });
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let idx = self.query(subquery, Kind::Derived, visible);
                sources.push(Source {
                    alias: alias.as_ref().map(|a| a.value.clone()).unwrap_or_default(),
                    src: Src::Scope(idx),
                    join,
                    constraint,
                });
            }
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&table.relation, join, constraint, visible, sources);
                for j in &table.joins {
                    self.factor(
                        &j.relation,
                        Some(j.kind),
                        Some(&j.constraint),
                        visible,
                        sources,
                    );
                }
            }
            TableFactor::Unnest { array, alias, .. } => {
                let mut found = Vec::new();
                subqueries(array, &mut found);
                for q in found {
                    self.query(q, Kind::Subquery, visible);
                }
                sources.push(Source {
                    alias: alias.as_ref().map(|a| a.value.clone()).unwrap_or_default(),
                    src: Src::Other,
                    join,
                    constraint,
                });
            }
            other => {
                // A table function, PIVOT, UNPIVOT, ...: what it reads is not followed. If it
                // reads the parent, the analysis says it does not follow it.
                let text = kumosql_sql::printer::table_factor_to_sql(other).to_lowercase();
                if text.contains(&self.parent) {
                    self.occurrences += 1;
                }
                sources.push(Source {
                    alias: other.alias().map(|a| a.value.clone()).unwrap_or_default(),
                    src: Src::Other,
                    join,
                    constraint,
                });
            }
        }
    }
}

/// One table's query, seen from one parent: which scopes read it and how.
struct Analysis<'q> {
    scopes: Vec<Scope<'q>>,
    count: Vec<usize>,
    reading: Vec<usize>,
    root: usize,
    occurrences: usize,
    /// The parent as written, and lower case.
    name: String,
    parent: String,
    /// Known columns per table (lower case), for unqualified columns of several sources.
    schema: &'q BTreeMap<String, BTreeSet<String>>,
    query: &'q Query,
}

fn own_windows<'s>(s: &'s Select) -> Vec<(&'s Function, Option<&'s WindowSpec>)> {
    let mut out = Vec::new();
    let mut exprs: Vec<&Expr> = Vec::new();
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            exprs.push(expr);
        }
    }
    exprs.extend(s.having.iter());
    exprs.extend(s.qualify.iter());
    for e in exprs {
        sqlutil::walk(e, &mut |n: &'s Expr| {
            if let Expr::Function(f) = n {
                match &f.over {
                    Some(WindowType::Spec(spec)) => out.push((f.as_ref(), Some(spec))),
                    Some(WindowType::Named(name)) => {
                        let spec = s
                            .window
                            .iter()
                            .find(|w| w.name.value.eq_ignore_ascii_case(&name.value))
                            .map(|w| &w.spec);
                        out.push((f.as_ref(), spec));
                    }
                    None => {}
                }
            }
        });
    }
    out
}

fn window_partition<'s>(spec: Option<&'s WindowSpec>, s: &'s Select) -> Vec<&'s Expr> {
    let Some(spec) = spec else {
        return Vec::new();
    };
    if spec.partition_by.is_empty() {
        if let Some(base) = &spec.base {
            if let Some(named) = s
                .window
                .iter()
                .find(|w| w.name.value.eq_ignore_ascii_case(&base.value))
            {
                return named.spec.partition_by.iter().collect();
            }
        }
    }
    spec.partition_by.iter().collect()
}

/// The first aggregate call among `exprs`, outside window calls.
fn find_aggregate(e: &Expr) -> Option<&Expr> {
    match e {
        Expr::Function(f) if f.over.is_some() => None,
        Expr::Function(f) if sqlutil::is_aggregate_call(f) => Some(e),
        _ => sqlutil::children(e).into_iter().find_map(find_aggregate),
    }
}

fn global_aggregate(s: &Select) -> Option<&Expr> {
    let mut exprs: Vec<&Expr> = Vec::new();
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            exprs.push(expr);
        }
    }
    exprs.extend(s.having.iter());
    exprs.extend(s.qualify.iter());
    exprs.into_iter().find_map(find_aggregate)
}

fn group_keys(s: &Select) -> Vec<&Expr> {
    match &s.group_by {
        Some(GroupBy::Items(items)) => items
            .iter()
            .filter_map(|i| match i {
                GroupByItem::Expr(e) => Some(e),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// SQL for a message, without table qualifiers.
fn show(e: &Expr) -> String {
    let mut c = e.clone();
    sqlutil::transform_bottom_up(&mut c, &mut |n| {
        if let Expr::CompoundIdentifier(parts) = n {
            if let Some(last) = parts.last() {
                *n = Expr::Identifier(last.clone());
            }
        }
    });
    kumosql_sql::expr_to_sql(&c)
}

fn show_function(f: &Function) -> String {
    let mut plain = f.clone();
    plain.over = None;
    show(&Expr::Function(Box::new(plain)))
}

/// A canonical text for comparing two expressions over the parent's columns.
fn norm(e: &Expr) -> String {
    let mut c = e.clone();
    sqlutil::transform_bottom_up(&mut c, &mut |n| {
        if matches!(n, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            if let Some(last) = sqlutil::column_parts(n).and_then(|p| p.last().cloned()) {
                *n = Expr::Identifier(Ident::new(last.to_lowercase()));
            }
        }
        if let Expr::Function(f) = n {
            if f.upper_name() == "DATE" && f.args.len() == 1 && f.over.is_none() {
                if let FunctionArg::Expr(inner) = &f.args[0] {
                    if matches!(inner.unnested(), Expr::Function(g) if g.upper_name() == "DATE") {
                        *n = inner.unnested().clone();
                    }
                }
            }
        }
    });
    kumosql_sql::expr_to_sql(&c).to_lowercase()
}

fn ident(name: &str) -> Expr {
    Expr::Identifier(Ident::new(name))
}

type Why = Vec<&'static str>;

impl<'q> Analysis<'q> {
    fn new(
        query: &'q Query,
        parent: &str,
        schema: &'q BTreeMap<String, BTreeSet<String>>,
    ) -> Result<Self, String> {
        let mut builder = Builder {
            scopes: Vec::new(),
            parent: parent.to_lowercase(),
            occurrences: 0,
            failure: None,
        };
        let root = builder.query(query, Kind::Root, &[]);
        if let Some(why) = builder.failure {
            return Err(why);
        }
        let scopes = builder.scopes;
        let mut count = vec![0usize; scopes.len()];
        for i in 0..scopes.len() {
            count[i] = if scopes[i].kind == Kind::SetOperation {
                scopes[i].union.iter().map(|u| count[*u]).sum()
            } else {
                scopes[i]
                    .sources
                    .iter()
                    .map(|s| match &s.src {
                        Src::Table(t) => usize::from(t.to_lowercase() == builder.parent),
                        Src::Scope(j) => count[*j],
                        Src::Other => 0,
                    })
                    .sum()
            };
        }
        let reading = (0..scopes.len()).filter(|i| count[*i] > 0).collect();
        Ok(Analysis {
            scopes,
            count,
            reading,
            root,
            occurrences: builder.occurrences,
            name: parent.to_string(),
            parent: parent.to_lowercase(),
            schema,
            query,
        })
    }

    #[allow(non_snake_case)]
    fn B(&self, code: &str, message: impl Into<String>) -> Blocker {
        blocker(code, message, &self.name)
    }

    fn root_select(&self) -> Option<&'q Select> {
        self.scopes[self.root].select
    }

    fn output_names(&self, scope: usize) -> Option<BTreeSet<String>> {
        let sc = &self.scopes[scope];
        if sc.kind == Kind::SetOperation {
            return sc.union.first().and_then(|u| self.output_names(*u));
        }
        let s = sc.select?;
        if s.projection.iter().any(SelectItem::is_star) {
            return None;
        }
        Some(
            s.projection
                .iter()
                .filter_map(|p| p.output_name())
                .map(|n| n.to_lowercase())
                .collect(),
        )
    }

    fn source_has(&self, s: &Source, column: &str) -> bool {
        let c = column.to_lowercase();
        match &s.src {
            Src::Table(t) => self
                .schema
                .get(&t.to_lowercase())
                .is_some_and(|cols| cols.contains(&c)),
            Src::Scope(j) => self.output_names(*j).is_some_and(|n| n.contains(&c)),
            Src::Other => false,
        }
    }

    fn source_of(
        &self,
        scope: usize,
        qualifier: Option<&str>,
        column: &str,
    ) -> Option<&Source<'q>> {
        let sources = &self.scopes[scope].sources;
        if let Some(q) = qualifier {
            return sources.iter().find(|s| s.alias.eq_ignore_ascii_case(q));
        }
        if sources.len() == 1 {
            return sources.first();
        }
        let having: Vec<&Source> = sources
            .iter()
            .filter(|s| self.source_has(s, column))
            .collect();
        (having.len() == 1).then(|| having[0])
    }

    /// `(qualifier, column)` of a column reference in `scope`; a path whose first part is not a
    /// source of the scope (a STRUCT field) is not followed.
    fn split_column(&self, scope: usize, e: &Expr) -> Option<(Option<String>, String)> {
        let parts = sqlutil::column_parts(e.unnested())?;
        match parts.as_slice() {
            [name] => Some((None, name.clone())),
            [q, name]
                if self.scopes[scope]
                    .sources
                    .iter()
                    .any(|s| s.alias.eq_ignore_ascii_case(q)) =>
            {
                Some((Some(q.clone()), name.clone()))
            }
            _ => None,
        }
    }

    fn reads(&self, src: &Src) -> bool {
        match src {
            Src::Table(t) => t.to_lowercase() == self.parent,
            Src::Scope(j) => self.count[*j] > 0,
            Src::Other => false,
        }
    }

    /// The columns of the parent the query reads, in order.
    fn read_columns(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (i, sc) in self.scopes.iter().enumerate() {
            let Some(s) = sc.select else { continue };
            let mut exprs = select_exprs(s);
            for src in &sc.sources {
                if let Some(JoinConstraint::On(e)) = src.constraint {
                    exprs.push(e);
                }
            }
            for e in exprs {
                for c in sqlutil::columns_of(e) {
                    let Some((q, name)) = self.split_column(i, c) else {
                        continue;
                    };
                    if let Some(src) = self.source_of(i, q.as_deref(), &name) {
                        if matches!(&src.src, Src::Table(t) if t.to_lowercase() == self.parent)
                            && !out.iter().any(|o| o.eq_ignore_ascii_case(&name))
                        {
                            out.push(name);
                        }
                    }
                }
            }
        }
        out
    }

    // ---- shapes no pattern survives

    fn shape(&self) -> Option<Blocker> {
        let p = &self.name;
        let root_count = self.count[self.root];
        if self.occurrences > 1 || root_count > 1 {
            let n = self.occurrences.max(root_count);
            return Some(self.B("read_twice", format!("{p} is read {n} times (a self-join, a CTE over it used twice, or a subquery over it)")));
        }
        for &i in &self.reading {
            let sc = &self.scopes[i];
            if sc.kind == Kind::SetOperation || sc.select.is_none() {
                return Some(self.B(
                    "set_operation",
                    format!("{p} is read through a set operation (UNION, INTERSECT or EXCEPT)"),
                ));
            }
            if sc.kind == Kind::Subquery {
                return Some(self.B("subquery_expression", format!("{p} is read inside a subquery expression (in WHERE, the SELECT list or EXISTS)")));
            }
        }
        if root_count == 0 {
            return Some(self.B(
                "subquery_expression",
                format!("{p} is read in a way the analysis does not follow"),
            ));
        }
        for &i in &self.reading {
            if self.scopes[i].has_limit {
                return Some(self.B(
                    "limit",
                    format!("LIMIT/OFFSET over {p}: which rows survive depends on the whole table"),
                ));
            }
        }
        None
    }

    // ---- provenance: an expression over the parent's own columns

    fn col(&self, c: &Expr, scope: usize, why: &mut Why) -> Option<Expr> {
        let (qualifier, name) = self.split_column(scope, c)?;
        let src = self.source_of(scope, qualifier.as_deref(), &name)?;
        match &src.src {
            Src::Table(t) => {
                if t.to_lowercase() == self.parent {
                    Some(ident(&name))
                } else {
                    why.push("other_table");
                    None
                }
            }
            Src::Other => None,
            Src::Scope(j) => {
                let inner = &self.scopes[*j];
                let select = inner.select?;
                for item in &select.projection {
                    if let SelectItem::Expr { expr, .. } = item {
                        if item
                            .output_name()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                        {
                            return self.resolve(expr, *j, why);
                        }
                    }
                }
                let stars = select.projection.iter().filter(|i| i.is_star()).count();
                if stars == 1 && inner.sources.len() == 1 {
                    return self.resolve(&ident(&name), *j, why);
                }
                None
            }
        }
    }

    /// `node` (of `scope`) written over the parent's own columns, or `None` when it is not one.
    fn resolve(&self, node: &Expr, scope: usize, why: &mut Why) -> Option<Expr> {
        if sqlutil::has_aggregate(node) || sqlutil::has_window(node) {
            why.push("aggregate");
            return None;
        }
        if sqlutil::has_subquery(node) {
            why.push("subquery");
            return None;
        }
        if sqlutil::column_parts(node.unnested()).is_some() {
            return self.col(node.unnested(), scope, why);
        }
        let mut copy = node.clone();
        let ok = sqlutil::replace_columns(&mut copy, &mut |c: &Expr| -> Result<Expr, ()> {
            self.col(c, scope, why).ok_or(())
        });
        ok.ok().map(|_| copy)
    }

    fn key_expr(&self, key: &'q Expr, scope: usize) -> &'q Expr {
        if let (Expr::Literal(Literal::Int(n)), Some(s)) =
            (key.unnested(), self.scopes[scope].select)
        {
            if let Ok(i) = n.parse::<usize>() {
                if let Some(SelectItem::Expr { expr, .. }) =
                    i.checked_sub(1).and_then(|i| s.projection.get(i))
                {
                    return expr;
                }
            }
        }
        key
    }

    /// A GROUP BY key as the expression it groups by: a position (`GROUP BY 1`) or a select-list
    /// alias (`GROUP BY day`) is the selected expression.
    fn group_key(&self, key: &'q Expr, scope: usize) -> &'q Expr {
        let key = self.key_expr(key, scope);
        let (Expr::Identifier(name), Some(s)) = (key.unnested(), self.scopes[scope].select) else {
            return key;
        };
        for item in &s.projection {
            if let SelectItem::Expr {
                expr,
                alias: Some(alias),
            } = item
            {
                let same_column = sqlutil::is_column(expr.unnested())
                    && column_name(expr).is_some_and(|c| c.eq_ignore_ascii_case(&name.value));
                if alias.value.eq_ignore_ascii_case(&name.value) && !same_column {
                    return expr;
                }
            }
        }
        key
    }

    fn group_keys_of(&self, s: &'q Select, scope: usize) -> Vec<&'q Expr> {
        group_keys(s)
            .into_iter()
            .map(|k| self.group_key(k, scope))
            .collect()
    }

    fn keyset(&self, keys: &[&'q Expr], scope: usize) -> BTreeSet<String> {
        keys.iter()
            .filter_map(|k| self.resolve(self.key_expr(k, scope), scope, &mut Vec::new()))
            .filter(|r| sqlutil::is_column(r.unnested()))
            .filter_map(|r| column_name(&r))
            .map(|n| n.to_lowercase())
            .collect()
    }

    fn window_blocker(&self, f: &Function, partition: &[&Expr]) -> Blocker {
        let function = show_function(f);
        if partition.is_empty() {
            return self.B("window_over_whole_table", format!("non-monotone window over the whole table: {function} OVER (...) has no PARTITION BY, so one new row can change every row"));
        }
        let cols = partition
            .iter()
            .map(|p| show(p))
            .collect::<Vec<_>>()
            .join(", ");
        self.B("window_not_keyed", format!("{function} is partitioned by {cols}, which is neither the partition column nor a column of {} kept in the output", self.name))
    }

    fn nullable(&self, scope: usize) -> Option<Blocker> {
        let sources = &self.scopes[scope].sources;
        for (i, s) in sources.iter().enumerate().skip(1) {
            let mut nulled: Vec<&Source> = Vec::new();
            if matches!(s.join, Some(JoinKind::Left | JoinKind::Full)) {
                nulled.push(s);
            }
            if matches!(s.join, Some(JoinKind::Right | JoinKind::Full)) {
                nulled.extend(sources[..i].iter());
            }
            if nulled.iter().any(|n| self.reads(&n.src)) {
                return Some(self.B(
                    "nullable_side",
                    format!("{} is on the nullable side of an outer join", self.name),
                ));
            }
        }
        None
    }

    fn projection_exprs(s: &'q Select) -> Vec<&'q Expr> {
        s.projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
            .collect()
    }

    // ---- partition patterns

    /// A partitionBy for an unpartitioned table: an output column that carries the parent's
    /// partition or watermark.
    fn aligned_partition(
        &self,
        parent_partition: Option<&str>,
        watermark: Option<&str>,
    ) -> Option<String> {
        let ppart = parent_partition.and_then(|p| kumosql_sql::parse_expr(p).ok());
        let root = self.root_select()?;
        for item in &root.projection {
            let SelectItem::Expr { expr, .. } = item else {
                continue;
            };
            let Some(name) = item.output_name() else {
                continue;
            };
            let Some(r) = self.resolve(expr, self.root, &mut Vec::new()) else {
                continue;
            };
            if let Some(wm) = watermark {
                if sqlutil::is_column(r.unnested())
                    && column_name(&r).is_some_and(|c| c.eq_ignore_ascii_case(wm))
                {
                    return Some(format!("DATE({name})"));
                }
            }
            if ppart.as_ref().is_some_and(|p| norm(&r) == norm(p))
                || truncation_of(&r, watermark.unwrap_or(""))
            {
                return Some(name);
            }
        }
        None
    }

    /// `(aligned, the partition expression over the parent)` or a blocker.
    fn partition(
        &self,
        partition_by: &str,
        parent_partition: Option<&str>,
        watermark: Option<&str>,
    ) -> Result<(bool, Expr), Blocker> {
        let pexpr = kumosql_sql::parse_expr(partition_by).map_err(|_| {
            self.B(
                "unresolved_partition",
                format!("the partition expression {partition_by} cannot be read"),
            )
        })?;
        let root = self.root_select().ok_or_else(|| {
            self.B(
                "unresolved_partition",
                format!(
                    "the partition column {partition_by} cannot be traced row by row to {}",
                    self.name
                ),
            )
        })?;
        let top: BTreeMap<String, &Expr> = root
            .projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::Expr { expr, .. } => p.output_name().map(|n| (n.to_lowercase(), expr)),
                _ => None,
            })
            .collect();
        if sqlutil::columns_of(&pexpr).is_empty() {
            return Err(self.B(
                "unresolved_partition",
                format!("the partition expression {partition_by} names no column"),
            ));
        }
        let mut over = pexpr.clone();
        let mut failure: Option<Blocker> = None;
        let _ = sqlutil::replace_columns(&mut over, &mut |c: &Expr| -> Result<Expr, ()> {
            let name = column_name(c).unwrap_or_default();
            let mut why: Why = Vec::new();
            let resolved = match top.get(&name.to_lowercase()) {
                Some(inner) => self.resolve(inner, self.root, &mut why),
                None => self.col(&ident(&name), self.root, &mut why),
            };
            resolved.ok_or_else(|| {
                failure = Some(if why.contains(&"other_table") {
                    self.B(
                        "partition_outside_parent",
                        format!(
                            "the partition column {name} comes from a table other than {}",
                            self.name
                        ),
                    )
                } else if why.contains(&"aggregate") {
                    self.B(
                        "unresolved_partition",
                        format!(
                            "the partition column {name} is computed by an aggregate or window"
                        ),
                    )
                } else {
                    self.B(
                        "unresolved_partition",
                        format!(
                            "the partition column {name} cannot be traced row by row to {}",
                            self.name
                        ),
                    )
                });
            })
        });
        if let Some(b) = failure {
            return Err(b);
        }
        let pcols: BTreeSet<String> = sqlutil::columns_of(&over)
            .into_iter()
            .filter_map(column_name)
            .map(|c| c.to_lowercase())
            .collect();
        let pnorm = norm(&over);
        let keyed = |keys: &[&'q Expr], sc: usize| -> bool {
            let mut have_cols = BTreeSet::new();
            let mut have_expr = false;
            for key in keys {
                let Some(r) = self.resolve(self.key_expr(key, sc), sc, &mut Vec::new()) else {
                    continue;
                };
                have_expr |= norm(&r) == pnorm;
                if sqlutil::is_column(r.unnested()) {
                    if let Some(n) = column_name(&r) {
                        have_cols.insert(n.to_lowercase());
                    }
                }
            }
            have_expr || pcols.is_subset(&have_cols)
        };
        for &sc in &self.reading {
            let Some(s) = self.scopes[sc].select else {
                continue;
            };
            if s.group_by.is_some() {
                if !keyed(&self.group_keys_of(s, sc), sc) {
                    return Err(self.B(
                        "group_not_keyed",
                        format!("GROUP BY does not include the partition column ({partition_by})"),
                    ));
                }
            } else if let Some(agg) = global_aggregate(s) {
                return Err(self.B(
                    "aggregate_without_key",
                    format!(
                        "aggregate without a partition key: {} over all of {} with no GROUP BY",
                        show(agg),
                        self.name
                    ),
                ));
            }
            for (f, spec) in own_windows(s) {
                let partition = window_partition(spec, s);
                if !keyed(&partition, sc) {
                    return Err(self.window_blocker(f, &partition));
                }
            }
            if s.distinct && !keyed(&Self::projection_exprs(s), sc) {
                return Err(self.B(
                    "distinct_not_keyed",
                    "SELECT DISTINCT does not include the partition column",
                ));
            }
            if let Some(b) = self.nullable(sc) {
                return Err(b);
            }
        }
        let ppart = parent_partition.and_then(|p| kumosql_sql::parse_expr(p).ok());
        let aligned = ppart.as_ref().is_some_and(|p| pnorm == norm(p))
            || (over_watermark(&over, watermark)
                && ppart.as_ref().is_none_or(|p| over_watermark(p, watermark)));
        Ok((aligned, over))
    }

    /// Output names of the outermost GROUP BY's keys over the parent: `Some([])` with no GROUP
    /// BY, `None` when a key is not kept.
    fn merge_key(&self) -> Option<Vec<String>> {
        let groups: Vec<usize> = self
            .reading
            .iter()
            .copied()
            .filter(|i| self.scopes[*i].select.is_some_and(|s| s.group_by.is_some()))
            .collect();
        let Some(&scope) = groups.last() else {
            return Some(Vec::new());
        };
        let root = self.root_select()?;
        let mut outputs: BTreeMap<String, String> = BTreeMap::new();
        for item in &root.projection {
            if let SelectItem::Expr { expr, .. } = item {
                if let (Some(r), Some(name)) = (
                    self.resolve(expr, self.root, &mut Vec::new()),
                    item.output_name(),
                ) {
                    outputs.entry(norm(&r)).or_insert(name);
                }
            }
        }
        let s = self.scopes[scope].select?;
        let mut names: Vec<String> = Vec::new();
        for key in self.group_keys_of(s, scope) {
            let r = self.resolve(key, scope, &mut Vec::new())?;
            let name = outputs.get(&norm(&r))?;
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        Some(names)
    }

    /// Parent column (lower case) -> output name, for output columns that pass a parent column
    /// through.
    fn exposed(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let Some(root) = self.root_select() else {
            return out;
        };
        for item in &root.projection {
            if let SelectItem::Expr { expr, .. } = item {
                if let (Some(r), Some(name)) = (
                    self.resolve(expr, self.root, &mut Vec::new()),
                    item.output_name(),
                ) {
                    if sqlutil::is_column(r.unnested()) {
                        if let Some(c) = column_name(&r) {
                            out.entry(c.to_lowercase()).or_insert(name);
                        }
                    }
                }
            }
        }
        out
    }

    /// A `ROW_NUMBER() ... = 1` keeps one row per window partition somewhere in the query.
    fn dedup_filtered(&self) -> bool {
        fn row_number(e: &Expr) -> bool {
            matches!(e.unnested(), Expr::Function(f) if f.over.is_some() && f.upper_name() == "ROW_NUMBER")
        }
        let mut numbered: BTreeSet<String> = BTreeSet::new();
        self.query.walk_selects(|s| {
            for item in &s.projection {
                if let SelectItem::Expr {
                    expr,
                    alias: Some(a),
                } = item
                {
                    if row_number(expr) {
                        numbered.insert(a.value.to_lowercase());
                    }
                }
            }
        });
        let mut found = false;
        self.query.walk_exprs(|e| {
            if let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = e
            {
                for (a, b) in [(left, right), (right, left)] {
                    if matches!(a.unnested(), Expr::Literal(Literal::Int(n)) if n == "1")
                        && (row_number(b)
                            || (sqlutil::is_column(b.unnested())
                                && column_name(b)
                                    .is_some_and(|c| numbered.contains(&c.to_lowercase()))))
                    {
                        found = true;
                    }
                }
            }
        });
        found
    }

    // ---- keyed pattern, with a merge key Dataform can use

    /// `(parent key column, merge key)` or a blocker.
    fn keyed(&self, parent_key: Option<&str>) -> Result<(String, Vec<String>), Blocker> {
        let mut constraints: Vec<(&'static str, String, BTreeSet<String>)> = Vec::new();
        for &sc in &self.reading {
            let Some(s) = self.scopes[sc].select else {
                continue;
            };
            if s.group_by.is_some() {
                let keys = group_keys(s);
                constraints.push((
                    "group_not_keyed",
                    format!(
                        "GROUP BY {}",
                        keys.iter().map(|g| show(g)).collect::<Vec<_>>().join(", ")
                    ),
                    self.keyset(&self.group_keys_of(s, sc), sc),
                ));
            } else if let Some(agg) = global_aggregate(s) {
                return Err(self.B("aggregate_without_key", format!("aggregate without a partition key: {} over all of {} with no GROUP BY, so any change rewrites the one result row", show(agg), self.name)));
            }
            for (f, spec) in own_windows(s) {
                let partition = window_partition(spec, s);
                if partition.is_empty() {
                    return Err(self.window_blocker(f, &partition));
                }
                constraints.push((
                    "window_not_keyed",
                    show_function(f),
                    self.keyset(&partition, sc),
                ));
            }
            if s.distinct {
                constraints.push((
                    "distinct_not_keyed",
                    "SELECT DISTINCT".into(),
                    self.keyset(&Self::projection_exprs(s), sc),
                ));
            }
            if let Some(b) = self.nullable(sc) {
                return Err(b);
            }
        }
        let exposed = self.exposed();
        let mut keys: BTreeSet<String> = exposed.keys().cloned().collect();
        for (code, what, keyset) in &constraints {
            if keys.is_disjoint(keyset) {
                if *code == "window_not_keyed" {
                    return Err(self.B(code, format!("{what} is partitioned by columns that are not a column of {} kept in the output", self.name)));
                }
                return Err(self.B(
                    code,
                    format!(
                        "{what} is not keyed by a column of {} that is kept in the output",
                        self.name
                    ),
                ));
            }
            keys = keys.intersection(keyset).cloned().collect();
        }
        let pk = parent_key.map(str::to_lowercase);
        let grouped = constraints.iter().any(|(c, _, _)| *c == "group_not_keyed");
        if constraints.is_empty() || (!grouped && !self.dedup_filtered()) {
            // Rows are kept one by one (windows add values, not rows): a merge needs the parent's
            // unique key.
            let Some(pk) = pk.filter(|k| exposed.contains_key(k)) else {
                return Err(self.B("no_unique_key", format!("rows of {} are kept one by one, and no unique key of {} is in the output to merge on", self.name, self.name)));
            };
            if !constraints.is_empty() && !keys.contains(&pk) {
                return Err(self.B(
                    "window_not_keyed",
                    format!(
                        "the windows over {} are not partitioned by its key {}",
                        self.name,
                        parent_key.unwrap_or("")
                    ),
                ));
            }
            let merge = vec![exposed[&pk].clone()];
            return Ok((pk, merge));
        }
        let key = match pk.filter(|k| keys.contains(k)) {
            Some(k) => k,
            None => keys.iter().next().cloned().unwrap_or_default(),
        };
        if grouped {
            return match self.merge_key() {
                Some(merge) if !merge.is_empty() => Ok((key, merge)),
                _ => Err(self.B(
                    "no_unique_key",
                    "a GROUP BY key is not in the output, so the rows have no key to merge on",
                )),
            };
        }
        let merge = vec![exposed.get(&key).cloned().unwrap_or_else(|| key.clone())];
        Ok((key, merge))
    }

    // ---- outer-join pattern

    /// `(detail, parent join column, merge key, preserved table)` or a blocker.
    fn outer_join(
        &self,
        actions: &IndexMap<String, Action>,
    ) -> Result<(String, String, Vec<String>, String), Blocker> {
        let p = &self.name;
        let no = |reason: &str| {
            self.B(
                "nullable_side",
                format!("{p} is on the nullable side of an outer join, but {reason}"),
            )
        };
        let Some(t) = self.root_select().filter(|_| self.scopes.len() == 1) else {
            return Err(no("the query has CTEs or subqueries"));
        };
        for (present, k) in [
            (t.group_by.is_some(), "GROUP"),
            (t.having.is_some(), "HAVING"),
            (t.qualify.is_some(), "QUALIFY"),
            (t.distinct, "DISTINCT"),
        ] {
            if present {
                return Err(no(&format!("it has {k}, which is not row by row")));
            }
        }
        if select_exprs(t)
            .iter()
            .any(|e| sqlutil::has_window(e) || sqlutil::has_aggregate(e))
        {
            return Err(no("it has an aggregate or window function"));
        }
        let srcs = &self.scopes[self.root].sources;
        let side = |s: &Source| match s.join {
            Some(JoinKind::Left) => "LEFT",
            Some(JoinKind::Right) => "RIGHT",
            Some(JoinKind::Full) => "FULL",
            _ => "",
        };
        let Some(pidx) = srcs
            .iter()
            .position(|s| matches!(&s.src, Src::Table(n) if n.to_lowercase() == self.parent))
        else {
            return Err(no("it is read inside a subquery"));
        };
        let palias = srcs[pidx].alias.clone();
        if srcs.iter().any(|s| side(s) == "FULL") {
            return Err(no("the join is a FULL join"));
        }
        let (join, candidates): (&Source, Vec<&Source>) = if pidx > 0 && side(&srcs[pidx]) == "LEFT"
        {
            if srcs.iter().any(|s| side(s) == "RIGHT") {
                return Err(no("LEFT and RIGHT joins are mixed"));
            }
            (&srcs[pidx], srcs[..pidx].iter().collect())
        } else if pidx == 0 && srcs.len() > 1 && side(&srcs[1]) == "RIGHT" {
            if srcs[2..].iter().any(|s| side(s) == "RIGHT") {
                return Err(no("there are several RIGHT joins"));
            }
            (&srcs[1], vec![&srcs[1]])
        } else {
            return Err(no(
                "it is not the nullable side of a single LEFT or RIGHT join",
            ));
        };
        let tables: Vec<&Source> = candidates
            .into_iter()
            .filter(|s| matches!(s.src, Src::Table(_)))
            .collect();
        let table_of = |alias: &str| tables.iter().find(|s| s.alias.eq_ignore_ascii_case(alias));
        let mut pairs: Vec<(String, String, String)> = Vec::new();
        match join.constraint {
            Some(JoinConstraint::Using(columns)) if tables.len() == 1 => {
                for u in columns {
                    pairs.push((tables[0].alias.clone(), u.value.clone(), u.value.clone()));
                }
            }
            Some(JoinConstraint::On(on)) => {
                for c in sqlutil::split_and(on) {
                    let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } = c
                    else {
                        continue;
                    };
                    let (Some((lq, ln)), Some((rq, rn))) = (
                        self.qualified(self.root, left),
                        self.qualified(self.root, right),
                    ) else {
                        continue;
                    };
                    if rq.eq_ignore_ascii_case(&palias) && table_of(&lq).is_some() {
                        pairs.push((lq, ln, rn));
                    } else if lq.eq_ignore_ascii_case(&palias) && table_of(&rq).is_some() {
                        pairs.push((rq, rn, ln));
                    }
                }
            }
            _ => {}
        }
        if pairs.is_empty() {
            return Err(no("no equality joins it to a base table"));
        }
        let first = pairs[0].0.clone();
        pairs.retain(|x| x.0.eq_ignore_ascii_case(&first));
        if pairs.len() != 1 {
            return Err(no("it is joined on more than one column"));
        }
        let (pa, a_col, b_col) = pairs.remove(0);
        let preserved = table_of(&pa).expect("a candidate table");
        let preserved_name = match &preserved.src {
            Src::Table(n) => n.clone(),
            _ => pa.clone(),
        };
        let pi = srcs
            .iter()
            .position(|s| s.alias.eq_ignore_ascii_case(&pa))
            .unwrap_or(0);
        if pidx != 0
            && ((pi > 0 && !side(&srcs[pi]).is_empty())
                || srcs[pi + 1..].iter().any(|s| side(s) == "RIGHT"))
        {
            return Err(no(&format!(
                "the preserved table {preserved_name} is itself null-extended"
            )));
        }
        let mut outputs: BTreeMap<String, String> = BTreeMap::new();
        let mut star = false;
        for item in &t.projection {
            match item {
                SelectItem::QualifiedWildcard { qualifier, .. }
                    if column_name(qualifier).is_some_and(|q| q.eq_ignore_ascii_case(&pa)) =>
                {
                    star = true
                }
                SelectItem::Expr { expr, .. } => {
                    if let (Some((q, n)), Some(out)) =
                        (self.qualified(self.root, expr), item.output_name())
                    {
                        if q.eq_ignore_ascii_case(&pa) && sqlutil::is_column(expr.unnested()) {
                            outputs.entry(n.to_lowercase()).or_insert(out);
                        }
                    }
                }
                _ => {}
            }
        }
        let detail = format!(
            "recompute the rows whose {preserved_name}.{a_col} matches a changed {p}.{b_col}"
        );
        let info = actions
            .get(&preserved_name.to_lowercase())
            .cloned()
            .unwrap_or_else(|| Action::source(&preserved_name));
        let fact_key = if info.unique_key.len() == 1 {
            info.unique_key[0].clone()
        } else {
            "id".to_string()
        };
        let merge_out = outputs
            .get(&fact_key.to_lowercase())
            .cloned()
            .or_else(|| star.then(|| fact_key.clone()));
        let Some(merge_out) = merge_out else {
            return Err(self.B("no_unique_key", format!("no unique key of the preserved table {preserved_name} ({fact_key}) is in the output to merge the recomputed rows on")));
        };
        Ok((detail, b_col, vec![merge_out], preserved_name))
    }

    /// `(source alias, column)` of a column reference in `scope`.
    fn qualified(&self, scope: usize, e: &Expr) -> Option<(String, String)> {
        if !sqlutil::is_column(e.unnested()) {
            return None;
        }
        let (q, name) = self.split_column(scope, e)?;
        let src = self.source_of(scope, q.as_deref(), &name)?;
        Some((src.alias.clone(), name))
    }
}

// --------------------------------------------------------------------------- one table

fn not_analysed(why: &str) -> Blocker {
    Blocker {
        code: "not_analysed".into(),
        message: format!("the query could not be analysed: {why}"),
        fix: String::new(),
    }
}

fn schema_of(
    parents: &[Action],
    source_schema: Option<&SourceSchema>,
) -> BTreeMap<String, BTreeSet<String>> {
    parents
        .iter()
        .filter_map(|p| {
            let cols = known_columns(p, source_schema);
            (!cols.is_empty()).then(|| {
                (
                    p.name.to_lowercase(),
                    cols.iter().map(|(c, _)| c.to_lowercase()).collect(),
                )
            })
        })
        .collect()
}

fn edge(
    action: &Action,
    query: &Query,
    parent: &Action,
    actions: &IndexMap<String, Action>,
    schema: &BTreeMap<String, BTreeSet<String>>,
    overrides: Option<&SourceSchema>,
) -> EdgeFit {
    let q = match Analysis::new(query, &parent.name, schema) {
        Ok(q) => q,
        Err(why) => {
            return EdgeFit {
                blockers: vec![not_analysed(&why)],
                ..EdgeFit::new(&parent.name)
            }
        }
    };
    let columns = known_columns(parent, overrides);
    let read = q.read_columns();
    let (watermark, wbasis) = watermark_of(parent, &columns, &read);
    let (key, kbasis) = parent_key(parent, &columns, &read);
    let base = EdgeFit {
        watermark: watermark.clone(),
        watermark_basis: wbasis,
        ..EdgeFit::new(&parent.name)
    };
    let (mut fit, mut blockers) = match q.shape() {
        Some(b) => (base.clone(), vec![b]),
        None => patterns(&q, action, parent, actions, key.as_deref(), &kbasis, &base),
    };
    if watermark.is_none() {
        blockers.push(blocker("no_watermark", format!("source has no watermark column: {} has no partitionBy and no TIMESTAMP column, so an incremental run cannot tell new rows from old", parent.name), &parent.name));
    }
    fit.blockers = blockers;
    fit
}

fn patterns(
    q: &Analysis,
    action: &Action,
    parent: &Action,
    actions: &IndexMap<String, Action>,
    key: Option<&str>,
    kbasis: &str,
    base: &EdgeFit,
) -> (EdgeFit, Vec<Blocker>) {
    let wm = base.watermark.as_deref();
    let (partition, suggested) = match &action.partition_by {
        Some(p) => (Some(p.clone()), false),
        None => {
            let found = q.aligned_partition(parent.partition_by.as_deref(), wm);
            let suggested = found.is_some();
            (found, suggested)
        }
    };
    let mut tried: Vec<Blocker> = Vec::new();
    if let Some(partition) = partition.filter(|p| !p.is_empty()) {
        match q.partition(&partition, parent.partition_by.as_deref(), wm) {
            Err(b) => tried.push(b),
            Ok((aligned, over)) => {
                let Some(mut merge) = q.merge_key() else {
                    return (base.clone(), vec![q.B("no_unique_key", "a GROUP BY expression is not in the output, so the rewritten partitions have no key to merge on")]);
                };
                let exposed = q.exposed();
                let mut notes = Vec::new();
                let mut keyed_by: Option<String> = None;
                if merge.is_empty() {
                    if let Some(k) = key.filter(|k| exposed.contains_key(&k.to_lowercase())) {
                        merge = vec![exposed[&k.to_lowercase()].clone()];
                        keyed_by = Some(k.to_string());
                    }
                }
                let windowed = q.reading.iter().any(|i| {
                    q.scopes[*i]
                        .select
                        .is_some_and(|s| select_exprs(s).iter().any(|e| sqlutil::has_window(e)))
                });
                let distinct = q
                    .reading
                    .iter()
                    .any(|i| q.scopes[*i].select.is_some_and(|s| s.distinct));
                if merge.is_empty() && (windowed || distinct) {
                    return (base.clone(), vec![q.B("no_unique_key", format!("window or DISTINCT values change within a partition, and no unique key of {} is in the output to merge the rewritten rows on", parent.name))]);
                }
                if merge.is_empty()
                    && q.reading.iter().any(|i| {
                        q.scopes[*i]
                            .select
                            .is_some_and(|s| global_aggregate(s).is_some())
                    })
                {
                    return (
                        base.clone(),
                        vec![q.B(
                            "no_unique_key",
                            "aggregated rows need a key to merge the rewritten partitions on",
                        )],
                    );
                }
                if merge.is_empty() {
                    notes.push(format!("appends: assumes {} only gains rows; declare uniqueKey on it if rows are updated", parent.name));
                }
                let over_sql = show(&over);
                let (pattern, detail) = if aligned {
                    ("partition_aligned", format!("partition by {partition}, which is {over_sql} of {}: a run rewrites only the newest partitions", parent.name))
                } else {
                    ("partition_other_column", format!("partition by {partition}, which is {over_sql} of {}, not its partition or watermark: a run rewrites the partitions the changed rows fall in, old and new", parent.name))
                };
                return (
                    EdgeFit {
                        pattern: Some(pattern.into()),
                        detail,
                        partition: Some(partition),
                        partition_suggested: suggested,
                        unique_key: merge,
                        key_basis: if keyed_by.is_some() {
                            kbasis.to_string()
                        } else {
                            String::new()
                        },
                        key: keyed_by,
                        notes,
                        ..base.clone()
                    },
                    Vec::new(),
                );
            }
        }
    }
    let result = match q.keyed(key) {
        Ok((column, merge)) => {
            let detail = format!(
                "recompute only the {}.{column} values that changed, merge on {}",
                parent.name,
                merge.join(", ")
            );
            let key_basis = if key.is_some_and(|k| k.to_lowercase() == column) {
                kbasis.to_string()
            } else {
                "group or window key".to_string()
            };
            return (
                EdgeFit {
                    pattern: Some("keyed_merge".into()),
                    detail,
                    partition: action.partition_by.clone(),
                    unique_key: merge,
                    key: Some(column),
                    key_basis,
                    ..base.clone()
                },
                Vec::new(),
            );
        }
        Err(b) => b,
    };
    let result = if result.code == "nullable_side" {
        match q.outer_join(actions) {
            Ok((detail, column, merge, preserved)) => {
                return (
                    EdgeFit {
                        pattern: Some("outer_join_dimension".into()),
                        detail,
                        partition: action.partition_by.clone(),
                        unique_key: merge,
                        key: Some(column),
                        key_basis: "join column".into(),
                        preserved: Some(preserved),
                        ..base.clone()
                    },
                    Vec::new(),
                );
            }
            Err(b) => b,
        }
    } else {
        result
    };
    let mut blockers: Vec<Blocker> = tried
        .into_iter()
        .filter(|b| b.code != result.code)
        .collect();
    blockers.push(result);
    (base.clone(), blockers)
}

fn is_random(f: &Function) -> bool {
    matches!(
        sqlutil::base_function_name(f).as_str(),
        "RAND" | "GENERATE_UUID"
    )
}

fn is_clock(f: &Function) -> bool {
    matches!(
        sqlutil::base_function_name(f).as_str(),
        "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_DATETIME" | "CURRENT_TIME"
    )
}

fn query_blockers(q: &Query) -> (Vec<Blocker>, Vec<String>) {
    let mut blockers = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut random: Option<Expr> = None;
    let mut clocks: Vec<Expr> = Vec::new();
    q.walk_exprs(|e| {
        if let Expr::Function(f) = e {
            if is_random(f) && random.is_none() {
                random = Some(e.clone());
            }
            if is_clock(f) {
                clocks.push(e.clone());
            }
        }
    });
    if let Some(r) = random {
        blockers.push(blocker(
            "nondeterministic",
            format!("the query is not deterministic: {}", show(&r)),
            "",
        ));
    }
    // A clock that is itself an output column's value is an audit column.
    let mut audit: Vec<(Expr, String)> = Vec::new();
    q.walk_selects(|s| {
        for item in &s.projection {
            if let SelectItem::Expr {
                expr,
                alias: Some(a),
            } = item
            {
                if matches!(expr, Expr::Function(f) if is_clock(f)) {
                    audit.push((expr.clone(), a.value.clone()));
                }
            }
        }
    });
    for clock in clocks {
        if let Some(i) = audit.iter().position(|(e, _)| *e == clock) {
            let (_, alias) = audit.remove(i);
            let note = format!("{alias} is the run's clock: an audit column; name it in ignore_columns when you check the conversion");
            if !notes.contains(&note) {
                notes.push(note);
            }
        } else {
            blockers.push(blocker(
                "nondeterministic",
                format!(
                    "the result depends on when it runs: {} outside an output column",
                    show(&clock)
                ),
                "",
            ));
            break;
        }
    }
    (blockers, notes)
}

fn parents_of(q: &Query, target: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in q.referenced_tables() {
        if t.name.is_empty() || t.name.eq_ignore_ascii_case(target) || out.contains(&t.name) {
            continue;
        }
        out.push(t.name);
    }
    out
}

/// The advice for one `type: "table"` action (see the module docs).
pub fn advise_table(
    action: &Action,
    actions: &IndexMap<String, Action>,
    source_schema: Option<&SourceSchema>,
    table_bytes: Option<&BTreeMap<String, f64>>,
    assumptions: &CostAssumptions,
) -> FitAdvice {
    let mut advice = FitAdvice {
        model: action.name.clone(),
        path: action.path.clone(),
        status: "no_suggestion".into(),
        edges: Vec::new(),
        blockers: Vec::new(),
        notes: Vec::new(),
        check: None,
        cost: None,
    };
    if !action.error.is_empty() {
        advice.notes.push(format!("not analysed: {}", action.error));
        return advice;
    }
    let tree = match kumosql_sql::parse_query(&action.sql) {
        Ok(tree) => tree,
        Err(e) => {
            let first: String = e
                .to_string()
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            advice
                .notes
                .push(format!("not analysed: the SQL does not parse ({first})"));
            return advice;
        }
    };
    let names = parents_of(&tree, &action.name);
    if names.is_empty() {
        advice
            .notes
            .push("reads no table, so there is nothing to follow incrementally".into());
        return advice;
    }
    let (blockers, notes) = query_blockers(&tree);
    advice.blockers = blockers;
    advice.notes = notes;
    let parents: Vec<Action> = names
        .iter()
        .map(|n| {
            actions
                .get(&n.to_lowercase())
                .cloned()
                .unwrap_or_else(|| Action::source(n))
        })
        .collect();
    let schema = schema_of(&parents, source_schema);
    advice.edges = parents
        .iter()
        .map(|p| edge(action, &tree, p, actions, &schema, source_schema))
        .collect();
    let fitting = advice.edges.iter().filter(|e| e.fits()).count();
    if !advice.blockers.is_empty() || fitting == 0 {
        advice.status = "blocked".into();
    } else if fitting == advice.edges.len() {
        advice.status = "candidate".into();
    } else {
        advice.status = "partial".into();
        let others = advice
            .edges
            .iter()
            .filter(|e| !e.fits())
            .map(|e| e.parent.clone())
            .collect::<Vec<_>>()
            .join(", ");
        advice.notes.push(format!("whenever {others} changes the table still needs a full refresh (proof rule R6 covers an append over joins only while the joined tables never change)"));
    }
    if advice.status == "candidate" {
        advice.check = Some(check(action, &advice.edges, source_schema));
        if let Some(sizes) = table_bytes {
            advice.cost = Some(run_cost(
                action,
                &advice.edges,
                &parents,
                sizes,
                assumptions,
            ));
        }
    }
    advice
}

// --------------------------------------------------------------------------- the sketch and its proof rule

const SEARCH_ONLY: &str = "once converted, incremental-report can only search for counterexamples, which is bounded evidence, not a proof";

fn check(action: &Action, edges: &[EdgeFit], source_schema: Option<&SourceSchema>) -> Json {
    let none = |message: String, sketch: Json| json!({"checkable": false, "sketch": sketch, "rules": {}, "message": message});
    if edges.len() != 1 {
        return none(
            format!(
                "the table reads several tables, so there is no sketch to check: {SEARCH_ONLY}"
            ),
            Json::Null,
        );
    }
    let edge = &edges[0];
    let Some(sketch) = sketch(action, edge) else {
        return none(
            format!("no proof rule covers this shape: {SEARCH_ONLY}"),
            Json::Null,
        );
    };
    let model = IncrementalModel {
        target: action.name.clone(),
        full_sql: sketch.full_sql.clone(),
        incremental_sql: sketch.incremental_sql.clone(),
        unique_key: sketch.unique_key.clone(),
        ..IncrementalModel::default()
    };
    let overrides: BTreeMap<String, Vec<(String, String)>> =
        source_schema.cloned().unwrap_or_default();
    let sources = incremental::infer_sources(&model, &overrides);
    let mut rules = serde_json::Map::new();
    for (contract, kinds) in CONTRACTS.iter() {
        let kinds: BTreeSet<String> = kinds.iter().map(|k| k.to_string()).collect();
        if let Some(verdict) = incremental::prove(&model, &sources, &kinds, None) {
            rules.insert(contract.to_string(), json!(verdict.rule));
        }
    }
    let mut config = "type: \"incremental\"".to_string();
    if !sketch.unique_key.is_empty() {
        config.push_str(&format!(
            ", uniqueKey: [{}]",
            sketch
                .unique_key
                .iter()
                .map(|k| json!(k).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(p) = &edge.partition {
        config.push_str(&format!(", bigquery: {{ partitionBy: {} }}", json!(p)));
    }
    let shown = json!({
        "config": config,
        "incremental_condition": sketch.condition.replace("{self}", SELF),
        "steps": sketch.steps,
    });
    if !rules.is_empty() {
        let named = rules
            .iter()
            .map(|(c, r)| format!("{} under {c}", r.as_str().unwrap_or("")))
            .collect::<Vec<_>>()
            .join("; ");
        let message = format!("checkable with incremental-report once converted: on the sources incremental-report would infer, {named} applies to this sketch. Run incremental-report on your converted model; that is the check");
        return json!({"checkable": true, "sketch": shown, "rules": rules, "message": message});
    }
    none(format!("no proof rule applies to this sketch on the sources incremental-report would infer (it takes a column named id as a source's key and the first *_at or ts column it reads as its event time; --source-schema sets the columns): {SEARCH_ONLY}"), shown)
}

struct Sketch {
    full_sql: String,
    incremental_sql: String,
    /// Names the table itself as `{self}`.
    condition: String,
    unique_key: Vec<String>,
    steps: Vec<String>,
}

fn row_wise(q: &Query, s: &Select) -> bool {
    q.with.is_none()
        && q.limit.is_none()
        && !s.distinct
        && s.group_by.is_none()
        && s.having.is_none()
        && s.qualify.is_none()
        && s.from.len() == 1
        && s.from[0].joins.is_empty()
        && matches!(s.from[0].relation, TableFactor::Table { .. })
        && !select_exprs(s).iter().any(|e| {
            sqlutil::has_aggregate(e) || sqlutil::has_window(e) || sqlutil::has_subquery(e)
        })
}

/// The output name under which `column` is selected unchanged.
fn projected_as(s: &Select, column: &str) -> Option<String> {
    for item in &s.projection {
        match item {
            SelectItem::Wildcard(_) => return Some(column.to_string()),
            SelectItem::Expr { expr, .. }
                if sqlutil::is_column(expr.unnested())
                    && column_name(expr).is_some_and(|c| c.eq_ignore_ascii_case(column)) =>
            {
                return item.output_name();
            }
            _ => {}
        }
    }
    None
}

fn with_condition(q: &Query, condition: &str, target: &str) -> Option<Query> {
    let cond = kumosql_sql::parse_expr(&condition.replace("{self}", target)).ok()?;
    let mut out = q.clone();
    let SetExpr::Select(s) = &mut out.body else {
        return None;
    };
    s.where_clause = Some(match s.where_clause.take() {
        None => cond,
        Some(w) => {
            let w = if matches!(
                w.unnested(),
                Expr::BinaryOp {
                    op: BinaryOperator::Or,
                    ..
                }
            ) {
                Expr::Nested(Box::new(w))
            } else {
                w
            };
            Expr::binary(w, BinaryOperator::And, cond)
        }
    });
    Some(out)
}

fn sql_of(q: &Query) -> String {
    kumosql_sql::printer::query_to_sql_compact(q)
}

/// `(full SQL, incremental SQL, condition, uniqueKey, steps)` for the shapes with a plain
/// Dataform rendering.
fn sketch(action: &Action, edge: &EdgeFit) -> Option<Sketch> {
    let full = kumosql_sql::parse_query(&action.sql).ok()?;
    if full.with.is_some() || !full.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &full.body else {
        return None;
    };
    let wm = edge.watermark.clone()?;
    let target = &action.name;
    let mut steps = Vec::new();
    let source = match s.from.first().map(|f| &f.relation) {
        Some(TableFactor::Table { name, .. }) => name.clone(),
        _ => return None,
    };
    let pattern = edge.pattern.as_deref().unwrap_or("");
    if row_wise(&full, s)
        && matches!(
            pattern,
            "partition_aligned" | "partition_other_column" | "keyed_merge"
        )
    {
        let out = projected_as(s, &wm)?;
        let condition = format!("{wm} > COALESCE((SELECT MAX({out}) FROM {{self}}), {OLD})");
        let incremental = with_condition(&full, &condition, target)?;
        return Some(Sketch {
            full_sql: sql_of(&full),
            incremental_sql: sql_of(&incremental),
            condition,
            unique_key: edge.unique_key.clone(),
            steps,
        });
    }
    let keys = group_keys(s);
    let order_free = |e: &Expr| -> bool {
        let mut ok = true;
        sqlutil::walk(e, &mut |n| {
            if let Expr::Function(f) = n {
                if sqlutil::is_aggregate_call(f)
                    && !matches!(
                        sqlutil::base_function_name(f).as_str(),
                        "SUM" | "COUNT" | "MAX" | "MIN" | "AVG" | "COUNTIF"
                    )
                {
                    ok = false;
                }
            }
        });
        ok
    };
    let plain = matches!(&s.group_by, Some(GroupBy::Items(items)) if items.len() == 1)
        && keys.len() == 1
        && s.from.len() == 1
        && s.from[0].joins.is_empty()
        && s.having.is_none()
        && s.qualify.is_none()
        && !s.distinct
        && full.limit.is_none()
        && !select_exprs(s)
            .iter()
            .any(|e| sqlutil::has_window(e) || sqlutil::has_subquery(e))
        && select_exprs(s).iter().all(|e| order_free(e));
    if !plain {
        return None;
    }
    let mut g = keys[0].clone();
    if let Expr::Literal(Literal::Int(n)) = g.unnested() {
        let i = n.parse::<usize>().ok()?.checked_sub(1)?;
        match s.projection.get(i)? {
            SelectItem::Expr { expr, .. } => g = expr.clone(),
            _ => return None,
        }
    }
    let mut newest: Option<String> = s.projection.iter().find_map(|item| match item {
        SelectItem::Expr {
            expr: Expr::Function(f),
            alias: Some(a),
        } if f.upper_name() == "MAX"
            && f.over.is_none()
            && matches!(f.args.as_slice(), [FunctionArg::Expr(c)] if sqlutil::is_column(c.unnested()) && column_name(c).is_some_and(|n| n.eq_ignore_ascii_case(&wm))) =>
        {
            Some(a.value.clone())
        }
        _ => None,
    });
    if sqlutil::is_column(g.unnested()) && pattern == "keyed_merge" {
        let mut full = full.clone();
        if newest.is_none() {
            let name = format!("{wm}_max");
            if let SetExpr::Select(s) = &mut full.body {
                s.projection.push(SelectItem::Expr {
                    expr: Expr::function("MAX", vec![ident(&wm)]),
                    alias: Some(Ident::new(&name)),
                });
            }
            steps.push(format!(
                "add MAX({wm}) AS {name} to the output: the run finds where it left off from it"
            ));
            newest = Some(name);
        }
        let name = column_name(&g)?;
        let table = kumosql_sql::printer::object_name_to_sql(&source);
        let condition = format!(
            "{name} IN (SELECT {name} FROM {table} WHERE {wm} >= COALESCE((SELECT MAX({}) FROM {{self}}), {OLD}))",
            newest.unwrap_or_default()
        );
        let incremental = with_condition(&full, &condition, target)?;
        return Some(Sketch {
            full_sql: sql_of(&full),
            incremental_sql: sql_of(&incremental),
            condition,
            unique_key: vec![name],
            steps,
        });
    }
    let g_sql = kumosql_sql::expr_to_sql(&g);
    let out = s.projection.iter().find_map(|item| match item {
        SelectItem::Expr { expr, .. } if kumosql_sql::expr_to_sql(expr) == g_sql => {
            item.output_name()
        }
        _ => None,
    });
    if let Some(out) = out {
        if truncation_of(&g, &wm) && pattern == "partition_aligned" {
            let condition = format!(
                "{g_sql} >= COALESCE((SELECT MAX({out}) FROM {{self}}), DATE '1970-01-01')"
            );
            let incremental = with_condition(&full, &condition, target)?;
            steps.push(format!(
                "each run rebuilds the newest {out} and every later one, merged on {out}"
            ));
            return Some(Sketch {
                full_sql: sql_of(&full),
                incremental_sql: sql_of(&incremental),
                condition,
                unique_key: vec![out],
                steps,
            });
        }
    }
    None
}

// --------------------------------------------------------------------------- cost

/// A number the way Python's `{:g}` writes it (six significant digits, no trailing zeros).
fn fmt_g(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if !v.is_finite() {
        return format!("{v}");
    }
    let exp = v.abs().log10().floor() as i32;
    if !(-4..6).contains(&exp) {
        let text = format!("{:.5e}", v);
        let (mantissa, power) = text.split_once('e').unwrap_or((&text, "0"));
        let mantissa = if mantissa.contains('.') {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };
        let power: i32 = power.parse().unwrap_or(0);
        return format!(
            "{mantissa}e{}{:02}",
            if power < 0 { '-' } else { '+' },
            power.abs()
        );
    }
    let decimals = (5 - exp).max(0) as usize;
    let text = format!("{:.*}", decimals, v);
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

fn share(pattern: &str, a: &CostAssumptions) -> f64 {
    match pattern {
        "partition_aligned" => a.changed_fraction,
        "partition_other_column" => a.changed_fraction * a.late_spread + a.changed_fraction,
        _ => a.changed_fraction * a.key_span + a.changed_fraction,
    }
}

/// Bytes scanned per run, full rebuild against the suggested incremental run, with every basis
/// kept apart.
///
/// `estimate`: a parent with a pattern is read over the share of it the pattern touches
/// (`changed_fraction`, widened by `late_spread` or `key_span`), but in full when it declares no
/// `partitionBy` (BigQuery prunes a filtered read only by partition); a merge also reads the table
/// itself; every table referenced bills at least 10 MiB. Table bytes stand in for the bytes of the
/// columns read. `upper_bound`: a rebuild bills at most its tables' bytes and an incremental run
/// at least 10 MiB per table it references. `measured`: always `null` here.
pub fn run_cost(
    action: &Action,
    edges: &[EdgeFit],
    parents: &[Action],
    table_bytes: &BTreeMap<String, f64>,
    assumptions: &CostAssumptions,
) -> Json {
    let sizes: BTreeMap<String, f64> = table_bytes
        .iter()
        .map(|(k, v)| (k.to_lowercase(), *v))
        .collect();
    let unit = DEFAULT_UNIT;
    let missing: Vec<&str> = parents
        .iter()
        .filter(|p| !sizes.contains_key(&p.name.to_lowercase()))
        .map(|p| p.name.as_str())
        .collect();
    if !missing.is_empty() {
        return json!({
            "unit": unit, "per": "run", "full_rebuild": null, "incremental_run": null,
            "saving": {"estimate": null, "upper_bound": null, "measured": null},
            "notes": [format!("no figures: the bytes of {} are unknown (give them in --table-bytes)", missing.join(", "))],
        });
    }
    let mut caveats: Vec<String> = assumptions
        .items()
        .iter()
        .map(|(k, v)| format!("assumes {k}={}", fmt_g(*v)))
        .collect();
    caveats.push("table bytes stand in for the bytes of the columns read, on both sides".into());
    let full: f64 = parents
        .iter()
        .map(|p| sizes[&p.name.to_lowercase()].max(MIN_BYTES_PER_TABLE))
        .sum();
    let partitioned: BTreeMap<String, bool> = parents
        .iter()
        .map(|p| (p.name.to_lowercase(), p.partition_by.is_some()))
        .collect();
    let mut shares: IndexMap<String, f64> = IndexMap::new();
    for (edge, parent) in edges.iter().zip(parents) {
        let mut reads = vec![(
            parent.name.clone(),
            share(edge.pattern.as_deref().unwrap_or(""), assumptions).min(1.0),
        )];
        if let Some(p) = &edge.preserved {
            reads.push((
                p.clone(),
                (assumptions.changed_fraction * assumptions.key_span).min(1.0),
            ));
        }
        for (name, mut s) in reads {
            if !partitioned
                .get(&name.to_lowercase())
                .copied()
                .unwrap_or(false)
            {
                s = 1.0;
                caveats.push(format!(
                    "{name} declares no partitionBy, so a filtered read still scans all of it"
                ));
            }
            let entry = shares.entry(name.to_lowercase()).or_insert(0.0);
            *entry = entry.max(s);
        }
    }
    let mut incremental: f64 = shares
        .iter()
        .map(|(name, s)| (sizes.get(name).copied().unwrap_or(0.0) * s).max(MIN_BYTES_PER_TABLE))
        .sum();
    let own = sizes.get(&action.name.to_lowercase()).copied();
    if edges.iter().any(|e| !e.unique_key.is_empty()) {
        let aligned = edges
            .iter()
            .all(|e| e.pattern.as_deref() == Some("partition_aligned"))
            && edges.iter().any(|e| e.partition.is_some());
        match own {
            None => {
                caveats.push("the table's own bytes are unknown, so the merge's read of it counts only the 10 MiB minimum".into());
                incremental += MIN_BYTES_PER_TABLE;
            }
            Some(own) => {
                incremental += (own
                    * if aligned {
                        assumptions.changed_fraction
                    } else {
                        1.0
                    })
                .max(MIN_BYTES_PER_TABLE);
            }
        }
    } else {
        incremental += MIN_BYTES_PER_TABLE; // the watermark's MAX() over the table
    }
    let mut seen = BTreeSet::new();
    caveats.retain(|c| seen.insert(c.clone()));
    let mut estimate = SavingClaim::estimate(
        full - incremental,
        unit,
        "incremental-fit model of one run (not a dry run, not measured)",
    );
    estimate.caveats = caveats;
    let mut upper = SavingClaim::estimate(
        full - MIN_BYTES_PER_TABLE * (parents.len() + 1) as f64,
        unit,
        "a rebuild bills at most its tables' bytes; an incremental run at least 10 MiB per table it references",
    );
    upper.basis = "upper_bound".into();
    let mut notes = vec![
        "estimate and upper_bound are different bases: never add them, and neither is a measurement"
            .to_string(),
    ];
    if estimate.value < 0.0 {
        notes.push("the estimate is a regression: on these sizes an incremental run reads more than a rebuild".into());
    }
    json!({
        "unit": unit, "per": "run",
        "full_rebuild": {"value": full, "basis": "estimate"},
        "incremental_run": {"value": incremental, "basis": "estimate"},
        "saving": {"estimate": estimate.to_json(), "upper_bound": upper.to_json(), "measured": null},
        "assumptions": assumptions.to_json(),
        "notes": notes,
    })
}

// --------------------------------------------------------------------------- project report

/// Options of [`advise_project`].
#[derive(Debug, Clone, Default)]
pub struct AdviseOptions {
    /// Real source columns (`--source-schema`).
    pub source_schema: Option<SourceSchema>,
    /// Table sizes in bytes (`--table-bytes`), for per-run cost figures.
    pub table_bytes: Option<BTreeMap<String, f64>>,
    pub assumptions: CostAssumptions,
    /// Only the first N tables.
    pub limit: Option<usize>,
}

/// Advice for every `type: "table"` action of a Dataform project, in file order.
pub fn advise_project(root: &Path, options: &AdviseOptions) -> Vec<FitAdvice> {
    let actions = read_project(root);
    actions
        .values()
        .filter(|a| a.kind == "table")
        .take(options.limit.unwrap_or(usize::MAX))
        .map(|a| {
            advise_table(
                a,
                &actions,
                options.source_schema.as_ref(),
                options.table_bytes.as_ref(),
                &options.assumptions,
            )
        })
        .collect()
}

fn convert_source_schema(schema: &kumosql_pipeline::SourceSchema) -> SourceSchema {
    schema
        .iter()
        .map(|(table, cols)| {
            (
                table.clone(),
                cols.iter()
                    .map(|(col, ty)| (col.clone(), ty.clone()))
                    .collect(),
            )
        })
        .collect()
}

/// Advice for every full-refresh table or plain SQL query in a [`kumosql_pipeline::Pipeline`].
///
/// Uses `pipeline.source_schema` when `options.source_schema` is `None`.
pub fn advise_pipeline(
    pipeline: &kumosql_pipeline::Pipeline,
    options: &AdviseOptions,
) -> Vec<FitAdvice> {
    let mut actions = IndexMap::new();
    let mut table_actions = Vec::new();
    for model in pipeline.models.values() {
        let action = Action::from_model(model);
        if matches!(
            model.kind,
            kumosql_pipeline::ModelKind::Table | kumosql_pipeline::ModelKind::Sql
        ) {
            table_actions.push(action.clone());
        }
        actions.insert(action.name.to_lowercase(), action);
    }
    for (key, unique_keys) in &pipeline.source_unique_keys {
        let target = kumosql_pipeline::Target::from_key(key);
        let bare = target.name.to_lowercase();
        if bare.is_empty() || actions.contains_key(&bare) {
            continue;
        }
        let unique_key = unique_keys
            .iter()
            .find(|k| k.len() == 1)
            .or_else(|| unique_keys.first())
            .cloned()
            .unwrap_or_default();
        actions.insert(
            bare,
            Action {
                name: target.name,
                kind: "source".into(),
                unique_key,
                ..Action::default()
            },
        );
    }
    let pipeline_schema = options
        .source_schema
        .is_none()
        .then(|| convert_source_schema(&pipeline.source_schema))
        .filter(|s| !s.is_empty());
    let source_schema = options.source_schema.as_ref().or(pipeline_schema.as_ref());
    table_actions
        .iter()
        .take(options.limit.unwrap_or(usize::MAX))
        .map(|a| {
            advise_table(
                a,
                &actions,
                source_schema,
                options.table_bytes.as_ref(),
                &options.assumptions,
            )
        })
        .collect()
}

/// Analyse a query or SQL script with default options. A single unnamed query is called `query`.
/// Use [`advise_script`] to supply a schema or change the options.
///
/// ```
/// use kumosql_refactor::incremental_fit::advise_query;
/// let fit = advise_query("SELECT id, updated_at FROM events");
/// assert_eq!(fit[0].edges[0].watermark.as_deref(), Some("updated_at"));
/// ```
pub fn advise_query(sql: &str) -> Vec<FitAdvice> {
    advise_script(sql, None, &AdviseOptions::default())
}

/// Analyse named SQL queries as full-refresh tables with default options.
pub fn advise_queries(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
) -> Vec<FitAdvice> {
    advise_sql(models, None, &AdviseOptions::default())
}

/// Analyse one SQLX action. The name defaults to `query` unless set in its config.
pub fn advise_sqlx(sqlx: &str) -> kumosql_pipeline::Result<Vec<FitAdvice>> {
    advise_sqlx_models([("query", sqlx)])
}

/// Analyse inline `(name, sqlx)` actions together. Views and incremental models
/// supply parent metadata. Only full-refresh tables receive advice.
pub fn advise_sqlx_models(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
) -> kumosql_pipeline::Result<Vec<FitAdvice>> {
    advise_sqlx_with_options(models, &AdviseOptions::default())
}

/// [`advise_sqlx_models`] with source columns, cost assumptions and a table limit.
pub fn advise_sqlx_with_options(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    options: &AdviseOptions,
) -> kumosql_pipeline::Result<Vec<FitAdvice>> {
    let pipeline = crate::advisor_inputs::sqlx_models(models)?;
    Ok(advise_pipeline(&pipeline, options))
}

/// Advice for plain `(name, sql)` models with an optional [`kumosql_pipeline::SourceSchema`].
pub fn advise_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    options: &AdviseOptions,
) -> Vec<FitAdvice> {
    let pipeline = kumosql_pipeline::Pipeline::from_queries(models, source_schema);
    advise_pipeline(&pipeline, options)
}

/// Advice for a single SQL query or multi-statement script with an optional
/// [`kumosql_pipeline::SchemaFile`].
pub fn advise_script(
    sql: &str,
    schema: Option<&kumosql_pipeline::SchemaFile>,
    options: &AdviseOptions,
) -> Vec<FitAdvice> {
    let pipeline = kumosql_pipeline::Pipeline::from_sql_with_schema(sql, schema);
    advise_pipeline(&pipeline, options)
}

/// How many tables have each status.
pub fn summarise(advice: &[FitAdvice]) -> IndexMap<String, usize> {
    let mut counts: IndexMap<String, usize> = STATUSES.iter().map(|s| (s.to_string(), 0)).collect();
    for item in advice {
        *counts.entry(item.status.clone()).or_default() += 1;
    }
    counts
}

pub fn report_json(advice: &[FitAdvice]) -> Json {
    let summary: serde_json::Map<String, Json> = summarise(advice)
        .into_iter()
        .map(|(k, v)| (k, json!(v)))
        .collect();
    json!({"notice": NOTICE, "summary": summary, "models": advice.iter().map(FitAdvice::to_json).collect::<Vec<_>>()})
}

pub fn report_text(advice: &[FitAdvice]) -> String {
    let counts = summarise(advice);
    let mut lines = vec![format!(
        "{} full-refresh tables: {} could become incremental, {} partly, {} blocked, {} nothing to suggest. {NOTICE}",
        advice.len(),
        counts["candidate"],
        counts["partial"],
        counts["blocked"],
        counts["no_suggestion"]
    )];
    for item in advice {
        match item.status.as_str() {
            "candidate" | "partial" => {
                let fits = item
                    .edges
                    .iter()
                    .filter(|e| e.fits())
                    .map(|e| {
                        format!(
                            "{} -> {} ({})",
                            e.parent,
                            e.pattern.as_deref().unwrap_or(""),
                            e.detail
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                lines.push(format!("  {} {}: {fits}", item.status, item.model));
                if let Some(check) = &item.check {
                    lines.push(format!("    {}", check["message"].as_str().unwrap_or("")));
                }
            }
            "blocked" => {
                let found = item.all_blockers();
                let mut text = "no pattern applies".to_string();
                if let Some(first) = found.first() {
                    text = first.message.clone();
                    if !first.fix.is_empty() {
                        text.push_str(&format!("; fix: {}", first.fix));
                    }
                }
                let more = if found.len() > 1 {
                    format!(" (+{} more in --json)", found.len() - 1)
                } else {
                    String::new()
                };
                lines.push(format!("  blocked {}: {text}{more}", item.model));
            }
            _ => lines.push(format!(
                "  no suggestion {}: {}",
                item.model,
                if item.notes.is_empty() {
                    "nothing to analyse".to_string()
                } else {
                    item.notes.join("; ")
                }
            )),
        }
    }
    lines.join("\n")
}
