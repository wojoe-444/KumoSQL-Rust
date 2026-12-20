//! Declared, parsed and observed table relationships for pipeline graphs.
//!
//! Mirrors `kumosql.graph` and the graph part of `kumosql.live_graph`. Edges come from three kinds
//! of evidence: dependencies the project *declares*, tables its SQL is *parsed* to read, and reads
//! *observed* in BigQuery job history (`INFORMATION_SCHEMA.JOBS`, adapted into [`ObservedRead`]).
//! Each edge carries its provenance and a confidence ([`edge_confidence`]).
//!
//! The result also has the shape a graph page needs: a topological order, upstream/downstream
//! maps, cycles (strongly connected components, found without recursion so a long chain or a big
//! cycle never overflows or loops), depth (longest path from a root, cycles collapsed), nodes
//! grouped by dataset, and [`GraphResult::focus`] for the neighbourhood of one node.
//! Job ids are only used to de-duplicate and are never serialized.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{PipelineError, Result};
use crate::pipeline::{reference_decorator, split_reference, Pipeline};
use crate::types::ExtraGap;

const SAMPLE_LIMIT: usize = 10;
const DECORATOR_SAMPLE_LIMIT: usize = 10;

// ------------------------------------------------------------------------ observations

/// One job that read tables into a destination.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObservedRead {
    pub job_id: String,
    /// ISO-8601 time, as given.
    pub creation_time: Option<String>,
    pub destination: Option<String>,
    pub referenced_tables: Vec<String>,
    /// Source-specific fields for filtering only (project, user, ...); never serialized in graphs.
    #[serde(default)]
    pub attributes: BTreeMap<String, Value>,
}

/// The dotted name of a table reference written as a string or an object
/// (`{projectId, datasetId, tableId}`, `{project_id, dataset_id, table_id}`, `{database, schema, name}`,
/// or a `tableReference` wrapper).
pub fn reference_label(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        Value::Object(map) => {
            if let Some(inner) = map.get("tableReference") {
                return reference_label(inner);
            }
            for keys in [
                ["projectId", "datasetId", "tableId"],
                ["project_id", "dataset_id", "table_id"],
                ["database", "schema", "name"],
                ["project", "dataset", "table"],
            ] {
                let parts: Vec<&str> = keys
                    .iter()
                    .filter_map(|k| map.get(*k).and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !parts.is_empty() {
                    return Some(parts.join("."));
                }
            }
            None
        }
        _ => None,
    }
}

impl ObservedRead {
    /// From one job-history record (a canonical record or an `INFORMATION_SCHEMA.JOBS` row).
    pub fn from_json(record: &Value) -> Result<Self> {
        let Some(map) = record.as_object() else {
            return Err(PipelineError::Invalid(
                "an observed read must be an object".into(),
            ));
        };
        let first = |keys: &[&str]| keys.iter().find_map(|k| map.get(*k)).cloned();
        let references = match first(&["referenced_tables", "references", "referencedTables"]) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.iter().filter_map(reference_label).collect(),
            Some(single @ (Value::String(_) | Value::Object(_))) => {
                reference_label(&single).into_iter().collect()
            }
            Some(_) => {
                return Err(PipelineError::Invalid(
                    "referenced_tables must be a sequence".into(),
                ));
            }
        };
        let reserved = [
            "job_id",
            "jobId",
            "creation_time",
            "creationTime",
            "destination",
            "destination_table",
            "destinationTable",
            "referenced_tables",
            "references",
            "referencedTables",
            "attributes",
        ];
        let mut attributes: BTreeMap<String, Value> = map
            .get("attributes")
            .and_then(Value::as_object)
            .map(|a| a.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        for (k, v) in map {
            if !reserved.contains(&k.as_str()) {
                attributes.insert(k.clone(), v.clone());
            }
        }
        Ok(ObservedRead {
            job_id: first(&["job_id", "jobId"])
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default(),
            creation_time: first(&["creation_time", "creationTime"])
                .and_then(|v| v.as_str().map(str::to_string)),
            destination: first(&["destination", "destination_table", "destinationTable"])
                .as_ref()
                .and_then(reference_label),
            referenced_tables: references,
            attributes,
        })
    }
}

// ------------------------------------------------------------------------ graph types

/// How much an edge can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// Map edge evidence to a confidence: declared and observed is high; parsed only from a model that
/// did not fully parse is low; anything else medium.
pub fn edge_confidence(
    declared: bool,
    parsed: bool,
    observed: bool,
    parse_incomplete: bool,
) -> Confidence {
    if declared && observed {
        Confidence::High
    } else if parsed && !declared && !observed && parse_incomplete {
        Confidence::Low
    } else {
        Confidence::Medium
    }
}

/// One node: a model, a declared source or a table outside the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    /// The lower-cased key: stable across spellings.
    pub id: String,
    /// The key as the project spells it.
    pub key: String,
    pub project: String,
    pub dataset: String,
    pub name: String,
    /// The model kind, `source`, `external` or `wildcard`.
    pub node_kind: String,
    /// Whether the node is a model or declared source of the project.
    pub resolved: bool,
    /// Longest path from a root (cycles collapsed to one step).
    pub depth: usize,
    /// On a dependency cycle.
    pub cyclic: bool,
}

/// One aggregated relationship with its evidence and confidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub upstream: String,
    pub downstream: String,
    pub declared: bool,
    pub parsed: bool,
    pub observed: bool,
    pub first_seen: Option<String>,
    pub last_seen: Option<String>,
    pub observed_count: usize,
    pub confidence: Confidence,
    pub decorator_samples: Vec<String>,
    pub decorator_count: usize,
}

impl GraphEdge {
    /// `both`, `declared` (declared or parsed) or `observed`.
    pub fn source(&self) -> &'static str {
        let static_evidence = self.declared || self.parsed;
        match (static_evidence, self.observed) {
            (true, true) => "both",
            (true, false) => "declared",
            _ => "observed",
        }
    }

    pub fn provenance(&self) -> Vec<&'static str> {
        [
            ("declared", self.declared),
            ("parsed", self.parsed),
            ("observed", self.observed),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name)
        .collect()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "upstream_id": self.upstream,
            "downstream_id": self.downstream,
            "source": self.source(),
            "provenance": self.provenance(),
            "declared": self.declared,
            "parsed": self.parsed,
            "observed": self.observed,
            "confidence": self.confidence,
            "first_seen": self.first_seen,
            "last_seen": self.last_seen,
            "observed_count": self.observed_count,
            "decorator_count": self.decorator_count,
            "decorator_samples": self.decorator_samples,
        })
    }
}

/// Options of [`build_query_graph`].
#[derive(Debug, Clone, Default)]
pub struct GraphOptions {
    /// Keep only observations whose attributes (or job fields) equal all of these.
    pub observation_scope: Option<BTreeMap<String, Value>>,
}

/// The graph with its analytics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphResult {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Node ids in topological order (a cycle's members together, by name).
    pub order: Vec<String>,
    /// True-cycle strongly connected components (more than one node, or a node reading itself).
    /// Components whose static cycles are all classified as benign in
    /// [`crate::cycles::CycleReport::benign`] are excluded unless observations add a separate cycle
    /// edge inside that component. A multi-cycle component appears once here while
    /// [`crate::cycles::CycleReport::cycles`] lists its elementary cycles (each carrying the same
    /// `component`).
    pub cycles: Vec<Vec<String>>,
    pub upstream: BTreeMap<String, BTreeSet<String>>,
    pub downstream: BTreeMap<String, BTreeSet<String>>,
    /// Node ids by dataset (`""` for nodes without one).
    pub datasets: BTreeMap<String, Vec<String>>,
    pub unresolved_observation_count: usize,
    pub unresolved_observation_samples: Vec<Value>,
    pub unattributed_observation_count: usize,
    pub unattributed_observation_samples: Vec<Value>,
    pub filtered_observation_count: usize,
    pub invalid_timestamp_count: usize,
    pub observation_scope_applied: bool,
}

impl GraphResult {
    pub fn node(&self, id: &str) -> Option<&GraphNode> {
        let id = id.to_lowercase();
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Depth of a node.
    pub fn depth(&self, id: &str) -> Option<usize> {
        self.node(id).map(|n| n.depth)
    }

    /// Nodes within `upstream_hops` above and `downstream_hops` below `id` (itself included).
    pub fn neighborhood(
        &self,
        id: &str,
        upstream_hops: usize,
        downstream_hops: usize,
    ) -> BTreeSet<String> {
        let id = id.to_lowercase();
        let mut keep = BTreeSet::from([id.clone()]);
        for (map, hops) in [
            (&self.upstream, upstream_hops),
            (&self.downstream, downstream_hops),
        ] {
            let mut frontier: VecDeque<(String, usize)> = VecDeque::from([(id.clone(), 0)]);
            let mut seen = BTreeSet::from([id.clone()]);
            while let Some((node, depth)) = frontier.pop_front() {
                if depth == hops {
                    continue;
                }
                for next in map.get(&node).into_iter().flatten() {
                    if seen.insert(next.clone()) {
                        keep.insert(next.clone());
                        frontier.push_back((next.clone(), depth + 1));
                    }
                }
            }
        }
        keep
    }

    /// The subgraph around `id`: its neighbourhood's nodes and the edges between them.
    pub fn focus(&self, id: &str, upstream_hops: usize, downstream_hops: usize) -> GraphResult {
        let keep = self.neighborhood(id, upstream_hops, downstream_hops);
        let nodes: Vec<GraphNode> = self
            .nodes
            .iter()
            .filter(|n| keep.contains(&n.id))
            .cloned()
            .collect();
        let edges: Vec<GraphEdge> = self
            .edges
            .iter()
            .filter(|e| keep.contains(&e.upstream) && keep.contains(&e.downstream))
            .cloned()
            .collect();
        let mut result = finish(nodes, edges);
        result.observation_scope_applied = self.observation_scope_applied;
        result
    }

    /// Gaps job history adds: references that matched nothing, statements without a destination.
    pub fn observed_gaps(&self) -> Vec<ExtraGap> {
        let mut gaps = Vec::new();
        if self.unresolved_observation_count > 0 {
            gaps.push(ExtraGap {
                asset: "job history".into(),
                kind: "unmatched_reference".into(),
                message: format!(
                    "{} observed table reference(s) matched no asset",
                    self.unresolved_observation_count
                ),
            });
        }
        if self.unattributed_observation_count > 0 {
            gaps.push(ExtraGap {
                asset: "job history".into(),
                kind: "unattributed_reads".into(),
                message: format!(
                    "{} observed statement(s) read graph tables without a destination asset",
                    self.unattributed_observation_count
                ),
            });
        }
        gaps
    }

    pub fn to_json(&self) -> Value {
        let mut diagnostics = Vec::new();
        for (code, count) in [
            ("unresolved_observation", self.unresolved_observation_count),
            (
                "unattributed_observation",
                self.unattributed_observation_count,
            ),
            ("invalid_observation_time", self.invalid_timestamp_count),
        ] {
            if count > 0 {
                diagnostics.push(json!({"code": code, "count": count, "scope_applied": self.observation_scope_applied}));
            }
        }
        json!({
            "nodes": self.nodes,
            "edges": self.edges.iter().map(GraphEdge::to_json).collect::<Vec<_>>(),
            "order": self.order,
            "cycles": self.cycles,
            "datasets": self.datasets,
            "unresolved_observations": {"count": self.unresolved_observation_count, "samples": self.unresolved_observation_samples},
            "unattributed_observations": {"count": self.unattributed_observation_count, "samples": self.unattributed_observation_samples},
            "filtered_observation_count": self.filtered_observation_count,
            "scope_applied": {"observations": self.observation_scope_applied},
            "diagnostics": diagnostics,
        })
    }
}

// ------------------------------------------------------------------------ building

#[derive(Default)]
struct Evidence {
    declared: bool,
    parsed: bool,
    observed: bool,
    parse_incomplete: bool,
    jobs: BTreeSet<String>,
    times: Vec<DateTime<Utc>>,
    decorators: BTreeSet<String>,
}

fn parts_of(key: &str) -> (String, String, String) {
    let parts: Vec<&str> = key.split('.').collect();
    match parts.as_slice() {
        [name] => (String::new(), String::new(), name.to_string()),
        [dataset, name] => (String::new(), dataset.to_string(), name.to_string()),
        [rest @ .., dataset, name] => (rest.join("."), dataset.to_string(), name.to_string()),
        [] => Default::default(),
    }
}

fn node_for(key: &str, kind: &str, resolved: bool) -> GraphNode {
    let (project, dataset, name) = parts_of(key);
    GraphNode {
        id: key.to_lowercase(),
        key: key.to_string(),
        project,
        dataset,
        name,
        node_kind: kind.to_string(),
        resolved,
        depth: 0,
        cyclic: false,
    }
}

/// Parse a job time (RFC 3339, `YYYY-MM-DD HH:MM:SS[.ffffff] UTC`, or naive taken as UTC).
pub fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    let trimmed = text
        .trim_end_matches(" UTC")
        .trim_end_matches('Z')
        .replace('T', " ");
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(t) = NaiveDateTime::parse_from_str(&trimmed, format) {
            return Some(t.and_utc());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(&trimmed, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|t| t.and_utc());
    }
    None
}

fn format_time(t: &DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn matches_scope(record: &ObservedRead, scope: &BTreeMap<String, Value>) -> bool {
    scope.iter().all(|(k, v)| {
        let found = match k.as_str() {
            "job_id" => Some(Value::String(record.job_id.clone())),
            "destination" => record.destination.clone().map(Value::String),
            _ => record.attributes.get(k).cloned(),
        };
        found.as_ref() == Some(v)
    })
}

/// Build the graph of `pipeline` with job-history observations.
pub fn build_query_graph(
    pipeline: &Pipeline,
    observed: &[ObservedRead],
    options: &GraphOptions,
) -> GraphResult {
    let a = pipeline.analysis();
    let mut nodes: BTreeMap<String, GraphNode> = BTreeMap::new();
    let mut evidence: BTreeMap<(String, String), Evidence> = BTreeMap::new();
    let add = |nodes: &mut BTreeMap<String, GraphNode>, node: GraphNode| match nodes.get(&node.id) {
        Some(previous) if previous.resolved || !node.resolved => {}
        _ => {
            nodes.insert(node.id.clone(), node);
        }
    };
    for (key, model) in &pipeline.models {
        add(&mut nodes, node_for(key, model.kind.as_str(), true));
    }
    for key in pipeline.sources.keys() {
        add(&mut nodes, node_for(key, "source", true));
    }
    let incomplete: BTreeSet<&str> = a
        .diagnostics
        .iter()
        .filter(|d| {
            matches!(
                d.code.as_str(),
                "parse_error" | "no_query" | "qualify_error" | "unparsed_operation"
            )
        })
        .map(|d| d.model.as_str())
        .collect();
    let kind_of = |key: &str| -> String {
        if let Some(m) = pipeline.models.get(key) {
            m.kind.as_str().to_string()
        } else if pipeline.sources.contains_key(key) {
            "source".to_string()
        } else {
            "external".to_string()
        }
    };
    let resolve_static = |reference: &str| -> (String, String, bool) {
        match pipeline.resolve(reference) {
            Some(key) => {
                let kind = kind_of(&key);
                (key, kind, true)
            }
            None => {
                let spelled = split_reference(reference).join(".");
                let kind = if spelled.contains('*') {
                    "wildcard"
                } else {
                    "external"
                };
                (spelled, kind.to_string(), false)
            }
        }
    };

    for (key, model) in &pipeline.models {
        let downstream = key.clone();
        for dependency in &model.dependencies {
            let (up, kind, resolved) = resolve_static(&dependency.key());
            if up.eq_ignore_ascii_case(&downstream) {
                continue;
            }
            add(&mut nodes, node_for(&up, &kind, resolved));
            evidence
                .entry((up.to_lowercase(), downstream.to_lowercase()))
                .or_default()
                .declared = true;
        }
        for table in a.parsed_tables.get(key).into_iter().flatten() {
            if table.contains("__sqlx_token_") {
                continue;
            }
            let (up, kind, resolved) = resolve_static(table);
            if up.eq_ignore_ascii_case(&downstream) {
                continue;
            }
            add(&mut nodes, node_for(&up, &kind, resolved));
            let item = evidence
                .entry((up.to_lowercase(), downstream.to_lowercase()))
                .or_default();
            item.parsed = true;
            item.parse_incomplete |= incomplete.contains(key.as_str());
            if kind == "wildcard" {
                for member in pipeline.wildcard_members(table) {
                    if member.eq_ignore_ascii_case(&downstream) {
                        continue;
                    }
                    let shard = evidence
                        .entry((member.to_lowercase(), downstream.to_lowercase()))
                        .or_default();
                    shard.parsed = true;
                    shard.parse_incomplete |= incomplete.contains(key.as_str());
                }
            }
        }
    }
    for (table, records) in &pipeline.manual_lineage {
        let (downstream, down_kind, down_resolved) = resolve_static(table);
        add(&mut nodes, node_for(&downstream, &down_kind, down_resolved));
        for record in records {
            for src in &record.sources {
                let (up, kind, resolved) = resolve_static(&src.table);
                if up.eq_ignore_ascii_case(&downstream) {
                    continue;
                }
                add(&mut nodes, node_for(&up, &kind, resolved));
                evidence
                    .entry((up.to_lowercase(), downstream.to_lowercase()))
                    .or_default()
                    .declared = true;
            }
        }
    }
    for (written, feeders) in &a.written_into {
        add(
            &mut nodes,
            node_for(
                written,
                &kind_of(written),
                pipeline.resolve(written).is_some(),
            ),
        );
        for feeder in feeders {
            if feeder.eq_ignore_ascii_case(written) {
                continue;
            }
            evidence
                .entry((feeder.to_lowercase(), written.to_lowercase()))
                .or_default()
                .parsed = true;
        }
    }

    let mut result = GraphResult {
        observation_scope_applied: options.observation_scope.is_some(),
        ..GraphResult::default()
    };
    let resolve_observed = |reference: &str| -> (String, String, bool) {
        match pipeline.resolve_observed(reference) {
            Some(key) => {
                let kind = kind_of(&key);
                (key, kind, true)
            }
            None => {
                let spelled = split_reference(reference).join(".");
                let kind = if spelled.contains('*') {
                    "wildcard"
                } else {
                    "external"
                };
                (spelled, kind.to_string(), false)
            }
        }
    };
    let sample = |samples: &mut Vec<Value>, value: Value| {
        if samples.len() < SAMPLE_LIMIT {
            samples.push(value);
        }
    };
    for (row, record) in observed.iter().enumerate() {
        if let Some(scope) = &options.observation_scope {
            if !matches_scope(record, scope) {
                result.filtered_observation_count += 1;
                continue;
            }
        }
        let time = record.creation_time.as_deref().and_then(parse_time);
        if record.creation_time.is_some() && time.is_none() {
            result.invalid_timestamp_count += 1;
        }
        let stamp = time.as_ref().map(format_time);
        let Some(destination) = record
            .destination
            .as_deref()
            .filter(|d| !d.trim().is_empty())
        else {
            result.unattributed_observation_count += 1;
            sample(
                &mut result.unattributed_observation_samples,
                json!({"reason": "missing_destination", "creation_time": stamp}),
            );
            for reference in &record.referenced_tables {
                if !resolve_observed(reference).2 {
                    result.unresolved_observation_count += 1;
                    sample(
                        &mut result.unresolved_observation_samples,
                        json!({"role": "reference", "identity": split_reference(reference).join(".")}),
                    );
                }
            }
            continue;
        };
        let (down, down_kind, down_resolved) = resolve_observed(destination);
        add(&mut nodes, node_for(&down, &down_kind, down_resolved));
        if !down_resolved {
            result.unresolved_observation_count += 1;
            sample(
                &mut result.unresolved_observation_samples,
                json!({"role": "destination", "identity": down}),
            );
        }
        if record.referenced_tables.is_empty() {
            result.unattributed_observation_count += 1;
            sample(
                &mut result.unattributed_observation_samples,
                json!({"reason": "no_references", "creation_time": stamp, "destination_id": down.to_lowercase()}),
            );
            continue;
        }
        let job = if record.job_id.is_empty() {
            format!("row:{row}")
        } else {
            record.job_id.clone()
        };
        let mut row_edges = BTreeSet::new();
        for reference in &record.referenced_tables {
            let (up, kind, resolved) = resolve_observed(reference);
            add(&mut nodes, node_for(&up, &kind, resolved));
            if !resolved {
                result.unresolved_observation_count += 1;
                sample(
                    &mut result.unresolved_observation_samples,
                    json!({"role": "reference", "identity": up, "downstream_id": down.to_lowercase()}),
                );
            }
            let edge = (up.to_lowercase(), down.to_lowercase());
            if edge.0 == edge.1 || !row_edges.insert(edge.clone()) {
                continue;
            }
            let item = evidence.entry(edge).or_default();
            item.observed = true;
            item.jobs.insert(job.clone());
            if let Some(decorator) = reference_decorator(reference) {
                item.decorators.insert(decorator);
            }
            if let Some(t) = time {
                item.times.push(t);
            }
        }
    }

    let edges: Vec<GraphEdge> = evidence
        .into_iter()
        .map(|((up, down), e)| GraphEdge {
            upstream: up,
            downstream: down,
            declared: e.declared,
            parsed: e.parsed,
            observed: e.observed,
            first_seen: e.times.iter().min().map(format_time),
            last_seen: e.times.iter().max().map(format_time),
            observed_count: e.jobs.len(),
            confidence: edge_confidence(e.declared, e.parsed, e.observed, e.parse_incomplete),
            decorator_samples: e
                .decorators
                .iter()
                .take(DECORATOR_SAMPLE_LIMIT)
                .cloned()
                .collect(),
            decorator_count: e.decorators.len(),
        })
        .collect();
    let mut finished = finish(nodes.into_values().collect(), edges);
    // Reconcile `graph.cycles` with `pipeline.cycle_report()`:
    // 1. Exclude SCCs whose static cycles are all classified as benign (e.g.
    //    `operations_dependency`, `assertion_ref`, `incremental_self_reference`), unless observed
    //    edges add a separate relationship inside the same component.
    // 2. Include true 1-node self-loops (e.g. `${self()}` or plain SQL self-reads on a
    //    non-incremental model) that `pipeline.cycle_report().cycles` reports.
    let report = pipeline.cycle_report();
    let normalize_comp = |comp: &[String]| -> Vec<String> {
        let mut out: Vec<String> = comp.iter().map(|s| s.to_lowercase()).collect();
        out.sort();
        out
    };
    let true_components: BTreeSet<Vec<String>> = report
        .cycles
        .iter()
        .map(|c| normalize_comp(&c.component))
        .collect();
    let benign_components: BTreeSet<Vec<String>> = report
        .benign
        .iter()
        .map(|c| normalize_comp(&c.component))
        .collect();
    let obs_only_edges: Vec<(&str, &str)> = finished
        .edges
        .iter()
        .filter(|e| e.observed && !e.declared && !e.parsed)
        .map(|e| (e.upstream.as_str(), e.downstream.as_str()))
        .collect();
    let mut changed_cycles = false;
    finished.cycles.retain(|scc| {
        let is_purely_benign = benign_components.contains(scc) && !true_components.contains(scc);
        if !is_purely_benign {
            return true;
        }
        let has_observed_edge = obs_only_edges.iter().any(|(u, d)| {
            scc.binary_search_by(|k| k.as_str().cmp(u)).is_ok()
                && scc.binary_search_by(|k| k.as_str().cmp(d)).is_ok()
        });
        if has_observed_edge {
            true
        } else {
            changed_cycles = true;
            false
        }
    });
    for cycle in &report.cycles {
        if cycle.models.len() == 1 {
            let member = cycle.models[0].to_lowercase();
            if !finished
                .cycles
                .iter()
                .any(|c| c.len() == 1 && c[0].eq_ignore_ascii_case(&member))
            {
                finished.cycles.push(vec![member]);
                changed_cycles = true;
            }
        }
    }
    if changed_cycles {
        finished.cycles.sort();
        let cyclic_nodes: BTreeSet<&str> = finished
            .cycles
            .iter()
            .flat_map(|c| c.iter().map(String::as_str))
            .collect();
        for node in &mut finished.nodes {
            node.cyclic = cyclic_nodes.contains(node.id.as_str());
        }
    }
    GraphResult {
        nodes: finished.nodes,
        edges: finished.edges,
        order: finished.order,
        cycles: finished.cycles,
        upstream: finished.upstream,
        downstream: finished.downstream,
        datasets: finished.datasets,
        ..result
    }
}

/// Compute maps, cycles, order, depth and dataset groups for nodes and edges.
fn finish(mut nodes: Vec<GraphNode>, edges: Vec<GraphEdge>) -> GraphResult {
    let ids: Vec<String> = nodes.iter().map(|n| n.id.clone()).collect();
    let index: BTreeMap<&str, usize> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut upstream: BTreeMap<String, BTreeSet<String>> =
        ids.iter().map(|i| (i.clone(), BTreeSet::new())).collect();
    let mut downstream = upstream.clone();
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); ids.len()];
    let mut self_loops = BTreeSet::new();
    for edge in &edges {
        let (Some(&u), Some(&d)) = (
            index.get(edge.upstream.as_str()),
            index.get(edge.downstream.as_str()),
        ) else {
            continue;
        };
        upstream
            .entry(edge.downstream.clone())
            .or_default()
            .insert(edge.upstream.clone());
        downstream
            .entry(edge.upstream.clone())
            .or_default()
            .insert(edge.downstream.clone());
        if u == d {
            self_loops.insert(u);
        }
        adjacency[u].push(d);
    }
    let components = tarjan(&adjacency);
    let mut component_of = vec![0usize; ids.len()];
    for (c, members) in components.iter().enumerate() {
        for &m in members {
            component_of[m] = c;
        }
    }
    let mut cycles: Vec<Vec<String>> = Vec::new();
    for members in &components {
        if members.len() > 1 || members.iter().any(|m| self_loops.contains(m)) {
            let mut names: Vec<String> = members.iter().map(|&m| ids[m].clone()).collect();
            names.sort();
            for &m in members {
                nodes[m].cyclic = true;
            }
            cycles.push(names);
        }
    }
    cycles.sort();
    // condensation: Kahn's order, longest-path depth
    let count = components.len();
    let mut indegree = vec![0usize; count];
    let mut next: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count];
    for (u, targets) in adjacency.iter().enumerate() {
        for &d in targets {
            let (cu, cd) = (component_of[u], component_of[d]);
            if cu != cd && next[cu].insert(cd) {
                indegree[cd] += 1;
            }
        }
    }
    let name_of = |c: usize| -> String {
        components[c]
            .iter()
            .map(|&m| ids[m].clone())
            .min()
            .unwrap_or_default()
    };
    let mut ready: BTreeSet<(String, usize)> = (0..count)
        .filter(|&c| indegree[c] == 0)
        .map(|c| (name_of(c), c))
        .collect();
    let mut depth = vec![0usize; count];
    let mut order = Vec::new();
    while let Some(first) = ready.iter().next().cloned() {
        ready.remove(&first);
        let c = first.1;
        let mut members: Vec<String> = components[c].iter().map(|&m| ids[m].clone()).collect();
        members.sort();
        order.extend(members);
        for &d in &next[c] {
            depth[d] = depth[d].max(depth[c] + 1);
            indegree[d] -= 1;
            if indegree[d] == 0 {
                ready.insert((name_of(d), d));
            }
        }
    }
    for (i, node) in nodes.iter_mut().enumerate() {
        node.depth = depth[component_of[i]];
    }
    let mut datasets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for node in &nodes {
        datasets
            .entry(node.dataset.to_lowercase())
            .or_default()
            .push(node.id.clone());
    }
    GraphResult {
        nodes,
        edges,
        order,
        cycles,
        upstream,
        downstream,
        datasets,
        ..GraphResult::default()
    }
}

/// Strongly connected components, iteratively (no recursion, so any size is safe).
pub(crate) fn tarjan(adjacency: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = adjacency.len();
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut components = Vec::new();
    let mut counter = 0usize;
    for start in 0..n {
        if index[start] != usize::MAX {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(start, 0)];
        index[start] = counter;
        low[start] = counter;
        counter += 1;
        stack.push(start);
        on_stack[start] = true;
        while let Some(&mut (v, ref mut next)) = work.last_mut() {
            if *next < adjacency[v].len() {
                let w = adjacency[v][*next];
                *next += 1;
                if index[w] == usize::MAX {
                    index[w] = counter;
                    low[w] = counter;
                    counter += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    work.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if low[v] == index[v] {
                    let mut component = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        component.push(w);
                        if w == v {
                            break;
                        }
                    }
                    components.push(component);
                }
            }
        }
    }
    components
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidence_rules() {
        assert_eq!(edge_confidence(true, false, true, false), Confidence::High);
        assert_eq!(edge_confidence(false, true, false, true), Confidence::Low);
        assert_eq!(
            edge_confidence(false, true, false, false),
            Confidence::Medium
        );
        assert_eq!(
            edge_confidence(false, false, true, false),
            Confidence::Medium
        );
    }

    #[test]
    fn reads_job_rows() {
        let row = json!({
            "job_id": "j1",
            "creation_time": "2026-03-01 10:00:00 UTC",
            "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "out"},
            "referenced_tables": [{"project_id": "p", "dataset_id": "d", "table_id": "in"}, "p.d.other$2026"],
            "user_email": "x"
        });
        let read = ObservedRead::from_json(&row).unwrap();
        assert_eq!(read.destination.as_deref(), Some("p.d.out"));
        assert_eq!(read.referenced_tables, ["p.d.in", "p.d.other$2026"]);
        assert!(read.attributes.contains_key("user_email"));
        assert_eq!(
            format_time(&parse_time(read.creation_time.as_deref().unwrap()).unwrap()),
            "2026-03-01T10:00:00Z"
        );
        assert!(parse_time("not a time").is_none());
        assert!(ObservedRead::from_json(&json!({"referenced_tables": 3})).is_err());
    }

    #[test]
    fn tarjan_handles_long_chains_and_cycles() {
        let n = 50_000;
        let mut adjacency: Vec<Vec<usize>> = (0..n)
            .map(|i| if i + 1 < n { vec![i + 1] } else { vec![] })
            .collect();
        adjacency[n - 1].push(n - 3);
        let components = tarjan(&adjacency);
        assert_eq!(components.iter().filter(|c| c.len() > 1).count(), 1);
        assert_eq!(components.iter().map(Vec::len).sum::<usize>(), n);
    }
}
