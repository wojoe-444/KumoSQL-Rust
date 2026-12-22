//! Targeted column lineage: one node's upstream and downstream, and the blast radius of one column.
//!
//! A whole-graph lineage report traces every model. Most questions are narrow (where does this
//! column come from, what is built on it), so [`targeted_lineage`] first reads the cheap table-level
//! graph of the project (the dependencies each model's SQL states, without column tracing) and then
//! column-traces only the requested model, the models within `depth` table hops above and below it,
//! and every ancestor of those (a column resolves against the output columns of what it reads, so
//! those must be known). Models that are neither ancestors nor descendants are not traced: see
//! [`Pipeline::traced_models`].
//!
//! [`column_impact`] answers the same question for a whole project that is already analysed: every
//! column computed from one column, with the transform of each hop and where the hop came from
//! (the project's models, or the SQL of loaded job history).
//!
//! Everything here is read-only and deterministic: edges are sorted and nothing carries a time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Serialize;
use serde_json::{json, Value};

use crate::error::{PipelineError, Result};
use crate::pipeline::{one_hop, reverse_hops, reverse_index, Pipeline};
use crate::types::{
    build_completeness, diagnostic_entry, ColumnRef, CompletenessReport, LineageStatus, Transform,
};

/// Which models a targeted analysis traces (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceScope {
    /// The model whose neighborhood is traced (empty: none, only `upstream_of`).
    pub(crate) model: String,
    pub(crate) up: Option<usize>,
    pub(crate) down: Option<usize>,
    /// Models traced with everything upstream of them and nothing downstream (the cone of a set
    /// of lineage targets).
    pub(crate) upstream_of: BTreeSet<String>,
}

impl TraceScope {
    /// The models of the neighborhood (the target and what lies within the depth above and below
    /// it), and the models that must be traced so the neighborhood resolves (the neighborhood and
    /// every ancestor of it).
    pub(crate) fn neighborhood(
        &self,
        upstream: &BTreeMap<String, BTreeSet<String>>,
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut shown: BTreeSet<String> = BTreeSet::new();
        if !self.model.is_empty() {
            let (ancestors, descendants) = reach(upstream, &self.model, self.up, self.down);
            shown.extend(ancestors.keys().chain(descendants.keys()).cloned());
            shown.insert(self.model.clone());
        }
        // the cone of the upstream-only roots, in one walk however many there are
        let mut pending: Vec<&String> = self.upstream_of.iter().collect();
        while let Some(key) = pending.pop() {
            if shown.insert(key.clone()) {
                pending.extend(upstream.get(key).into_iter().flatten());
            }
        }
        let mut needed = shown.clone();
        let mut pending: Vec<String> = needed.iter().cloned().collect();
        while let Some(key) = pending.pop() {
            for parent in upstream.get(&key).into_iter().flatten() {
                if needed.insert(parent.clone()) {
                    pending.push(parent.clone());
                }
            }
        }
        (shown, needed)
    }
}

/// The ancestors and descendants of `model` in the table graph, each with its distance in hops,
/// within the depths given (`None`: unlimited).
fn reach(
    upstream: &BTreeMap<String, BTreeSet<String>>,
    model: &str,
    up: Option<usize>,
    down: Option<usize>,
) -> (BTreeMap<String, usize>, BTreeMap<String, usize>) {
    let mut readers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, parents) in upstream {
        for parent in parents {
            readers
                .entry(parent.as_str())
                .or_default()
                .push(key.as_str());
        }
    }
    let ancestors = bfs(model, up, |key| {
        upstream
            .get(key)
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect()
    });
    let descendants = bfs(model, down, |key| {
        readers.get(key).cloned().unwrap_or_default()
    });
    (ancestors, descendants)
}

fn bfs<'a>(
    start: &str,
    depth: Option<usize>,
    next: impl Fn(&str) -> Vec<&'a str>,
) -> BTreeMap<String, usize> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::from([(start.to_string(), 0)]);
    while let Some((key, distance)) = queue.pop_front() {
        if depth.is_some_and(|d| distance >= d) {
            continue;
        }
        for neighbor in next(&key) {
            if neighbor != start && !seen.contains_key(neighbor) {
                seen.insert(neighbor.to_string(), distance + 1);
                queue.push_back((neighbor.to_string(), distance + 1));
            }
        }
    }
    seen
}

/// Where a lineage edge comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeSource {
    /// The SQL of a model of the project.
    Project,
    /// The SQL of a scheduled job loaded from job history.
    Jobs,
    /// The definition of a view outside the project ([`crate::view_definitions`]).
    Views,
    /// Stated by the caller ([`crate::known_lineage`]).
    KnownLineage,
}

impl EdgeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeSource::Project => "project",
            EdgeSource::Jobs => "jobs",
            EdgeSource::Views => "views",
            EdgeSource::KnownLineage => "known_lineage",
        }
    }
}

/// Which side of the target an edge is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeDirection {
    /// Feeds the target.
    Upstream,
    /// Is built from the target.
    Downstream,
}

impl EdgeDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeDirection::Upstream => "upstream",
            EdgeDirection::Downstream => "downstream",
        }
    }
}

/// One hop of column lineage: `to` is built from `from`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct LineageEdge {
    pub from: ColumnRef,
    pub to: ColumnRef,
    /// What the destination column does to its sources.
    pub transform: Transform,
    pub status: LineageStatus,
    pub source: EdgeSource,
    pub direction: EdgeDirection,
    /// Hops from the target (1 for a direct neighbor).
    pub distance: usize,
}

fn label<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

impl LineageEdge {
    /// `{from, to, transform, status, source, direction, distance}`.
    pub fn to_json(&self) -> Value {
        json!({
            "from": self.from.to_row(),
            "to": self.to.to_row(),
            "transform": label(&self.transform),
            "status": label(&self.status),
            "source": self.source.as_str(),
            "direction": self.direction.as_str(),
            "distance": self.distance,
        })
    }
}

/// Counts of the edges on one side of the target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EdgeCounts {
    pub edges: usize,
    /// Distinct columns at the far end of the edges.
    pub columns: usize,
    /// Distinct tables of those columns.
    pub models: usize,
    pub by_transform: BTreeMap<String, usize>,
    pub by_source: BTreeMap<String, usize>,
}

/// Count the edges of one direction.
pub fn count_edges(edges: &[LineageEdge], direction: EdgeDirection) -> EdgeCounts {
    let mut counts = EdgeCounts::default();
    let mut columns: BTreeSet<&ColumnRef> = BTreeSet::new();
    for edge in edges.iter().filter(|e| e.direction == direction) {
        counts.edges += 1;
        columns.insert(match direction {
            EdgeDirection::Upstream => &edge.from,
            EdgeDirection::Downstream => &edge.to,
        });
        *counts
            .by_transform
            .entry(label(&edge.transform))
            .or_default() += 1;
        *counts
            .by_source
            .entry(edge.source.as_str().to_string())
            .or_default() += 1;
    }
    counts.columns = columns.len();
    counts.models = columns
        .iter()
        .map(|c| &c.table)
        .collect::<BTreeSet<_>>()
        .len();
    counts
}

/// What a targeted lineage query asks about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageFocus {
    /// A model or declared source, as written (resolved like any table reference).
    pub model: String,
    /// One output column of it (`a.b` is field `b` of struct column `a`); every column when `None`.
    pub column: Option<String>,
    /// Table hops above and below it; unlimited when `None`.
    pub depth: Option<usize>,
}

/// The answer to a [`LineageFocus`].
#[derive(Debug, Clone)]
pub struct TargetedLineage {
    /// The resolved key of the model.
    pub model: String,
    pub column: Option<String>,
    pub depth: Option<usize>,
    /// Models within the depth above the target, nearest first, then by name.
    pub upstream_models: Vec<String>,
    /// Models within the depth below the target.
    pub downstream_models: Vec<String>,
    /// Every hop, upstream then downstream, sorted by distance.
    pub edges: Vec<LineageEdge>,
    /// The lineage rows of the target's columns and of every column on an edge.
    pub rows: Vec<Value>,
    /// Models in the project.
    pub models_total: usize,
    /// Models whose columns were traced to answer this.
    pub models_analyzed: usize,
    /// Gaps of the traced models only.
    pub completeness: CompletenessReport,
}

impl Pipeline {
    /// A copy that column-traces only the neighborhood of `model` (see [`crate::targeted`]).
    /// `up` and `down` bound the table hops above and below it; `None` is unlimited.
    pub fn traced_around(
        &self,
        model: &str,
        up: Option<usize>,
        down: Option<usize>,
    ) -> Result<Pipeline> {
        let key = self
            .resolve(model)
            .ok_or_else(|| PipelineError::Invalid("the model is not in the project".into()))?;
        let mut scoped = self.clone();
        scoped.trace_scope = Some(TraceScope {
            model: key,
            up,
            down,
            upstream_of: BTreeSet::new(),
        });
        scoped.invalidate();
        Ok(scoped)
    }

    /// Column-trace only the upstream cone of the models of this pipeline whose keys `keep`
    /// accepts: each of them and everything it reads, directly or not, and nothing built on them.
    /// The table graph (reads, writers, readers) still covers every model; only the column
    /// tracing of the rest is skipped. A pipeline already scoped by [`Pipeline::traced_around`]
    /// is left as it is.
    pub fn trace_upstream_of(&mut self, keep: impl Fn(&str) -> bool) {
        if self.trace_scope.is_some() {
            return;
        }
        self.trace_scope = Some(TraceScope {
            model: String::new(),
            up: None,
            down: Some(0),
            upstream_of: self
                .models
                .keys()
                .filter(|key| keep(key))
                .cloned()
                .collect(),
        });
        self.invalidate();
    }

    /// Whether the pipeline column-traces only part of its models (see
    /// [`Pipeline::trace_upstream_of`] and [`Pipeline::traced_around`]).
    pub fn is_trace_scoped(&self) -> bool {
        self.trace_scope.is_some()
    }

    /// The models whose columns the analysis traced (every model, unless the pipeline came from
    /// [`Pipeline::traced_around`]).
    pub fn traced_models(&self) -> &BTreeSet<String> {
        &self.analysis().traced
    }
}

fn edge_source(pipeline: &Pipeline, built: &ColumnRef) -> EdgeSource {
    let table = &built.table;
    let model = pipeline.models.get(table);
    let stated = |record: &crate::ColumnLineage| {
        let column = &record.column.column;
        column.eq_ignore_ascii_case(&built.column)
    };
    if (pipeline.manual_lineage.get(table)).is_some_and(|records| records.iter().any(stated)) {
        EdgeSource::KnownLineage
    } else if pipeline.job_writers.contains_key(table) || model.is_some_and(|m| m.job_id.is_some())
    {
        EdgeSource::Jobs
    } else if model.is_some_and(|m| !m.fetched_from.is_empty()) {
        EdgeSource::Views
    } else {
        EdgeSource::Project
    }
}

/// The column a user named: `column` or `column.field.path`, matched to the model's output
/// columns without case when they are known.
fn seed(pipeline: &Pipeline, key: &str, column: &str) -> Result<ColumnRef> {
    let mut parts = column.trim().split('.').map(str::trim);
    let root = parts.next().filter(|p| !p.is_empty());
    let path: Vec<String> = parts.map(str::to_string).collect();
    let Some(root) = root else {
        return Err(PipelineError::Invalid("the column name is empty".into()));
    };
    let outputs = pipeline.output_columns(key);
    let known = outputs.iter().any(|c| c != "*");
    let name = match outputs.iter().find(|c| c.eq_ignore_ascii_case(root)) {
        Some(found) => found.clone(),
        None if known && pipeline.models.contains_key(key) => {
            return Err(PipelineError::Invalid(
                "the model has no such output column".into(),
            ))
        }
        None => root.to_string(),
    };
    Ok(ColumnRef::with_path(key, name, path))
}

/// The columns `seeds` are built from, hop by hop, up to `depth` hops.
fn walk_up(
    pipeline: &Pipeline,
    seeds: &[ColumnRef],
    depth: Option<usize>,
    edges: &mut BTreeSet<LineageEdge>,
) {
    let a = pipeline.analysis();
    let mut seen: BTreeSet<ColumnRef> = seeds.iter().cloned().collect();
    let mut frontier: Vec<ColumnRef> = seeds.to_vec();
    let mut level = 0;
    while !frontier.is_empty() && depth.is_none_or(|d| level < d) {
        level += 1;
        let mut next = Vec::new();
        for column in &frontier {
            let (record, sources) = one_hop(&a.records, column);
            let Some(record) = record else { continue };
            for source in sources {
                edges.insert(LineageEdge {
                    from: source.clone(),
                    to: column.clone(),
                    transform: record.transform,
                    status: record.status,
                    source: edge_source(pipeline, column),
                    direction: EdgeDirection::Upstream,
                    distance: level,
                });
                if seen.insert(source.clone()) {
                    next.push(source);
                }
            }
        }
        frontier = next;
    }
}

/// The columns built from `seeds`, hop by hop, up to `depth` hops.
fn walk_down(
    pipeline: &Pipeline,
    seeds: &[ColumnRef],
    depth: Option<usize>,
    edges: &mut BTreeSet<LineageEdge>,
) {
    let a = pipeline.analysis();
    let index = reverse_index(&a.reverse);
    let mut seen: BTreeSet<ColumnRef> = seeds.iter().cloned().collect();
    let mut frontier: Vec<ColumnRef> = seeds.to_vec();
    let mut level = 0;
    while !frontier.is_empty() && depth.is_none_or(|d| level < d) {
        level += 1;
        let mut next = Vec::new();
        for column in &frontier {
            for built in reverse_hops(column, &a.reverse, &index, &a.records) {
                let (record, _) = one_hop(&a.records, &built);
                let Some(record) = record else { continue };
                edges.insert(LineageEdge {
                    from: column.clone(),
                    to: built.clone(),
                    transform: record.transform,
                    status: record.status,
                    source: edge_source(pipeline, &built),
                    direction: EdgeDirection::Downstream,
                    distance: level,
                });
                if seen.insert(built.clone()) {
                    next.push(built);
                }
            }
        }
        frontier = next;
    }
}

fn sorted(edges: BTreeSet<LineageEdge>) -> Vec<LineageEdge> {
    let mut edges: Vec<LineageEdge> = edges.into_iter().collect();
    edges.sort_by(|a, b| {
        (a.direction, a.distance, &a.from, &a.to).cmp(&(b.direction, b.distance, &b.from, &b.to))
    });
    edges
}

/// Where a model's columns come from and what is built on them, without tracing unrelated models.
///
/// `pipeline` is only read for its models and settings: the analysis runs on a copy limited to the
/// neighborhood of the target ([`Pipeline::traced_around`]).
pub fn targeted_lineage(pipeline: &Pipeline, focus: &LineageFocus) -> Result<TargetedLineage> {
    let scoped = pipeline.traced_around(&focus.model, focus.depth, focus.depth)?;
    let key = scoped
        .trace_scope
        .as_ref()
        .map(|s| s.model.clone())
        .unwrap_or_default();
    let a = scoped.analysis();
    let seeds: Vec<ColumnRef> = match focus.column.as_deref() {
        Some(column) => vec![seed(&scoped, &key, column)?],
        None => {
            let mut names: BTreeSet<String> = scoped.output_columns(&key).into_iter().collect();
            names.extend(
                a.records
                    .keys()
                    .filter(|r| r.table == key)
                    .map(|r| r.column.clone()),
            );
            names.into_iter().map(|n| ColumnRef::new(&key, n)).collect()
        }
    };
    let mut edges = BTreeSet::new();
    walk_up(&scoped, &seeds, focus.depth, &mut edges);
    walk_down(&scoped, &seeds, focus.depth, &mut edges);
    let edges = sorted(edges);

    let (ancestors, descendants) = reach(&a.upstream, &key, focus.depth, focus.depth);
    let ordered = |found: BTreeMap<String, usize>| {
        let mut list: Vec<(usize, String)> = found.into_iter().map(|(k, d)| (d, k)).collect();
        list.sort();
        list.into_iter().map(|(_, k)| k).collect::<Vec<_>>()
    };

    let mut involved: BTreeSet<ColumnRef> = seeds.iter().map(ColumnRef::root).collect();
    for edge in &edges {
        involved.insert(edge.from.root());
        involved.insert(edge.to.root());
    }
    let rows = scoped.lineage_rows_where(|r| involved.contains(r), |r| scoped.trace_column(r));

    let entries: Vec<_> = scoped
        .all_diagnostics()
        .iter()
        .filter(|d| a.traced.contains(&d.model) || !scoped.models.contains_key(&d.model))
        .map(diagnostic_entry)
        .collect();
    Ok(TargetedLineage {
        model: key,
        column: focus.column.clone(),
        depth: focus.depth,
        upstream_models: ordered(ancestors),
        downstream_models: ordered(descendants),
        edges,
        rows,
        models_total: scoped.models.len(),
        models_analyzed: a
            .traced
            .iter()
            .filter(|k| scoped.models.contains_key(*k))
            .count(),
        completeness: build_completeness(&entries, &[]),
    })
}

/// Every column computed from one column, hop by hop.
#[derive(Debug, Clone)]
pub struct ColumnImpact {
    /// The resolved table key and the column.
    pub target: ColumnRef,
    /// Sorted by distance, then column.
    pub edges: Vec<LineageEdge>,
}

/// The columns built from `table.column` across the whole analysed pipeline, with the transform of
/// each hop. `depth` bounds the hops (unlimited when `None`).
pub fn column_impact(
    pipeline: &Pipeline,
    table: &str,
    column: &str,
    depth: Option<usize>,
) -> Result<ColumnImpact> {
    let key = pipeline
        .resolve_observed(table)
        .or_else(|| pipeline.resolve(table))
        .ok_or_else(|| PipelineError::Invalid("the table is not in the project".into()))?;
    let target = seed(pipeline, &key, column)?;
    let mut edges = BTreeSet::new();
    walk_down(pipeline, std::slice::from_ref(&target), depth, &mut edges);
    Ok(ColumnImpact {
        target,
        edges: sorted(edges),
    })
}

/// Every hop of column lineage in the analysed pipeline, one level (each column to the columns it
/// is built from). For a whole-project report: prefer [`targeted_lineage`] for a narrow question.
pub fn all_edges(pipeline: &Pipeline) -> Vec<LineageEdge> {
    let seeds: Vec<ColumnRef> = pipeline.analysis().records.keys().cloned().collect();
    let mut edges = BTreeSet::new();
    walk_up(pipeline, &seeds, Some(1), &mut edges);
    sorted(edges)
}
