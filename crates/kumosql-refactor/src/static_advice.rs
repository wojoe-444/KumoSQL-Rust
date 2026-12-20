//! Advice that needs no job history, sizes or other telemetry: findings derived from the project
//! alone.
//!
//! [`advise_static`] reads the models, their dependency graph and their SQL, and reuses analyses
//! that already exist (the graph's readers, [`kumosql_analysis::repeated_work`], the volatile-value
//! scan the advisor uses before storing a view). Each item carries `evidence.basis = "static"`:
//! unlike the advisor's measured and estimated figures it has no cost, so nothing here says what a
//! change saves. It never contacts a warehouse and collects nothing.
//!
//! The kinds, each with the static signal that justifies it:
//!
//! * `unread_model`: no model, assertion or test of the project reads a table, view or
//!   incremental table. Readers outside the project (dashboards, exports) are invisible, so this
//!   is a question to answer, never a claim that the model is safe to delete.
//! * `view_could_be_table`: a view read by at least [`StaticOptions::min_readers`] models whose
//!   query joins, aggregates or windows, so every reader repeats that work. A view that reads a
//!   clock, `RAND()` or a UUID is left out: storing it would change results.
//! * `repeated_join`: selects that join the same tables on the same keys
//!   ([`kumosql_analysis::repeated_work`]).
//! * `repeated_logic`: identical logic over two or more tables that repeats.
//! * `missing_partition`: an incremental table without `partitionBy` that has a date or timestamp
//!   column (by name) to partition on; incremental tables are the ones that grow.
//! * `missing_cluster`: an incremental table that merges on a key but declares no `clusterBy`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_analysis::repeated_work::{find_repeated_work, RepeatOptions};
use kumosql_pipeline::{sqlutil, ModelKind, Pipeline};
use kumosql_sql::ast::*;
use regex::Regex;
use serde_json::{json, Value};

use crate::sqltools::run_dependent;

/// The evidence basis of every item of this module.
pub const BASIS: &str = "static";

/// Item kinds, in output order.
pub const KINDS: [&str; 6] = [
    "unread_model",
    "view_could_be_table",
    "repeated_join",
    "repeated_logic",
    "missing_partition",
    "missing_cluster",
];

/// Options of [`advise_static`].
#[derive(Debug, Clone)]
pub struct StaticOptions {
    /// Readers a view needs before it is suggested as a table.
    pub min_readers: usize,
    /// Items listed per kind; the summary still counts them all.
    pub max_per_kind: usize,
}

impl Default for StaticOptions {
    fn default() -> Self {
        StaticOptions {
            min_readers: 3,
            max_per_kind: 100,
        }
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticItem {
    pub id: String,
    /// One of [`KINDS`].
    pub kind: &'static str,
    /// `low` or `medium`: how much the static signals alone support the suggestion.
    pub confidence: &'static str,
    pub title: String,
    pub models: Vec<String>,
    pub tables: Vec<String>,
    pub suggestion: String,
    /// What was seen in the project, one short phrase each (never SQL).
    pub signals: Vec<String>,
}

impl StaticItem {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "confidence": self.confidence,
            "title": self.title,
            "models": self.models,
            "tables": self.tables,
            "suggestion": self.suggestion,
            "evidence": {"basis": BASIS, "signals": self.signals},
        })
    }
}

/// The static advice of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticAdvice {
    /// Listed items, by kind (see [`KINDS`]) then id.
    pub items: Vec<StaticItem>,
    /// Items found per kind, before the per-kind limit.
    pub totals: BTreeMap<String, usize>,
    pub notes: Vec<String>,
}

impl StaticAdvice {
    pub fn to_json(&self) -> Value {
        let truncated: BTreeMap<&str, usize> = self
            .totals
            .iter()
            .filter_map(|(kind, total)| {
                let listed = self.items.iter().filter(|i| i.kind == kind).count();
                (*total > listed).then_some((kind.as_str(), total - listed))
            })
            .collect();
        json!({
            "basis": BASIS,
            "summary": self.totals,
            "items": self.items.iter().map(StaticItem::to_json).collect::<Vec<_>>(),
            "truncated": truncated,
            "notes": self.notes,
        })
    }
}

fn kind_rank(kind: &str) -> usize {
    KINDS.iter().position(|k| *k == kind).unwrap_or(KINDS.len())
}

/// Advice from the project alone: no jobs, sizes or other telemetry, and no network.
pub fn advise_static(pipeline: &Pipeline, options: &StaticOptions) -> StaticAdvice {
    let mut items = Vec::new();
    let downstream = pipeline.downstream();
    items.extend(unread_models(pipeline, &downstream));
    items.extend(views_read_by_many(
        pipeline,
        &downstream,
        options.min_readers,
    ));
    items.extend(repeated(pipeline));
    items.extend(storage_config(pipeline));
    items.sort_by(|a, b| {
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then(a.id.cmp(&b.id))
    });
    let mut totals: BTreeMap<String, usize> = BTreeMap::new();
    for item in &items {
        *totals.entry(item.kind.to_string()).or_default() += 1;
    }
    let mut listed: BTreeMap<&str, usize> = BTreeMap::new();
    items.retain(|item| {
        let n = listed.entry(item.kind).or_default();
        *n += 1;
        *n <= options.max_per_kind
    });
    StaticAdvice {
        items,
        totals,
        notes: vec![
            "Static advice reads only the project: no job history, table sizes or warehouse access. It states no cost or saving; run the advisor with job history for measured figures.".into(),
            "Readers outside the project (dashboards, exports, other repositories) are not visible here.".into(),
        ],
    }
}

fn is_stored_or_view(kind: ModelKind) -> bool {
    matches!(
        kind,
        ModelKind::Table | ModelKind::View | ModelKind::Incremental | ModelKind::MaterializedView
    )
}

fn unread_models(
    pipeline: &Pipeline,
    downstream: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<StaticItem> {
    let mut out = Vec::new();
    for (key, model) in &pipeline.models {
        if model.disabled || !is_stored_or_view(model.kind) {
            continue;
        }
        if downstream
            .get(key)
            .is_some_and(|readers| !readers.is_empty())
        {
            continue;
        }
        out.push(StaticItem {
            id: format!("static:unread:{key}"),
            kind: "unread_model",
            confidence: "low",
            title: format!("{key} is not read by any model in the project"),
            models: vec![key.clone()],
            tables: Vec::new(),
            suggestion: "Confirm whether anything outside the project reads it. If nothing does, it can be retired; kumosql never claims it is safe to delete.".into(),
            signals: vec!["no model, assertion or test reads it".into()],
        });
    }
    out
}

/// What makes a query costly to repeat: joins, aggregation, windows. `DISTINCT` is noted but is
/// not enough alone.
fn expense_signals(query: &Query) -> Vec<String> {
    let (mut joins, mut aggregate, mut window, mut distinct) = (false, false, false, false);
    for site in sqlutil::select_sites(query) {
        let s = site.select;
        joins |= s.from.len() > 1 || s.from.iter().any(|t| !t.joins.is_empty());
        let items = || {
            s.projection.iter().filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
        };
        aggregate |= s.group_by.is_some() || items().any(sqlutil::has_aggregate);
        window |= s.qualify.is_some() || items().any(sqlutil::has_window);
        distinct |= s.distinct;
    }
    let mut out = Vec::new();
    for (found, text) in [
        (joins, "joins tables"),
        (aggregate, "aggregates"),
        (window, "uses window functions"),
    ] {
        if found {
            out.push(text.to_string());
        }
    }
    if !out.is_empty() && distinct {
        out.push("removes duplicates".into());
    }
    out
}

fn views_read_by_many(
    pipeline: &Pipeline,
    downstream: &BTreeMap<String, BTreeSet<String>>,
    min_readers: usize,
) -> Vec<StaticItem> {
    let queries = pipeline.parsed_queries();
    let mut out = Vec::new();
    for (key, model) in &pipeline.models {
        if model.disabled || model.kind != ModelKind::View {
            continue;
        }
        let readers: Vec<String> = downstream
            .get(key)
            .into_iter()
            .flatten()
            .filter(|r| {
                pipeline
                    .models
                    .get(*r)
                    .is_some_and(|m| !m.disabled && is_stored_or_view(m.kind))
            })
            .cloned()
            .collect();
        if readers.len() < min_readers.max(1) {
            continue;
        }
        let Some(query) = queries.get(key) else {
            continue;
        };
        // Storing a view that reads a clock or RAND() would change what its readers see.
        if !run_dependent(query).is_empty() {
            continue;
        }
        let expense = expense_signals(query);
        if expense.is_empty() {
            continue;
        }
        let mut signals = vec![format!("read by {} models", readers.len())];
        signals.extend(expense.iter().map(|e| format!("its query {e}")));
        out.push(StaticItem {
            id: format!("static:view_table:{key}"),
            kind: "view_could_be_table",
            confidence: if expense.len() > 1 { "medium" } else { "low" },
            title: format!("{key} is a view that {} models read", readers.len()),
            models: std::iter::once(key.clone()).chain(readers).collect(),
            tables: Vec::new(),
            suggestion: "Every reader re-runs the view's query. Storing it as a table runs the query once per refresh; check the cost with job history before changing it.".into(),
            signals,
        });
    }
    out
}

fn repeated(pipeline: &Pipeline) -> Vec<StaticItem> {
    let mut out = Vec::new();
    for work in find_repeated_work(pipeline, &RepeatOptions::default()) {
        let (kind, suggestion, mut signals) = match work.kind.as_str() {
            "repeated_join" => (
                "repeated_join",
                "Compute the join once in a shared model that its readers read.",
                vec![format!("joined on {}", work.join_keys.join(" and "))],
            ),
            "identical_logic" if work.tables.len() >= 2 => (
                "repeated_logic",
                "Move the identical logic into one shared model that the places read.",
                vec!["the SELECT text is identical".to_string()],
            ),
            _ => continue,
        };
        signals.insert(0, format!("{} places", work.repeats.len()));
        out.push(StaticItem {
            id: format!("static:{}", work.id),
            kind,
            confidence: "medium",
            title: work.title.clone(),
            models: work.models(),
            tables: work.tables.clone(),
            suggestion: suggestion.into(),
            signals,
        });
    }
    out
}

fn temporal_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(date|day|dt|ts|timestamp|datetime|time)$|(_date|_day|_dt|_ts|_at|_time|_timestamp)$")
            .expect("valid regex")
    })
}

/// Lower-case names of columns a select compares with `<`, `<=`, `>`, `>=` or `BETWEEN`.
fn range_filtered_columns(query: &Query) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for site in sqlutil::select_sites(query) {
        let Some(filter) = &site.select.where_clause else {
            continue;
        };
        for conjunct in sqlutil::split_and(filter) {
            let range = match conjunct.unnested() {
                Expr::BinaryOp { op, .. } => matches!(
                    op,
                    BinaryOperator::Gt
                        | BinaryOperator::GtEq
                        | BinaryOperator::Lt
                        | BinaryOperator::LtEq
                ),
                Expr::Between { .. } => true,
                _ => false,
            };
            if !range {
                continue;
            }
            for column in sqlutil::columns_of(conjunct) {
                let name = match column {
                    Expr::Identifier(i) => Some(i.value.clone()),
                    Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.clone()),
                    _ => None,
                };
                out.extend(name.map(|n| n.to_lowercase()));
            }
        }
    }
    out
}

fn storage_config(pipeline: &Pipeline) -> Vec<StaticItem> {
    let queries = pipeline.parsed_queries();
    let mut out = Vec::new();
    for (key, model) in &pipeline.models {
        if model.disabled || model.kind != ModelKind::Incremental {
            continue;
        }
        if model.partition_by.is_none() {
            let columns = pipeline.output_columns(key);
            if let Some(column) = columns.iter().find(|c| temporal_name().is_match(c)) {
                let filtered = queries
                    .get(key)
                    .is_some_and(|q| range_filtered_columns(q).contains(&column.to_lowercase()));
                let mut signals = vec![
                    "incremental table".to_string(),
                    "no partitionBy".to_string(),
                    format!("date or timestamp-like column {column}"),
                ];
                if filtered {
                    signals.push(format!("its query filters {column} by range"));
                }
                out.push(StaticItem {
                    id: format!("static:partition:{key}"),
                    kind: "missing_partition",
                    confidence: if filtered { "medium" } else { "low" },
                    title: format!("{key} is incremental but not partitioned"),
                    models: vec![key.clone()],
                    tables: Vec::new(),
                    suggestion: format!("Consider partitionBy on {column} so incremental runs and readers scan only the partitions they need."),
                    signals,
                });
            }
        }
        if model.cluster_by.is_empty() {
            let key_columns: Vec<String> = model
                .incremental_execution
                .as_ref()
                .map(|e| e.merge_key.clone())
                .filter(|k| !k.is_empty())
                .or_else(|| model.unique_keys.first().cloned())
                .unwrap_or_default();
            if !key_columns.is_empty() {
                let shown: Vec<String> = key_columns.iter().take(4).cloned().collect();
                out.push(StaticItem {
                    id: format!("static:cluster:{key}"),
                    kind: "missing_cluster",
                    confidence: "low",
                    title: format!("{key} merges on a key but is not clustered"),
                    models: vec![key.clone()],
                    tables: Vec::new(),
                    suggestion: format!(
                        "Consider clusterBy on {} so the merge finds matching rows without scanning the table.",
                        shown.join(", ")
                    ),
                    signals: vec![
                        "incremental table".to_string(),
                        "no clusterBy".to_string(),
                        format!("merge key {}", shown.join(", ")),
                    ],
                });
            }
        }
    }
    out
}

/// [`advise_static`] for `(name, sql)` queries, read as views like the advisor's inline inputs.
pub fn advise_static_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    options: &StaticOptions,
) -> StaticAdvice {
    let mut pipeline = Pipeline::from_queries(models, source_schema);
    for model in pipeline.models.values_mut() {
        if model.kind == ModelKind::Sql {
            model.kind = ModelKind::View;
        }
    }
    pipeline.invalidate();
    advise_static(&pipeline, options)
}
