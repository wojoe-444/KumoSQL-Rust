//! `impact` of one column: every column built from it and every reader of those columns.
//!
//! The change report of `impact` names the models a change reaches. This adds the column level:
//! each downstream column with the transform class of the hop that built it, and each consumer
//! outside the project (from `--usage`) that reads the column or one built from it. Every entry
//! says where it came from: edges from the project's models or from the SQL of loaded job history,
//! consumers from BI workbooks, scheduled jobs or warehouse readers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use kumosql_pipeline::targeted::{count_edges, ColumnImpact, EdgeCounts, EdgeDirection};
use kumosql_pipeline::ChangeImpact;
use kumosql_refactor::consumer_usage::ConsumerUsage;
use serde::Serialize;
use serde_json::{json, Value};

use crate::lineage::RecordFormat;

/// What `impact` adds to its report, and how it writes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImpactView {
    /// Job histories (exports, manifests or job folders) whose SQL joins the project's lineage.
    /// The tables that the rows of an export record as read are readers too.
    pub jobs: Vec<PathBuf>,
    /// Stored procedures the jobs call and define nowhere (see
    /// [`crate::LineageView::procedures`]).
    pub procedures: Vec<PathBuf>,
    /// Report dependency files (version 1 JSON): what dashboards and other reports read.
    pub reports: Vec<PathBuf>,
    /// The models to list, by glob; the other readers are counted. Every model when this, `tags`
    /// and `folders` are empty.
    pub select: Vec<String>,
    /// List the models with one of these tags.
    pub tags: Vec<String>,
    /// List the models whose file is in one of these project-relative folders.
    pub folders: Vec<String>,
    /// Hops of column lineage to follow; unlimited when `None`.
    pub depth: Option<usize>,
    /// Counts only, for the column report.
    pub summary: bool,
    pub format: RecordFormat,
}

/// Counts of the consumers a column reaches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConsumerCounts {
    pub total: usize,
    /// `bi`, `jobs`, `warehouse` or `other`.
    pub by_source: BTreeMap<String, usize>,
    /// The `type` each consumer has in the usage export.
    pub by_type: BTreeMap<String, usize>,
}

/// The counts of a column impact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnImpactSummary {
    pub downstream: EdgeCounts,
    pub consumers: ConsumerCounts,
}

/// Every column built from the target and every consumer of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnImpactReport {
    /// `{node, column[, field]}`.
    pub target: Value,
    pub summary: ColumnImpactSummary,
    /// One entry per hop, nearest first; absent with `--summary`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edges: Option<Vec<Value>>,
    /// One entry per consumer and column it reads; absent with `--summary`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumers: Option<Vec<Value>>,
}

/// Where a consumer of this type comes from.
fn consumer_source(kind: &str) -> &'static str {
    match kind {
        "bi_workbook" | "dashboard" | "notebook" => "bi",
        "scheduled_job" | "scheduled_query" => "jobs",
        "warehouse_reader" | "service_account" => "warehouse",
        _ => "other",
    }
}

fn consumers_of(usage: &ConsumerUsage, impact: &ColumnImpact) -> Vec<Value> {
    // the target itself (distance 0), then each downstream column at its nearest distance
    let mut columns: BTreeMap<kumosql_pipeline::ColumnRef, usize> = BTreeMap::new();
    columns.insert(impact.target.root(), 0);
    for edge in &impact.edges {
        let root = edge.to.root();
        let nearest = columns.entry(root).or_insert(edge.distance);
        *nearest = (*nearest).min(edge.distance);
    }
    let mut out: Vec<Value> = Vec::new();
    for (column, distance) in &columns {
        let changed = BTreeSet::from([column.column.to_lowercase()]);
        for mut entry in usage.affected(&column.table, Some(&changed)) {
            let source = entry["type"].as_str().map_or("other", consumer_source);
            if let Some(fields) = entry.as_object_mut() {
                fields.remove("affected_columns");
                fields.insert("source".into(), json!(source));
                fields.insert("via".into(), column.to_row());
                fields.insert("distance".into(), json!(distance));
            }
            out.push(entry);
        }
    }
    let key = |e: &Value| {
        (
            e["distance"].as_u64().unwrap_or(0),
            e["via"]["node"].as_str().unwrap_or("").to_string(),
            e["via"]["column"].as_str().unwrap_or("").to_string(),
            e["type"].as_str().unwrap_or("").to_string(),
            e["consumer"].as_str().unwrap_or("").to_string(),
            e["table"].as_str().unwrap_or("").to_string(),
        )
    };
    out.sort_by_key(key);
    out
}

/// The report for one column: its downstream edges and the consumers `usage` names.
pub(crate) fn report(
    impact: &ColumnImpact,
    usage: Option<&ConsumerUsage>,
    summary_only: bool,
) -> ColumnImpactReport {
    let consumers = usage.map(|u| consumers_of(u, impact)).unwrap_or_default();
    let mut counts = ConsumerCounts {
        total: consumers.len(),
        ..ConsumerCounts::default()
    };
    for entry in &consumers {
        *counts
            .by_source
            .entry(entry["source"].as_str().unwrap_or("other").to_string())
            .or_default() += 1;
        *counts
            .by_type
            .entry(entry["type"].as_str().unwrap_or("other").to_string())
            .or_default() += 1;
    }
    ColumnImpactReport {
        target: impact.target.to_row(),
        summary: ColumnImpactSummary {
            downstream: count_edges(&impact.edges, EdgeDirection::Downstream),
            consumers: counts,
        },
        edges: (!summary_only).then(|| impact.edges.iter().map(|e| e.to_json()).collect()),
        consumers: (!summary_only).then_some(consumers),
    }
}

/// The NDJSON of a column report: its edges, then its consumers, then why some may be missing.
pub(crate) fn records(report: &ColumnImpactReport, change: &ChangeImpact) -> String {
    let edges = report
        .edges
        .iter()
        .flatten()
        .map(|edge| crate::records::record("impact", "edge", edge.clone()));
    let consumers = report
        .consumers
        .iter()
        .flatten()
        .map(|consumer| crate::records::record("impact", "consumer", consumer.clone()));
    let incomplete = (!change.complete).then(|| {
        crate::records::incomplete(
            "impact",
            change.incomplete_reasons.iter().map(String::as_str),
        )
    });
    crate::records::render(edges.chain(consumers).chain(incomplete))
}
