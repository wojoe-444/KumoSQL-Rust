//! Pipeline untangling metric and upstream usage rollup.
//!
//! This module scores a [`Pipeline`] along four orthogonal, deterministic dimensions so teams can
//! measure whether a refactor actually reduces maintenance surface instead of shifting complexity:
//!
//! 1. **Complexity**: per-model structural complexity from [`kumosql_sql::complexity`] raised to
//!    a superlinear exponent `alpha > 1` (preventing teams from gaming the metric by inlining
//!    several moderate models into one monolithic query), plus a fixed per-model cost, scaled by
//!    whether the model is hand-maintained or generated. A model is generated when the config says
//!    so (`generated_models`, `generated_tags`, `generated_paths`) or when its file carries the
//!    generated-file marker ([`kumosql_pipeline::generated_files`], `Pipeline::generated_files`).
//! 2. **Duplication**: exact duplicate SELECTs ([`crate::duplicates::duplicate_selects`]),
//!    near-duplicate SELECT clusters ([`crate::duplicates::near_duplicate_selects`]), repeated
//!    non-trivial expressions and `CASE`/crosswalk ladders ([`crate::expression_search`]), and
//!    repeated shared join shapes ([`crate::view_candidates::mine`]).
//! 3. **Wrappers**: pure reshape or pass-through models identified by
//!    [`kumosql_pipeline::transforms::transform_summary`], exempting generated models and models
//!    explicitly marked as endpoints.
//! 4. **DAG tangle**: report-on-report (consumer-on-consumer) chains, excessive DAG depth beyond
//!    `depth_threshold`, diamond re-joins where distinct upstream branches from a shared ancestor
//!    apply differing row-dropping filter scopes, and (when usage is supplied) unused orphan models.
//!
//! [`UsageTable`] reads flat CSV or JSON usage exports locally and read-only, with bounded file
//! and row limits and non-leaking error messages. [`rollup_usage`] attributes downstream usage
//! upstream over the DAG without double-counting consumers across diamond paths.
//!
//! All outputs are deterministic (`BTreeMap`/`BTreeSet` ordering, floats rounded to 4 decimal
//! places) and no network calls, telemetry, or file writes occur.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::Read;
use std::path::Path;

use kumosql_pipeline::transforms::transform_summary;
use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_sql::ast::{BinaryOperator, Expr, Query, Select, SetExpr, TableFactor};
use kumosql_sql::parser::parse_query;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::duplicates::{
    find_duplicates_with_sites, find_near_duplicates_with_sites, precompute_sites, NearOptions,
};
use crate::expression_search::{build_untangle_index, canonical_root};
use crate::sqlutil::digest16;
use crate::sqlutil::select_sites;
use crate::untangle_drift::{drift_pair, DiamondDrift, DriftMemo};
use crate::untangle_groups::{
    axis_of_kind, axis_reports, axis_weight, build_groupings, diff_groups, groups_of,
    model_axis_scores, AxisReport, GroupBy, GroupDelta, GroupingReport,
};
use crate::untangle_noise::{FindingsSummary, SuppressionReport};
use crate::view_candidates::{mine_report_parsed, MAX_TABLES as VIEW_MAX_TABLES};

/// Maximum accepted byte length of a usage CSV or JSON file.
pub const MAX_USAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum accepted row count in a usage table.
pub const MAX_USAGE_ROWS: usize = 100_000;

/// Minimum AST node count for exact duplicate SELECT scoring.
const EXACT_DUP_MIN_NODES: usize = 8;
/// Minimum AST node count for near-duplicate SELECT scoring.
const NEAR_DUP_MIN_NODES: usize = 10;
/// Minimum shingle Jaccard similarity for near-duplicate SELECT scoring.
const NEAR_DUP_THRESHOLD: f64 = 0.7;
/// Minimum canonical text length for generic repeated expression scoring.
const MIN_EXPR_LEN: usize = 10;
/// Tolerance for classifying score deltas as improved or regressed.
const DELTA_EPSILON: f64 = 1e-6;

/// Error returned when reading or parsing a [`UsageTable`].
///
/// Messages describe the structural problem without quoting raw row values or file contents.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UsageError(pub String);

fn round4(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    let v = (x * 10_000.0).round() / 10_000.0;
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn strip_ticks(name: &str) -> String {
    name.trim().replace('`', "")
}

fn normalize_key(name: &str) -> String {
    strip_ticks(name).to_lowercase()
}

fn normalize_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    replaced
        .strip_prefix("./")
        .unwrap_or(&replaced)
        .to_lowercase()
}

// ------------------------------------------------------------------ usage table

/// One row of flat table/model usage data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub table: String,
    pub query_count: u64,
    pub report_views: u64,
    pub dashboard_views: u64,
    #[serde(default)]
    pub extra: BTreeMap<String, f64>,
}

/// Flat usage export loaded from CSV or JSON.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTable {
    pub rows: Vec<UsageRow>,
}

enum UsageField<'a> {
    Table,
    QueryCount,
    ReportViews,
    DashboardViews,
    Extra(&'a str),
}

fn classify_header(raw: &str) -> Option<UsageField<'_>> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "table_name" | "table" | "model" | "model_name" | "target" => Some(UsageField::Table),
        "query_count" | "query_count_last_10_days" | "queries" | "reads" => {
            Some(UsageField::QueryCount)
        }
        "report_views" => Some(UsageField::ReportViews),
        "dashboard_views" => Some(UsageField::DashboardViews),
        _ => Some(UsageField::Extra(trimmed)),
    }
}

fn parse_u64_str(raw: &str, col: &str, row_num: usize) -> Result<u64, UsageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    trimmed.parse::<u64>().map_err(|_| {
        UsageError(format!(
            "invalid non-negative integer in usage column '{col}' at row {row_num}"
        ))
    })
}

fn parse_u64_json(value: &Value, col: &str, row_num: usize) -> Result<u64, UsageError> {
    match value {
        Value::Null => Ok(0),
        Value::Number(n) => n.as_u64().ok_or_else(|| {
            UsageError(format!(
                "invalid non-negative integer in usage field '{col}' at row {row_num}"
            ))
        }),
        Value::String(s) => parse_u64_str(s, col, row_num),
        _ => Err(UsageError(format!(
            "invalid non-negative integer in usage field '{col}' at row {row_num}"
        ))),
    }
}

impl UsageTable {
    /// Load a CSV or JSON usage export from disk with bounded size.
    pub fn load(path: &Path) -> Result<Self, UsageError> {
        let file = kumosql_core::fs_paths::open_file(path)
            .map_err(|_| UsageError("the usage file could not be opened".to_string()))?;
        let mut text = String::new();
        file.take(MAX_USAGE_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .map_err(|_| UsageError("the usage file is not valid UTF-8 text".to_string()))?;
        if text.len() > MAX_USAGE_BYTES {
            return Err(UsageError(format!(
                "the usage file exceeds the {MAX_USAGE_BYTES}-byte limit"
            )));
        }
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("json") => Self::from_json(&text),
            Some("csv") => Self::from_csv(&text),
            _ => Self::parse(&text),
        }
    }

    /// Parse usage text, auto-detecting JSON (array/object) vs CSV.
    pub fn parse(text: &str) -> Result<Self, UsageError> {
        if text.len() > MAX_USAGE_BYTES {
            return Err(UsageError(format!(
                "usage input exceeds the {MAX_USAGE_BYTES}-byte limit"
            )));
        }
        let trimmed = text.trim_start_matches('\u{feff}').trim_start();
        if trimmed.starts_with('[') || trimmed.starts_with('{') {
            Self::from_json(text)
        } else {
            Self::from_csv(text)
        }
    }

    /// Parse a usage table from CSV text with case-insensitive header aliases.
    pub fn from_csv(text: &str) -> Result<Self, UsageError> {
        if text.len() > MAX_USAGE_BYTES {
            return Err(UsageError(format!(
                "usage CSV exceeds the {MAX_USAGE_BYTES}-byte limit"
            )));
        }
        let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .flexible(false)
            .trim(csv::Trim::All)
            .from_reader(clean.as_bytes());
        let headers = reader
            .headers()
            .map_err(|_| UsageError("usage CSV headers could not be parsed".to_string()))?
            .clone();
        if headers.is_empty() {
            return Err(UsageError("usage CSV is empty".to_string()));
        }
        let mut has_table_col = false;
        let fields: Vec<Option<UsageField<'_>>> = headers
            .iter()
            .map(|h| {
                let classified = classify_header(h);
                if matches!(classified, Some(UsageField::Table)) {
                    has_table_col = true;
                }
                classified
            })
            .collect();
        if !has_table_col {
            return Err(UsageError(
                "usage CSV is missing a table column (expected table_name, table, model, model_name, or target)"
                    .to_string(),
            ));
        }

        let mut rows = Vec::new();
        for (idx, record) in reader.records().enumerate() {
            let row_num = idx + 1;
            if rows.len() >= MAX_USAGE_ROWS {
                return Err(UsageError(format!(
                    "usage CSV exceeds the {MAX_USAGE_ROWS}-row limit"
                )));
            }
            let record = record
                .map_err(|_| UsageError(format!("usage CSV row {row_num} could not be parsed")))?;
            let mut row = UsageRow::default();
            for (col_idx, cell) in record.iter().enumerate() {
                let Some(field) = fields.get(col_idx).and_then(|f| f.as_ref()) else {
                    continue;
                };
                match field {
                    UsageField::Table => {
                        if row.table.is_empty() && !cell.trim().is_empty() {
                            row.table = strip_ticks(cell);
                        }
                    }
                    UsageField::QueryCount => {
                        row.query_count = parse_u64_str(cell, "query_count", row_num)?;
                    }
                    UsageField::ReportViews => {
                        row.report_views = parse_u64_str(cell, "report_views", row_num)?;
                    }
                    UsageField::DashboardViews => {
                        row.dashboard_views = parse_u64_str(cell, "dashboard_views", row_num)?;
                    }
                    UsageField::Extra(name) => {
                        let trimmed = cell.trim();
                        if !trimmed.is_empty() {
                            if let Ok(num) = trimmed.parse::<f64>() {
                                if num.is_finite() {
                                    row.extra.insert(name.to_ascii_lowercase(), round4(num));
                                }
                            }
                        }
                    }
                }
            }
            if row.table.is_empty() {
                return Err(UsageError(format!(
                    "missing table name in usage CSV row {row_num}"
                )));
            }
            rows.push(row);
        }
        Ok(UsageTable { rows })
    }

    /// Parse a usage table from JSON (array of objects, `{"rows": [...]}`, or `{"usage": [...]}`).
    pub fn from_json(text: &str) -> Result<Self, UsageError> {
        if text.len() > MAX_USAGE_BYTES {
            return Err(UsageError(format!(
                "usage JSON exceeds the {MAX_USAGE_BYTES}-byte limit"
            )));
        }
        let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
        let value: Value = serde_json::from_str(clean)
            .map_err(|_| UsageError("usage input is not valid JSON".to_string()))?;
        let items = match &value {
            Value::Array(arr) => arr.as_slice(),
            Value::Object(map) => {
                if let Some(arr) = map.get("rows").and_then(Value::as_array) {
                    arr.as_slice()
                } else if let Some(arr) = map.get("usage").and_then(Value::as_array) {
                    arr.as_slice()
                } else {
                    for key in ["jobs", "dashboards", "consumers", "data"] {
                        if let Some(arr) = map.get(key).and_then(Value::as_array) {
                            if !arr.is_empty() {
                                let has_table_ref = arr.iter().any(|item| {
                                    item.as_object().is_some_and(|obj| {
                                        obj.keys().any(|k| {
                                            let norm = k
                                                .trim()
                                                .trim_start_matches('\u{feff}')
                                                .to_ascii_lowercase()
                                                .replace([' ', '-'], "_");
                                            matches!(
                                                norm.as_str(),
                                                "table"
                                                    | "table_name"
                                                    | "referenced_table"
                                                    | "target"
                                                    | "model"
                                                    | "model_name"
                                                    | "tables"
                                                    | "referenced_tables"
                                                    | "reads"
                                                    | "query"
                                                    | "query_text"
                                                    | "statistics"
                                            )
                                        })
                                    })
                                });
                                if !has_table_ref {
                                    return Err(UsageError(format!(
                                        "usage JSON '{key}' array is present, but none of its entries contain table references"
                                    )));
                                }
                            }
                        }
                    }
                    return Err(UsageError(
                        "usage JSON object must contain a 'rows' or 'usage' array (consumer exports also accept 'jobs', 'data', 'consumers', or 'dashboards')"
                            .to_string(),
                    ));
                }
            }
            _ => {
                return Err(UsageError(
                    "usage JSON must be an array of objects or an object with 'rows' or 'usage' (consumer exports also accept 'jobs', 'data', 'consumers', or 'dashboards')"
                        .to_string(),
                ));
            }
        };
        if items.len() > MAX_USAGE_ROWS {
            return Err(UsageError(format!(
                "usage JSON exceeds the {MAX_USAGE_ROWS}-row limit"
            )));
        }

        let mut rows = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let row_num = idx + 1;
            let obj = item
                .as_object()
                .ok_or_else(|| UsageError(format!("usage JSON row {row_num} must be an object")))?;
            let mut row = UsageRow::default();
            // Sort keys so duplicate alias resolution is deterministic.
            let mut keys: Vec<&String> = obj.keys().collect();
            keys.sort();
            for key in keys {
                let val = &obj[key];
                let Some(field) = classify_header(key) else {
                    continue;
                };
                match field {
                    UsageField::Table => {
                        if row.table.is_empty() {
                            if let Some(s) = val.as_str() {
                                row.table = strip_ticks(s);
                            } else if !val.is_null() {
                                return Err(UsageError(format!(
                                    "usage JSON field 'table' at row {row_num} must be a string"
                                )));
                            }
                        }
                    }
                    UsageField::QueryCount => {
                        row.query_count = parse_u64_json(val, "query_count", row_num)?;
                    }
                    UsageField::ReportViews => {
                        row.report_views = parse_u64_json(val, "report_views", row_num)?;
                    }
                    UsageField::DashboardViews => {
                        row.dashboard_views = parse_u64_json(val, "dashboard_views", row_num)?;
                    }
                    UsageField::Extra(name) => {
                        if let Some(num) = val.as_f64() {
                            if num.is_finite() {
                                row.extra.insert(name.to_ascii_lowercase(), round4(num));
                            }
                        }
                    }
                }
            }
            if row.table.is_empty() {
                return Err(UsageError(format!(
                    "missing table name in usage JSON row {row_num}"
                )));
            }
            rows.push(row);
        }
        Ok(UsageTable { rows })
    }
}

// ------------------------------------------------------------------ usage rollup

/// Aggregated usage counters for a single model or rollup set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageMetrics {
    pub query_count: u64,
    pub report_views: u64,
    pub dashboard_views: u64,
    #[serde(default)]
    pub extra: BTreeMap<String, f64>,
}

impl UsageMetrics {
    fn add_row(&mut self, row: &UsageRow) {
        self.query_count = self.query_count.saturating_add(row.query_count);
        self.report_views = self.report_views.saturating_add(row.report_views);
        self.dashboard_views = self.dashboard_views.saturating_add(row.dashboard_views);
        for (k, v) in &row.extra {
            if v.is_finite() {
                let entry = self.extra.entry(k.clone()).or_insert(0.0);
                *entry = round4(*entry + *v);
            }
        }
    }

    fn add_metrics(&mut self, other: &UsageMetrics) {
        self.query_count = self.query_count.saturating_add(other.query_count);
        self.report_views = self.report_views.saturating_add(other.report_views);
        self.dashboard_views = self.dashboard_views.saturating_add(other.dashboard_views);
        for (k, v) in &other.extra {
            if v.is_finite() {
                let entry = self.extra.entry(k.clone()).or_insert(0.0);
                *entry = round4(*entry + *v);
            }
        }
    }

    fn is_zero(&self) -> bool {
        self.query_count == 0 && self.report_views == 0 && self.dashboard_views == 0
    }
}

/// Direct and rolled-up usage for one pipeline model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: String,
    pub direct: UsageMetrics,
    pub rolled_up: UsageMetrics,
    pub downstream_consumers: Vec<String>,
}

/// Result of rolling up a [`UsageTable`] across a [`Pipeline`] DAG.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageRollupReport {
    pub models: BTreeMap<String, ModelUsage>,
    pub unmatched_tables: Vec<String>,
    pub matched_rows: usize,
    pub total_rows: usize,
}

struct ModelNameIndex {
    exact: BTreeMap<String, String>,
    dataset_table: BTreeMap<String, Option<String>>,
    bare: BTreeMap<String, Option<String>>,
}

impl ModelNameIndex {
    fn build(pipeline: &Pipeline) -> Self {
        let mut exact = BTreeMap::new();
        let mut dataset_table: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut bare: BTreeMap<String, Option<String>> = BTreeMap::new();

        for (key, model) in &pipeline.models {
            exact.insert(normalize_key(key), key.clone());
            if !model.target.schema.is_empty() && !model.target.name.is_empty() {
                let dt = format!("{}.{}", model.target.schema, model.target.name).to_lowercase();
                match dataset_table.get(&dt) {
                    None => {
                        dataset_table.insert(dt, Some(key.clone()));
                    }
                    Some(Some(existing)) if existing != key => {
                        dataset_table.insert(dt, None);
                    }
                    _ => {}
                }
            }
            let b = model.target.name.to_lowercase();
            if !b.is_empty() {
                match bare.get(&b) {
                    None => {
                        bare.insert(b, Some(key.clone()));
                    }
                    Some(Some(existing)) if existing != key => {
                        bare.insert(b, None);
                    }
                    _ => {}
                }
            }
        }
        ModelNameIndex {
            exact,
            dataset_table,
            bare,
        }
    }

    fn resolve(&self, raw: &str) -> Option<&str> {
        let norm = normalize_key(raw);
        if norm.is_empty() {
            return None;
        }
        if let Some(key) = self.exact.get(&norm) {
            return Some(key.as_str());
        }
        if let Some(Some(key)) = self.dataset_table.get(&norm) {
            return Some(key.as_str());
        }
        if let Some(Some(key)) = self.bare.get(&norm) {
            return Some(key.as_str());
        }
        None
    }
}

/// Resolve usage rows onto pipeline models and roll downstream usage upstream without
/// double-counting across diamond paths.
pub fn rollup_usage(pipeline: &Pipeline, usage: &UsageTable) -> UsageRollupReport {
    let index = ModelNameIndex::build(pipeline);
    let mut direct_by_model: BTreeMap<String, UsageMetrics> = pipeline
        .models
        .keys()
        .map(|k| (k.clone(), UsageMetrics::default()))
        .collect();
    let mut unmatched = BTreeSet::new();
    let mut matched_rows = 0usize;

    for row in &usage.rows {
        match index.resolve(&row.table) {
            Some(key) => {
                matched_rows += 1;
                direct_by_model
                    .entry(key.to_string())
                    .or_default()
                    .add_row(row);
            }
            None => {
                let norm = normalize_key(&row.table);
                if !norm.is_empty() {
                    unmatched.insert(norm);
                }
            }
        }
    }

    let downstream = pipeline.downstream();
    let mut models = BTreeMap::new();
    for key in pipeline.models.keys() {
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        if let Some(children) = downstream.get(key) {
            for child in children {
                if child != key && visited.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if let Some(children) = downstream.get(&curr) {
                for child in children {
                    if child != key && visited.insert(child.clone()) {
                        queue.push_back(child.clone());
                    }
                }
            }
        }

        let downstream_consumers: Vec<String> = visited
            .into_iter()
            .filter(|c| pipeline.models.contains_key(c))
            .collect();
        let direct = direct_by_model.get(key).cloned().unwrap_or_default();
        let mut rolled_up = direct.clone();
        for consumer in &downstream_consumers {
            if let Some(c_direct) = direct_by_model.get(consumer) {
                rolled_up.add_metrics(c_direct);
            }
        }
        models.insert(
            key.clone(),
            ModelUsage {
                model: key.clone(),
                direct,
                rolled_up,
                downstream_consumers,
            },
        );
    }

    UsageRollupReport {
        models,
        unmatched_tables: unmatched.into_iter().collect(),
        matched_rows,
        total_rows: usage.rows.len(),
    }
}

// ------------------------------------------------------------------ metric config & types

/// Configurable weights for [`score_pipeline`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntangleWeights {
    /// Superlinear exponent applied to raw model complexity (`> 1` penalizes mega-queries).
    pub alpha: f64,
    /// Fixed per-model cost (prevents scattering trivial tables for free).
    pub fixed_model_cost: f64,
    /// Weight applied to `raw_complexity.powf(alpha)`.
    pub complexity_weight: f64,
    /// Multiplier for hand-maintained models.
    pub hand_maintained_multiplier: f64,
    /// Multiplier for generated models (e.g., compiled cubes or templated rollups).
    pub generated_multiplier: f64,
    /// Weight for exact/near duplicates, repeated expressions/ladders, and shared join shapes.
    pub duplication_weight: f64,
    /// Penalty for each non-exempt pure reshape/pass-through wrapper model.
    pub wrapper_weight: f64,
    /// Penalty per report-on-report / consumer-on-consumer edge.
    pub chain_weight: f64,
    /// Penalty per model/ancestor pair with drifted row-dropping filters across diamond branches.
    pub diamond_drift_weight: f64,
    /// Penalty per DAG level beyond `depth_threshold`.
    pub depth_weight: f64,
    /// Maximum unpenalized DAG depth.
    pub depth_threshold: usize,
    /// Penalty per unused query model when usage data is supplied.
    pub orphan_weight: f64,
}

impl Default for UntangleWeights {
    fn default() -> Self {
        UntangleWeights {
            alpha: 1.35,
            fixed_model_cost: 2.0,
            complexity_weight: 1.0,
            hand_maintained_multiplier: 1.0,
            generated_multiplier: 0.1,
            duplication_weight: 1.5,
            wrapper_weight: 1.5,
            chain_weight: 2.0,
            diamond_drift_weight: 2.5,
            depth_weight: 0.5,
            depth_threshold: 4,
            orphan_weight: 1.0,
        }
    }
}

/// Configuration passed to [`score_pipeline`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UntangleConfig {
    #[serde(default)]
    pub weights: UntangleWeights,
    #[serde(default)]
    pub generated_tags: BTreeSet<String>,
    #[serde(default)]
    pub generated_paths: Vec<String>,
    #[serde(default)]
    pub generated_models: BTreeSet<String>,
    #[serde(default)]
    pub endpoint_models: BTreeSet<String>,
    /// Named groups of tags (`tag-group` grouping).
    #[serde(default)]
    pub tag_groups: BTreeMap<String, Vec<String>>,
    /// Multiplier per score axis (see [`crate::untangle_groups::AXES`]); an axis not listed
    /// counts once. The weighted axes add up to `total_score`.
    #[serde(default)]
    pub score_weights: BTreeMap<String, f64>,
    /// Groupings to report, in order.
    #[serde(default)]
    pub group_by: Vec<GroupBy>,
}

/// Sub-component breakdown of duplication penalties.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DuplicationBreakdown {
    pub exact_duplicates: f64,
    pub near_duplicates: f64,
    pub repeated_expressions: f64,
    pub repeated_case_ladders: f64,
    pub shared_join_shapes: f64,
}

impl DuplicationBreakdown {
    fn total(&self) -> f64 {
        round4(
            self.exact_duplicates
                + self.near_duplicates
                + self.repeated_expressions
                + self.repeated_case_ladders
                + self.shared_join_shapes,
        )
    }

    fn delta(&self, before: &Self) -> Self {
        DuplicationBreakdown {
            exact_duplicates: round4(self.exact_duplicates - before.exact_duplicates),
            near_duplicates: round4(self.near_duplicates - before.near_duplicates),
            repeated_expressions: round4(self.repeated_expressions - before.repeated_expressions),
            repeated_case_ladders: round4(
                self.repeated_case_ladders - before.repeated_case_ladders,
            ),
            shared_join_shapes: round4(self.shared_join_shapes - before.shared_join_shapes),
        }
    }
}

/// Sub-component breakdown of DAG tangle penalties.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DagTangleBreakdown {
    pub report_chains: f64,
    pub diamond_drift: f64,
    pub excess_depth: f64,
    pub orphans: f64,
}

impl DagTangleBreakdown {
    fn total(&self) -> f64 {
        round4(self.report_chains + self.diamond_drift + self.excess_depth + self.orphans)
    }

    fn delta(&self, before: &Self) -> Self {
        DagTangleBreakdown {
            report_chains: round4(self.report_chains - before.report_chains),
            diamond_drift: round4(self.diamond_drift - before.diamond_drift),
            excess_depth: round4(self.excess_depth - before.excess_depth),
            orphans: round4(self.orphans - before.orphans),
        }
    }
}

/// Top-level component breakdown of an [`UntangleReport`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UntangleComponents {
    pub complexity: f64,
    pub duplication: f64,
    pub duplication_breakdown: DuplicationBreakdown,
    pub wrappers: f64,
    pub dag_tangle: f64,
    pub dag_tangle_breakdown: DagTangleBreakdown,
}

/// Per-model scoring details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUntangleScore {
    pub model: String,
    pub kind: String,
    pub path: Option<String>,
    pub generated: bool,
    pub endpoint: bool,
    pub raw_complexity: f64,
    pub complexity_estimated: bool,
    pub complexity_score: f64,
    pub is_wrapper: bool,
    pub wrapper_penalty: f64,
    pub dag_depth: usize,
    pub orphan: bool,
}

/// One actionable finding contributing to an untangling score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntangleFinding {
    pub kind: String,
    pub penalty: f64,
    pub models: Vec<String>,
    pub detail: String,
    /// A stable id: 16 hex characters derived from the kind, the normalized SQL the finding is
    /// about (never raw text or line numbers) and the model keys. Reformatting a model keeps it.
    #[serde(default)]
    pub fingerprint: String,
    /// The score axis the penalty belongs to.
    #[serde(default)]
    pub axis: String,
    /// Size in AST nodes of the duplicated SELECT or expression, when the finding has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes: Option<usize>,
    /// Impact rank key: size (nodes, or 1) x copies (models) x readers (1 + models downstream).
    #[serde(default)]
    pub impact: f64,
    /// Where the copies are: one entry per model and place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sites: Vec<FindingSite>,
    /// The groups of the finding's models, per grouping (`--group-by`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Vec<String>>,
    /// For `diamond_drift`: the branch pairs, how their filters differ and checked examples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<DiamondDrift>,
    /// For `repeated_expression`: the digest of the whole normalized expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// For `repeated_expression`: the normalized expression (table qualifiers removed), cut after
    /// [`MAX_SHOWN_EXPRESSION`] characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    /// For `repeated_expression`: table columns of the project that already compute it from the
    /// same columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub computed_by: Vec<ExistingColumn>,
}

/// A column of a model that computes a repeated expression.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExistingColumn {
    pub model: String,
    pub column: String,
}

/// The longest [`UntangleFinding::expression`], in characters.
pub const MAX_SHOWN_EXPRESSION: usize = 160;

/// The expression on one line, cut to [`MAX_SHOWN_EXPRESSION`] characters. Line breaks inside
/// string literals are already escapes in printed SQL.
fn shown_expression(text: &str) -> String {
    let line = text
        .split(['\n', '\r'])
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    match line.char_indices().nth(MAX_SHOWN_EXPRESSION) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    }
}

/// One place a finding's repeated code sits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FindingSite {
    pub model: String,
    /// `column 3`, `WHERE`, `query`, `cte:name` ... (not a line number).
    pub place: String,
    /// How many times the code occurs at this place.
    pub count: usize,
}

/// Every finding kind.
pub const FINDING_KINDS: [&str; 10] = [
    "exact_duplicate",
    "near_duplicate",
    "repeated_expression",
    "repeated_case_ladder",
    "shared_join_shape",
    "wrapper_model",
    "report_chain",
    "diamond_drift",
    "excess_depth",
    "orphan_model",
];

impl UntangleFinding {
    /// A finding. `key` is the normalized text the finding is about (empty when the kind and the
    /// models say it all).
    fn new(kind: &str, penalty: f64, models: Vec<String>, detail: String, key: &str) -> Self {
        let fingerprint = finding_fingerprint(kind, key, &models);
        UntangleFinding {
            kind: kind.to_string(),
            penalty,
            models,
            detail,
            fingerprint,
            axis: axis_of_kind(kind).to_string(),
            nodes: None,
            impact: 0.0,
            sites: Vec::new(),
            groups: BTreeMap::new(),
            drift: None,
            hash: None,
            expression: None,
            computed_by: Vec::new(),
        }
    }
}

/// The stable id of a finding: a digest of its kind, the normalized `key` and its model keys.
pub fn finding_fingerprint(kind: &str, key: &str, models: &[String]) -> String {
    digest16(&format!("{kind}\u{0}{key}\u{0}{}", models.join("\u{1}")))
}

/// An analysis gap where part of a model could not be scored directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntangleUnknown {
    pub model: String,
    pub code: String,
    pub reason: String,
}

/// Complete untangling score report for a pipeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntangleReport {
    pub total_score: f64,
    pub components: UntangleComponents,
    pub weights: UntangleWeights,
    pub models: Vec<ModelUntangleScore>,
    pub findings: Vec<UntangleFinding>,
    pub usage_rollup: Option<UsageRollupReport>,
    pub unknown: Vec<UntangleUnknown>,
    /// The score axes with a total and a per-model share each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub axes: Vec<AxisReport>,
    /// One entry per `group_by` grouping.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupingReport>,
    /// How many findings there are and how many each filter hid (set by
    /// [`crate::untangle_noise::apply_noise_control`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_summary: Option<FindingsSummary>,
    /// What became of each suppression (when a suppression file was given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressions: Option<SuppressionReport>,
}

/// Per-component score deltas (`after - before`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentDeltas {
    pub complexity: f64,
    pub duplication: f64,
    pub duplication_breakdown: DuplicationBreakdown,
    pub wrappers: f64,
    pub dag_tangle: f64,
    pub dag_tangle_breakdown: DagTangleBreakdown,
}

/// Per-model score delta between two snapshots (`after - before`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelDelta {
    pub model: String,
    pub before_score: f64,
    pub after_score: f64,
    pub delta: f64,
}

/// Difference between two [`UntangleReport`] snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntangleDiff {
    pub before_total: f64,
    pub after_total: f64,
    pub total_delta: f64,
    pub improved: bool,
    pub component_deltas: ComponentDeltas,
    pub improved_models: Vec<ModelDelta>,
    pub regressed_models: Vec<ModelDelta>,
    pub added_models: Vec<String>,
    pub removed_models: Vec<String>,
    /// Per-group changes, largest absolute change first (with `group_by`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_deltas: Vec<GroupDelta>,
}

// ------------------------------------------------------------------ classification helpers

fn is_query_model(model: &Model) -> bool {
    matches!(
        model.kind,
        ModelKind::Table
            | ModelKind::View
            | ModelKind::Incremental
            | ModelKind::MaterializedView
            | ModelKind::Sql
    )
}

fn matches_model_set(set: &BTreeSet<String>, key: &str, model: &Model) -> bool {
    if set.is_empty() {
        return false;
    }
    let full = normalize_key(key);
    let bare = model.target.name.to_lowercase();
    let dt = if !model.target.schema.is_empty() && !model.target.name.is_empty() {
        Some(format!("{}.{}", model.target.schema, model.target.name).to_lowercase())
    } else {
        None
    };
    set.iter().any(|entry| {
        let e = normalize_key(entry);
        e == full || e == bare || dt.as_deref() == Some(e.as_str())
    })
}

fn is_generated(
    key: &str,
    model: &Model,
    config: &UntangleConfig,
    marked: &BTreeSet<&str>,
) -> bool {
    if matches_model_set(&config.generated_models, key, model) {
        return true;
    }
    // a file whose header carries the generated-file marker (`Pipeline::generated_files`)
    if marked.contains(key) || model.path.as_deref().is_some_and(|p| marked.contains(p)) {
        return true;
    }
    if !config.generated_tags.is_empty() {
        let tags: BTreeSet<String> = config
            .generated_tags
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if model
            .tags
            .iter()
            .any(|t| tags.contains(&t.trim().to_lowercase()))
        {
            return true;
        }
    }
    if let Some(path) = &model.path {
        let norm_path = normalize_path(path);
        if config.generated_paths.iter().any(|prefix| {
            let p = normalize_path(prefix);
            !p.is_empty() && norm_path.starts_with(&p)
        }) {
            return true;
        }
    }
    false
}

fn is_explicit_endpoint(key: &str, model: &Model, config: &UntangleConfig) -> bool {
    matches_model_set(&config.endpoint_models, key, model)
}

fn is_report_like(
    model: &Model,
    explicit_endpoint: bool,
    direct_usage: Option<&UsageMetrics>,
) -> bool {
    if explicit_endpoint {
        return true;
    }
    if let Some(usage) = direct_usage {
        if usage.report_views > 0 || usage.dashboard_views > 0 {
            return true;
        }
    }
    const REPORT_TAGS: &[&str] = &[
        "report",
        "reporting",
        "dashboard",
        "mart",
        "bi",
        "export",
        "endpoint",
    ];
    if model
        .tags
        .iter()
        .any(|t| REPORT_TAGS.contains(&t.trim().to_lowercase().as_str()))
    {
        return true;
    }
    if let Some(path) = &model.path {
        let norm = normalize_path(path);
        const REPORT_DIRS: &[&str] =
            &["reports", "reporting", "dashboards", "exports", "endpoints"];
        if norm
            .split('/')
            .rev()
            .skip(1)
            .any(|seg| REPORT_DIRS.contains(&seg))
        {
            return true;
        }
    }
    let name = model.target.name.to_lowercase();
    const PREFIXES: &[&str] = &["rpt_", "report_", "dash_", "dashboard_", "export_"];
    const SUFFIXES: &[&str] = &["_report", "_dashboard", "_rpt", "_mart", "_export"];
    PREFIXES.iter().any(|p| name.starts_with(p)) || SUFFIXES.iter().any(|s| name.ends_with(s))
}

fn role_multiplier(generated: bool, weights: &UntangleWeights) -> f64 {
    if generated {
        weights.generated_multiplier
    } else {
        weights.hand_maintained_multiplier
    }
}

/// Extra-copy weight across distinct models in a duplication group.
///
/// Hand-maintained models contribute `hand_maintained_multiplier`; generated models contribute
/// `generated_multiplier`. The single base copy (a hand-maintained model when present, otherwise
/// one generated model) is free so replacing N hand-maintained duplicates with one core model plus
/// generated cubes sharply lowers duplication cost.
fn duplicate_extra_weight(
    models: &BTreeSet<String>,
    generated_map: &BTreeMap<String, bool>,
    weights: &UntangleWeights,
) -> f64 {
    let mut hand = 0usize;
    let mut gen = 0usize;
    for m in models {
        if generated_map.get(m).copied().unwrap_or(false) {
            gen += 1;
        } else {
            hand += 1;
        }
    }
    if hand + gen < 2 {
        return 0.0;
    }
    if hand > 0 {
        (hand - 1) as f64 * weights.hand_maintained_multiplier
            + gen as f64 * weights.generated_multiplier
    } else {
        (gen - 1) as f64 * weights.generated_multiplier
    }
}

fn is_subsumed_by_exact(
    models: &BTreeSet<String>,
    exact_groups: &[BTreeSet<String>],
    exact_index: &HashMap<&str, Vec<usize>>,
) -> bool {
    let Some(first) = models.iter().next() else {
        return false;
    };
    let Some(candidates) = exact_index.get(first.as_str()) else {
        return false;
    };
    candidates
        .iter()
        .any(|&idx| models.is_subset(&exact_groups[idx]))
}

// ------------------------------------------------------------------ expression & filter helpers

fn is_trivial_comparison(text: &str) -> bool {
    let Ok(expr) = kumosql_sql::parse_expr(text) else {
        return false;
    };
    fn is_atom(e: &Expr) -> bool {
        matches!(
            e.unnested(),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_)
        )
    }
    match expr.unnested() {
        Expr::BinaryOp { left, op, right } => {
            matches!(
                op,
                BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
            ) && is_atom(left)
                && is_atom(right)
        }
        Expr::IsNull { expr: inner, .. } | Expr::IsBool { expr: inner, .. } => is_atom(inner),
        _ => false,
    }
}

fn sources_of_select(select: &Select) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let factors = select
        .from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)));
    for f in factors {
        if let Some(a) = f.alias() {
            names.insert(a.value.to_lowercase());
        }
        if let TableFactor::Table { name, .. } = f {
            if let Some(last) = name.parts().last() {
                names.insert(last.to_lowercase());
            }
        }
    }
    names
}

fn query_source_aliases(query: &Query) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for site in select_sites(query) {
        out.extend(sources_of_select(site.select));
    }
    out
}

fn split_conjuncts(expr: &Expr, out: &mut Vec<String>) {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            split_conjuncts(left, out);
            split_conjuncts(right, out);
        }
        other => out.push(expr_to_sql(other)),
    }
}

fn normalize_filter_conjuncts(
    condition: &str,
    aliases: &BTreeSet<String>,
    incremental_only: bool,
) -> BTreeSet<String> {
    let wrapped = format!("SELECT 1 WHERE {condition}");
    let normalized_items = match parse_query(&wrapped) {
        Ok(query) => match query.body {
            SetExpr::Select(sel) => match sel.where_clause {
                Some(expr) => {
                    let canon =
                        canonical_root(&expr, &|name, parts| aliases.contains(name) || parts == 1);
                    let mut parts = Vec::new();
                    split_conjuncts(&canon, &mut parts);
                    parts
                }
                None => vec![fallback_normalize_sql(condition)],
            },
            _ => vec![fallback_normalize_sql(condition)],
        },
        Err(_) => vec![fallback_normalize_sql(condition)],
    };
    let mut out = BTreeSet::new();
    for item in normalized_items {
        let trimmed = item.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        if incremental_only {
            out.insert(format!("[incremental] {trimmed}"));
        } else {
            out.insert(trimmed);
        }
    }
    out
}

fn fallback_normalize_sql(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

// ------------------------------------------------------------------ DAG depth & diamonds

/// Compute SCC-safe longest-path DAG depth over the pipeline's upstream map.
///
/// Sources/declarations and models with no upstream edges have depth `0`; downstream nodes have
/// `max(parent_depth + 1)`. Members of a cycle share their component's depth.
fn compute_dag_depths(pipeline: &Pipeline) -> BTreeMap<String, usize> {
    let upstream = pipeline.upstream();
    let mut node_set: BTreeSet<String> = pipeline.models.keys().cloned().collect();
    for (k, parents) in upstream {
        node_set.insert(k.clone());
        node_set.extend(parents.iter().cloned());
    }
    let nodes: Vec<String> = node_set.into_iter().collect();
    let id_of: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let n = nodes.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (child, parents) in upstream {
        let Some(&ci) = id_of.get(child.as_str()) else {
            continue;
        };
        for p in parents {
            if let Some(&pi) = id_of.get(p.as_str()) {
                if pi != ci {
                    adj[pi].push(ci);
                }
            }
        }
    }
    for edges in &mut adj {
        edges.sort_unstable();
        edges.dedup();
    }

    // Iterative Tarjan SCC to avoid stack overflow on very deep pipelines.
    let mut index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack = Vec::new();
    let mut comp_of = vec![0usize; n];
    let mut comp_count = 0usize;

    for start in 0..n {
        if indices[start] != usize::MAX {
            continue;
        }
        let mut call_stack: Vec<(usize, usize)> = vec![(start, 0)];
        indices[start] = index;
        low[start] = index;
        index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;

        while let Some((v, edge_idx)) = call_stack.last_mut() {
            let v = *v;
            if *edge_idx < adj[v].len() {
                let w = adj[v][*edge_idx];
                *edge_idx += 1;
                if indices[w] == usize::MAX {
                    indices[w] = index;
                    low[w] = index;
                    index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(indices[w]);
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if low[v] == indices[v] {
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp_of[w] = comp_count;
                        if w == v {
                            break;
                        }
                    }
                    comp_count += 1;
                }
            }
        }
    }

    let mut comp_next: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); comp_count];
    let mut indegree = vec![0usize; comp_count];
    for (u, edges) in adj.iter().enumerate() {
        let cu = comp_of[u];
        for &v in edges {
            let cv = comp_of[v];
            if cu != cv && comp_next[cu].insert(cv) {
                indegree[cv] += 1;
            }
        }
    }
    let mut ready: VecDeque<usize> = (0..comp_count).filter(|&c| indegree[c] == 0).collect();
    let mut comp_depth = vec![0usize; comp_count];
    while let Some(c) = ready.pop_front() {
        for &next_c in &comp_next[c] {
            comp_depth[next_c] = comp_depth[next_c].max(comp_depth[c] + 1);
            indegree[next_c] -= 1;
            if indegree[next_c] == 0 {
                ready.push_back(next_c);
            }
        }
    }

    nodes
        .into_iter()
        .enumerate()
        .map(|(i, k)| (k, comp_depth[comp_of[i]]))
        .collect()
}

struct ReadGraph {
    upstream: BTreeMap<String, BTreeSet<String>>,
    downstream: BTreeMap<String, BTreeSet<String>>,
}

impl ReadGraph {
    fn build(pipeline: &Pipeline) -> Self {
        let mut upstream: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut downstream: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let raw_reads = pipeline.table_reads();
        for (model_key, reads) in raw_reads {
            for r in reads {
                let target = pipeline.resolve(&r).unwrap_or_else(|| normalize_key(&r));
                if target == model_key {
                    continue;
                }
                upstream
                    .entry(model_key.clone())
                    .or_default()
                    .insert(target.clone());
                downstream
                    .entry(target)
                    .or_default()
                    .insert(model_key.clone());
            }
        }
        ReadGraph {
            upstream,
            downstream,
        }
    }

    fn descendants_exclusive(&self, start: &str) -> BTreeSet<String> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        if let Some(children) = self.downstream.get(start) {
            for c in children {
                if c != start && visited.insert(c.clone()) {
                    queue.push_back(c.clone());
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if let Some(children) = self.downstream.get(&curr) {
                for c in children {
                    if c != start && visited.insert(c.clone()) {
                        queue.push_back(c.clone());
                    }
                }
            }
        }
        visited
    }
}

/// Branch pairs of one (model, ancestor) diamond while they are collected.
#[derive(Default)]
struct DiamondAcc {
    branch_pairs: usize,
    pairs: Vec<crate::untangle_drift::DriftPair>,
    /// Models of the first drifted pair (what the fingerprint is made from).
    first_models: Vec<String>,
    /// Ancestor and every branch of a drifted pair.
    models: BTreeSet<String>,
}

fn model_node_filters(
    pipeline: &Pipeline,
    node: &str,
    parsed_queries: &BTreeMap<String, Query>,
) -> Option<BTreeSet<String>> {
    let Some(model) = pipeline.models.get(node) else {
        return Some(BTreeSet::new());
    };
    if !is_query_model(model) {
        return Some(BTreeSet::new());
    }
    let filters = pipeline.model_filters(node)?;
    let model_aliases = parsed_queries
        .get(node)
        .map(query_source_aliases)
        .unwrap_or_default();
    let mut out = BTreeSet::new();
    for f in filters.row_dropping() {
        if !matches!(
            f.kind,
            kumosql_pipeline::FilterKind::Where
                | kumosql_pipeline::FilterKind::Having
                | kumosql_pipeline::FilterKind::Qualify
                | kumosql_pipeline::FilterKind::Exists
                | kumosql_pipeline::FilterKind::InSubquery
        ) {
            continue;
        }
        let mut aliases = model_aliases.clone();
        for col in &f.columns {
            if let Some(last) = col.table.rsplit('.').next() {
                aliases.insert(last.to_lowercase());
            }
        }
        out.extend(normalize_filter_conjuncts(
            &f.condition,
            &aliases,
            f.incremental_only,
        ));
    }
    Some(out)
}

/// Dense integer-indexed view of a [`ReadGraph`] with bitset reachability helpers.
struct DenseGraph {
    names: Vec<String>,
    id_of: HashMap<String, usize>,
    upstream: Vec<Vec<usize>>,
    downstream: Vec<Vec<usize>>,
    words: usize,
}

impl DenseGraph {
    fn from_read_graph(rg: &ReadGraph) -> Self {
        let mut id_of: HashMap<String, usize> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        let mut intern = |s: &str| -> usize {
            if let Some(&id) = id_of.get(s) {
                return id;
            }
            let id = names.len();
            names.push(s.to_string());
            id_of.insert(s.to_string(), id);
            id
        };
        for (k, ps) in &rg.upstream {
            intern(k);
            for p in ps {
                intern(p);
            }
        }
        for (k, cs) in &rg.downstream {
            intern(k);
            for c in cs {
                intern(c);
            }
        }
        let n = names.len();
        let mut upstream = vec![Vec::new(); n];
        let mut downstream = vec![Vec::new(); n];
        for (k, ps) in &rg.upstream {
            let ki = id_of[k];
            for p in ps {
                upstream[ki].push(id_of[p]);
            }
        }
        for (k, cs) in &rg.downstream {
            let ki = id_of[k];
            for c in cs {
                downstream[ki].push(id_of[c]);
            }
        }
        DenseGraph {
            names,
            id_of,
            upstream,
            downstream,
            words: n.div_ceil(64),
        }
    }

    fn ancestors_inclusive_bits(&self, start: usize) -> Vec<u64> {
        let mut bits = vec![0u64; self.words];
        bits[start / 64] |= 1u64 << (start % 64);
        let mut stack = vec![start];
        while let Some(curr) = stack.pop() {
            for &p in &self.upstream[curr] {
                let mask = 1u64 << (p % 64);
                let word = &mut bits[p / 64];
                if (*word & mask) == 0 {
                    *word |= mask;
                    stack.push(p);
                }
            }
        }
        bits
    }

    fn descendants_exclusive_bits(&self, start: usize) -> Vec<u64> {
        let mut bits = vec![0u64; self.words];
        let mut stack: Vec<usize> = Vec::new();
        for &c in &self.downstream[start] {
            if c != start {
                let mask = 1u64 << (c % 64);
                let word = &mut bits[c / 64];
                if (*word & mask) == 0 {
                    *word |= mask;
                    stack.push(c);
                }
            }
        }
        while let Some(curr) = stack.pop() {
            for &c in &self.downstream[curr] {
                if c != start {
                    let mask = 1u64 << (c % 64);
                    let word = &mut bits[c / 64];
                    if (*word & mask) == 0 {
                        *word |= mask;
                        stack.push(c);
                    }
                }
            }
        }
        bits
    }
}

fn for_each_bit(bits: &[u64], mut f: impl FnMut(usize)) {
    for (wi, &word) in bits.iter().enumerate() {
        let mut w = word;
        while w != 0 {
            let tz = w.trailing_zeros() as usize;
            f(wi * 64 + tz);
            w &= w - 1;
        }
    }
}

/// Collapse `(model, place)` pairs into sites with a count, sorted.
fn sites_of(places: impl Iterator<Item = (String, String)>) -> Vec<FindingSite> {
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for p in places {
        *counts.entry(p).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .map(|((model, place), count)| FindingSite {
            model,
            place,
            count,
        })
        .collect()
}

/// AST node count of an expression: the count recorded when it was indexed, else the count of
/// the text parsed again; `fallback` when it does not parse.
fn expr_nodes(text: &str, recorded: Option<usize>, fallback: usize) -> usize {
    if let Some(nodes) = recorded {
        return nodes;
    }
    let wrapped = format!("SELECT 1 WHERE {text}");
    if let Ok(query) = parse_query(&wrapped) {
        if let SetExpr::Select(sel) = &query.body {
            if let Some(expr) = &sel.where_clause {
                return kumosql_pipeline::sqlutil::node_count(expr);
            }
        }
    }
    fallback
}

/// Fold each small repeated expression into the larger one that contains it at exactly the same
/// sites (the same set of model and place pairs), counting what each kept finding absorbed.
///
/// Candidates are ordered largest first (node count, then fingerprint). One pass groups them by
/// their site set, so a candidate is compared only with the kept findings that already share its
/// sites, and no per-pair set is built. Within a group the kept findings stay in the order they
/// were kept, so the first container wins, as when every kept finding was compared in turn.
fn fold_subexpressions(
    mut candidates: Vec<(UntangleFinding, String)>,
) -> Vec<(UntangleFinding, usize)> {
    candidates.sort_by(|a, b| {
        b.0.nodes
            .cmp(&a.0.nodes)
            .then_with(|| a.0.fingerprint.cmp(&b.0.fingerprint))
    });
    let group_of: Vec<usize> = {
        let mut ids: HashMap<Vec<(&str, &str)>, usize> = HashMap::new();
        candidates
            .iter()
            .map(|(finding, _)| {
                let mut key: Vec<(&str, &str)> = finding
                    .sites
                    .iter()
                    .map(|s| (s.model.as_str(), s.place.as_str()))
                    .collect();
                key.sort_unstable();
                key.dedup();
                let next = ids.len();
                *ids.entry(key).or_insert(next)
            })
            .collect()
    };
    let mut kept: Vec<(UntangleFinding, String, usize)> = Vec::new();
    // For each site group, the indexes into `kept` of its members, in the order they were kept.
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); group_of.iter().max().map_or(0, |m| m + 1)];
    for ((finding, text), group) in candidates.into_iter().zip(group_of) {
        let parent = members[group]
            .iter()
            .copied()
            .find(|&i| kept[i].0.nodes > finding.nodes && kept[i].1.contains(text.as_str()));
        match parent {
            Some(i) => kept[i].2 += 1,
            None => {
                members[group].push(kept.len());
                kept.push((finding, text, 0));
            }
        }
    }
    kept.into_iter()
        .map(|(finding, _, covered)| (finding, covered))
        .collect()
}

// ------------------------------------------------------------------ scoring

/// Score a pipeline's complexity, duplication, wrapper overhead, and DAG tangle.
pub fn score_pipeline(
    pipeline: &Pipeline,
    config: &UntangleConfig,
    usage: Option<&UsageTable>,
) -> UntangleReport {
    let weights = &config.weights;
    let usage_rollup = usage.map(|u| rollup_usage(pipeline, u));

    let scored_keys: Vec<String> = pipeline
        .models
        .iter()
        .filter(|(_, m)| is_query_model(m))
        .map(|(k, _)| k.clone())
        .collect();
    let scored_set: BTreeSet<String> = scored_keys.iter().cloned().collect();

    let marked: BTreeSet<&str> = pipeline
        .generated_files
        .iter()
        .flat_map(|g| g.action.as_deref().into_iter().chain([g.file.as_str()]))
        .collect();
    let mut generated_map: BTreeMap<String, bool> = BTreeMap::new();
    let mut endpoint_map: BTreeMap<String, bool> = BTreeMap::new();
    for key in &scored_keys {
        let model = &pipeline.models[key];
        generated_map.insert(key.clone(), is_generated(key, model, config, &marked));
        endpoint_map.insert(key.clone(), is_explicit_endpoint(key, model, config));
    }

    let depths = compute_dag_depths(pipeline);
    let mut unknown = Vec::new();
    let mut findings = Vec::new();

    // -------------------------------------------------------------- 1. complexity
    let complexity_results = kumosql_core::parallel::par_map_ordered(&scored_keys, 16, |key| {
        let model = &pipeline.models[key];
        if model.sql.trim().is_empty() {
            (
                0.0,
                true,
                Some(UntangleUnknown {
                    model: key.clone(),
                    code: "empty_sql".to_string(),
                    reason: "model has empty SQL; complexity set to 0".to_string(),
                }),
            )
        } else {
            match kumosql_sql::complexity(&model.sql) {
                Ok(c) => (round4(c.score), false, None),
                Err(_) => (
                    round4((model.sql.chars().count() as f64 / 80.0).max(1.0)),
                    true,
                    Some(UntangleUnknown {
                        model: key.clone(),
                        code: "unparsed_complexity".to_string(),
                        reason: "query could not be parsed for structural complexity; using length estimate"
                            .to_string(),
                    }),
                ),
            }
        }
    });
    let mut complexity_by_model: BTreeMap<String, (f64, bool, f64)> = BTreeMap::new();
    let mut complexity_total = 0.0;
    for (key, (raw, estimated, unk)) in scored_keys.iter().zip(complexity_results) {
        if let Some(u) = unk {
            unknown.push(u);
        }
        let mult = role_multiplier(generated_map[key], weights);
        let score = round4(
            (weights.fixed_model_cost + weights.complexity_weight * raw.powf(weights.alpha)) * mult,
        );
        complexity_total += score;
        complexity_by_model.insert(key.clone(), (raw, estimated, score));
    }
    complexity_total = round4(complexity_total);

    // -------------------------------------------------------------- 2. duplication
    let mut dup_breakdown = DuplicationBreakdown::default();
    let mut exact_group_models: Vec<BTreeSet<String>> = Vec::new();
    let mut exact_group_index: HashMap<String, Vec<usize>> = HashMap::new();
    let masked: BTreeMap<String, Vec<String>> = pipeline
        .models
        .iter()
        .map(|(k, m)| (k.clone(), m.masked_expressions.clone()))
        .collect();
    let shared_sites = precompute_sites(
        pipeline.parsed_queries(),
        EXACT_DUP_MIN_NODES.min(NEAR_DUP_MIN_NODES),
    );

    for group in find_duplicates_with_sites(&shared_sites, EXACT_DUP_MIN_NODES, &masked) {
        let models: BTreeSet<String> = group
            .occurrences
            .iter()
            .map(|o| o.model.clone())
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        let group_idx = exact_group_models.len();
        for m in &models {
            exact_group_index
                .entry(m.clone())
                .or_default()
                .push(group_idx);
        }
        exact_group_models.push(models.clone());
        if extra <= 0.0 {
            continue;
        }
        let size_factor = 1.0 + (group.node_count as f64 / 20.0).min(3.0);
        let penalty = round4(weights.duplication_weight * extra * size_factor);
        dup_breakdown.exact_duplicates += penalty;
        let mut finding = UntangleFinding::new(
            "exact_duplicate",
            penalty,
            models.into_iter().collect(),
            format!("exact duplicate SELECT ({} AST nodes)", group.node_count),
            &group.fingerprint,
        );
        finding.nodes = Some(group.node_count);
        finding.sites = sites_of(
            group
                .occurrences
                .iter()
                .filter(|o| scored_set.contains(&o.model))
                .map(|o| (o.model.clone(), o.location.clone())),
        );
        findings.push(finding);
    }
    dup_breakdown.exact_duplicates = round4(dup_breakdown.exact_duplicates);
    let exact_index_ref: HashMap<&str, Vec<usize>> = exact_group_index
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();

    for cluster in find_near_duplicates_with_sites(
        &shared_sites,
        &NearOptions {
            min_nodes: NEAR_DUP_MIN_NODES,
            threshold: NEAR_DUP_THRESHOLD,
            ..NearOptions::default()
        },
    ) {
        let models: BTreeSet<String> = cluster
            .variants
            .iter()
            .flat_map(|v| v.occurrences.iter().map(|(m, _)| m.clone()))
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models, &exact_index_ref)
        {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        if extra <= 0.0 {
            continue;
        }
        let min_sim = cluster.min_similarity();
        let sim_factor = 1.0 + (min_sim * 0.5);
        let penalty = round4(weights.duplication_weight * 0.75 * extra * sim_factor);
        dup_breakdown.near_duplicates += penalty;
        // The key is the cluster kind only: a near-duplicate pair stays the same finding while
        // its copies drift, so a suppression of it keeps matching.
        let mut finding = UntangleFinding::new(
            "near_duplicate",
            penalty,
            models.into_iter().collect(),
            format!(
                "near-duplicate cluster ({}, min similarity {:.3})",
                cluster.kind, min_sim
            ),
            &cluster.kind,
        );
        finding.nodes = Some(cluster.representative.node_count);
        findings.push(finding);
    }
    dup_breakdown.near_duplicates = round4(dup_breakdown.near_duplicates);

    let (expr_exact, expr_ladders) = build_untangle_index(pipeline);
    let mut ladder_exact_hashes: BTreeSet<String> = BTreeSet::new();
    let mut ladders_by_sig: BTreeMap<String, (BTreeSet<String>, usize, Vec<(String, String)>)> =
        BTreeMap::new();
    // The text of the first occurrence of each ladder, with the node count recorded for it.
    let mut ladder_text: BTreeMap<String, (String, Option<usize>)> = BTreeMap::new();
    for occ in &expr_ladders {
        ladder_exact_hashes.insert(occ.exact.clone());
        if !scored_set.contains(&occ.model) {
            continue;
        }
        if let Some(ladder) = &occ.ladder {
            let entry = ladders_by_sig
                .entry(ladder.signature.clone())
                .or_insert_with(|| (BTreeSet::new(), ladder.branches.len(), Vec::new()));
            entry.0.insert(occ.model.clone());
            entry.2.push((occ.model.clone(), occ.place.clone()));
            if let Some(text) = &occ.text {
                ladder_text
                    .entry(ladder.signature.clone())
                    .or_insert_with(|| (text.clone(), occ.nodes));
            }
        }
    }
    for (sig, (models, branches, places)) in ladders_by_sig {
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models, &exact_index_ref)
        {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        if extra <= 0.0 {
            continue;
        }
        let branch_factor = 1.0 + (branches as f64 * 0.1).min(2.0);
        let penalty = round4(weights.duplication_weight * 0.6 * extra * branch_factor);
        dup_breakdown.repeated_case_ladders += penalty;
        let mut finding = UntangleFinding::new(
            "repeated_case_ladder",
            penalty,
            models.into_iter().collect(),
            format!("repeated CASE/crosswalk ladder (sig {sig}, {branches} branches)"),
            &sig,
        );
        let (text, recorded) = ladder_text
            .get(&sig)
            .map_or(("", None), |(t, n)| (t.as_str(), *n));
        finding.nodes = Some(expr_nodes(text, recorded, branches * 3 + 1));
        finding.sites = sites_of(places.into_iter());
        findings.push(finding);
    }
    dup_breakdown.repeated_case_ladders = round4(dup_breakdown.repeated_case_ladders);

    let mut expr_candidates: Vec<(UntangleFinding, String)> = Vec::new();
    for (hash, occs) in &expr_exact {
        if ladder_exact_hashes.contains(hash) {
            continue;
        }
        let models: BTreeSet<String> = occs
            .iter()
            .map(|o| o.model.clone())
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models, &exact_index_ref)
        {
            continue;
        }
        let Some((text, recorded)) = occs
            .iter()
            .find_map(|o| o.text.as_deref().map(|t| (t, o.nodes)))
        else {
            continue;
        };
        if text.len() < MIN_EXPR_LEN || is_trivial_comparison(text) {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        if extra <= 0.0 {
            continue;
        }
        let penalty = round4(weights.duplication_weight * 0.25 * extra);
        // One finding per expression: its sites list every model and place it occurs at.
        let shown = shown_expression(text);
        let mut finding = UntangleFinding::new(
            "repeated_expression",
            penalty,
            models.into_iter().collect(),
            format!("repeated non-trivial expression `{shown}`"),
            hash,
        );
        finding.hash = Some(hash.clone());
        finding.expression = Some(shown);
        finding.nodes = Some(expr_nodes(
            text,
            recorded,
            text.split_whitespace().count().max(1),
        ));
        finding.sites = sites_of(
            occs.iter()
                .filter(|o| scored_set.contains(&o.model))
                .map(|o| (o.model.clone(), o.place.clone())),
        );
        expr_candidates.push((finding, text.to_string()));
    }
    // A small expression that only occurs inside a larger repeated one (same models and places)
    // is the same repetition: report it once, as the larger expression, and charge it once.
    let folded = fold_subexpressions(expr_candidates);
    let computed_by = crate::untangle_columns::existing_columns(
        pipeline,
        folded.iter().filter_map(|(finding, _)| {
            let hash = finding.hash.as_deref()?;
            Some((hash, finding.sites.as_slice()))
        }),
    );
    for (mut finding, covered) in folded {
        if let Some(columns) = finding.hash.as_ref().and_then(|h| computed_by.get(h)) {
            const NAMED: usize = 3;
            let mut named = columns
                .iter()
                .take(NAMED)
                .map(|c| format!("{}.{}", c.model, c.column))
                .collect::<Vec<_>>()
                .join(", ");
            if columns.len() > NAMED {
                named = format!("{named} and {} more", columns.len() - NAMED);
            }
            let verb = if columns.len() == 1 { "s" } else { "" };
            finding.detail = format!("{}; {named} already compute{verb} it", finding.detail);
            finding.computed_by = columns.clone();
        }
        if covered > 0 {
            finding.detail = format!(
                "{}; also covers {covered} smaller repeated sub-expression{}",
                finding.detail,
                if covered == 1 { "" } else { "s" }
            );
        }
        dup_breakdown.repeated_expressions += finding.penalty;
        findings.push(finding);
    }
    dup_breakdown.repeated_expressions = round4(dup_breakdown.repeated_expressions);

    let view_queries_sql: Vec<(&String, &String)> = scored_keys
        .iter()
        .filter_map(|k| {
            let sql = &pipeline.models[k].sql;
            if sql.trim().is_empty() {
                None
            } else {
                Some((k, sql))
            }
        })
        .collect();
    let mut view_schema: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (table, cols) in &pipeline.source_schema {
        let names: Vec<String> = cols.keys().filter(|c| *c != "*").cloned().collect();
        if !names.is_empty() {
            view_schema.insert(table.clone(), names);
        }
    }
    for key in &scored_keys {
        let names: Vec<String> = pipeline
            .output_columns(key)
            .into_iter()
            .filter(|c| c != "*")
            .collect();
        if !names.is_empty() {
            view_schema.entry(key.clone()).or_insert(names);
        }
    }
    for candidate in mine_report_parsed(
        &view_queries_sql,
        pipeline.parsed_queries(),
        &view_schema,
        2,
        VIEW_MAX_TABLES,
    )
    .candidates
    {
        let size = candidate.size();
        let shape_key = serde_json::to_string(&candidate.shape).unwrap_or_default();
        let models: BTreeSet<String> = candidate
            .queries
            .into_iter()
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models, &exact_index_ref)
        {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        if extra <= 0.0 {
            continue;
        }
        let penalty = round4(weights.duplication_weight * 0.5 * extra * (size - 1) as f64);
        dup_breakdown.shared_join_shapes += penalty;
        findings.push(UntangleFinding::new(
            "shared_join_shape",
            penalty,
            models.into_iter().collect(),
            format!("shared {size}-table join shape"),
            &shape_key,
        ));
    }
    dup_breakdown.shared_join_shapes = round4(dup_breakdown.shared_join_shapes);

    let duplication_total = dup_breakdown.total();

    // -------------------------------------------------------------- 3. wrappers
    let tf_report = transform_summary(pipeline, None);
    let mut wrapper_flags: BTreeMap<String, bool> = BTreeMap::new();
    let mut wrapper_penalties: BTreeMap<String, f64> = BTreeMap::new();
    let mut wrappers_total = 0.0;
    for table in &tf_report.tables {
        if !scored_set.contains(&table.table) {
            continue;
        }
        let is_wrapper = table.reshape_only && !table.columns.is_empty();
        wrapper_flags.insert(table.table.clone(), is_wrapper);
        let exempt = generated_map[&table.table] || endpoint_map[&table.table];
        if is_wrapper && !exempt {
            let penalty = round4(weights.wrapper_weight);
            wrappers_total += penalty;
            wrapper_penalties.insert(table.table.clone(), penalty);
            let input_count = table.inputs.data_inputs.len() + table.inputs.label_lookups.len();
            findings.push(UntangleFinding::new(
                "wrapper_model",
                penalty,
                vec![table.table.clone()],
                format!(
                    "pure reshape/pass-through model ({} columns, {} inputs)",
                    table.columns.len(),
                    input_count
                ),
                "",
            ));
        }
    }
    wrappers_total = round4(wrappers_total);

    // -------------------------------------------------------------- 4. DAG tangle
    let mut tangle_breakdown = DagTangleBreakdown::default();

    // 4a. Report-on-report chains.
    let mut report_like: BTreeMap<String, bool> = BTreeMap::new();
    for key in &scored_keys {
        let direct = usage_rollup
            .as_ref()
            .and_then(|u| u.models.get(key))
            .map(|mu| &mu.direct);
        report_like.insert(
            key.clone(),
            is_report_like(&pipeline.models[key], endpoint_map[key], direct),
        );
    }
    let upstream = pipeline.upstream();
    for key in &scored_keys {
        if !report_like[key] {
            continue;
        }
        let Some(parents) = upstream.get(key) else {
            continue;
        };
        for parent in parents {
            if parent == key || !scored_set.contains(parent) {
                continue;
            }
            if report_like.get(parent).copied().unwrap_or(false) {
                let mult = role_multiplier(generated_map[key], weights);
                let penalty = round4(weights.chain_weight * mult);
                tangle_breakdown.report_chains += penalty;
                findings.push(UntangleFinding::new(
                    "report_chain",
                    penalty,
                    vec![parent.clone(), key.clone()],
                    format!("report-like model '{key}' reads report-like model '{parent}'"),
                    "",
                ));
            }
        }
    }
    tangle_breakdown.report_chains = round4(tangle_breakdown.report_chains);

    // 4b. Excess DAG depth.
    for key in &scored_keys {
        let depth = depths.get(key).copied().unwrap_or(0);
        if depth > weights.depth_threshold {
            let excess = (depth - weights.depth_threshold) as f64;
            let mult = role_multiplier(generated_map[key], weights);
            let penalty = round4(weights.depth_weight * excess * mult);
            tangle_breakdown.excess_depth += penalty;
            findings.push(UntangleFinding::new(
                "excess_depth",
                penalty,
                vec![key.clone()],
                format!(
                    "DAG depth {depth} exceeds threshold {}",
                    weights.depth_threshold
                ),
                "",
            ));
        }
    }
    tangle_breakdown.excess_depth = round4(tangle_breakdown.excess_depth);

    // 4c. Diamond re-joins with drifted filters.
    let read_graph = ReadGraph::build(pipeline);
    let dense_graph = DenseGraph::from_read_graph(&read_graph);
    let parsed_queries = pipeline.parsed_queries();
    let num_nodes = dense_graph.names.len();
    let mut anc_cache: Vec<Option<Vec<u64>>> = vec![None; num_nodes];
    let mut desc_cache: Vec<Option<Vec<u64>>> = vec![None; num_nodes];
    let mut filter_cache: Vec<Option<Option<BTreeSet<String>>>> = vec![None; num_nodes];
    let mut diamonds: BTreeMap<(String, String), DiamondAcc> = BTreeMap::new();

    // Collect all direct-parent IDs across models with >= 2 parents and compute ancestors in parallel.
    let needed_pids: Vec<usize> = {
        let mut seen = BTreeSet::new();
        for key in &scored_keys {
            if let Some(ps) = read_graph.upstream.get(key) {
                if ps.len() >= 2 {
                    for p in ps {
                        seen.insert(dense_graph.id_of[p]);
                    }
                }
            }
        }
        seen.into_iter().collect()
    };
    let anc_results = kumosql_core::parallel::par_map_ordered(&needed_pids, 16, |&pid| {
        dense_graph.ancestors_inclusive_bits(pid)
    });
    for (pid, bits) in needed_pids.into_iter().zip(anc_results) {
        anc_cache[pid] = Some(bits);
    }

    // Collect all (key, u1, u2, u1_id, u2_id) pairs with common ancestors and compute needed desc_cache in parallel.
    let mut common_buf = vec![0u64; dense_graph.words];
    let mut needed_cids_set = BTreeSet::new();
    let mut pair_records: Vec<(&String, &String, &String, usize, usize, Vec<usize>)> = Vec::new();
    for key in &scored_keys {
        let Some(direct_parents_set) = read_graph.upstream.get(key) else {
            continue;
        };
        if direct_parents_set.len() < 2 {
            continue;
        }
        let direct_parents: Vec<(&String, usize)> = direct_parents_set
            .iter()
            .map(|p| (p, dense_graph.id_of[p]))
            .collect();
        for i in 0..direct_parents.len() {
            for j in (i + 1)..direct_parents.len() {
                let (u1, u1_id) = direct_parents[i];
                let (u2, u2_id) = direct_parents[j];
                let a1 = anc_cache[u1_id].as_ref().expect("cached");
                let a2 = anc_cache[u2_id].as_ref().expect("cached");
                let mut any_common = false;
                for ((cb, &x), &y) in common_buf.iter_mut().zip(a1.iter()).zip(a2.iter()) {
                    let v = x & y;
                    *cb = v;
                    any_common |= v != 0;
                }
                if !any_common {
                    continue;
                }
                let mut cids = Vec::new();
                for_each_bit(&common_buf, |cid| {
                    cids.push(cid);
                    needed_cids_set.insert(cid);
                });
                pair_records.push((key, u1, u2, u1_id, u2_id, cids));
            }
        }
    }
    let needed_cids: Vec<usize> = needed_cids_set.into_iter().collect();
    let desc_results = kumosql_core::parallel::par_map_ordered(&needed_cids, 16, |&cid| {
        dense_graph.descendants_exclusive_bits(cid)
    });
    for (cid, bits) in needed_cids.into_iter().zip(desc_results) {
        desc_cache[cid] = Some(bits);
    }

    // Determine exact LCA IDs and collect every node ID whose filters will be inspected.
    let mut needed_fids_set = BTreeSet::new();
    let mut diamond_jobs: Vec<(&String, &String, &String, usize, usize, usize)> = Vec::new();
    for (key, u1, u2, u1_id, u2_id, cids) in pair_records {
        common_buf.fill(0);
        for &cid in &cids {
            common_buf[cid / 64] |= 1u64 << (cid % 64);
        }
        let a1 = anc_cache[u1_id].as_ref().expect("cached");
        let a2 = anc_cache[u2_id].as_ref().expect("cached");
        for &cid in &cids {
            let desc = desc_cache[cid].as_ref().expect("cached");
            let has_lower = desc
                .iter()
                .zip(common_buf.iter())
                .any(|(&d, &c)| (d & c) != 0);
            if !has_lower {
                for (wi, (&d, (&x, &y))) in desc.iter().zip(a1.iter().zip(a2.iter())).enumerate() {
                    let mut w = d & (x | y);
                    while w != 0 {
                        let tz = w.trailing_zeros() as usize;
                        needed_fids_set.insert(wi * 64 + tz);
                        w &= w - 1;
                    }
                }
                diamond_jobs.push((key, u1, u2, u1_id, u2_id, cid));
            }
        }
    }
    let needed_fids: Vec<usize> = needed_fids_set.into_iter().collect();
    let filter_results = kumosql_core::parallel::par_map_ordered(&needed_fids, 16, |&fid| {
        model_node_filters(pipeline, &dense_graph.names[fid], parsed_queries)
    });
    for (fid, filters) in needed_fids.into_iter().zip(filter_results) {
        filter_cache[fid] = Some(filters);
    }

    // Gather (key, u1, u2, ancestor, f1, f2) in exact deterministic order and deduplicate unique
    // filter pairs before running drift classification in parallel.
    let mut job_filters: Vec<(
        &String,
        &String,
        &String,
        &String,
        BTreeSet<String>,
        BTreeSet<String>,
    )> = Vec::new();
    let mut unique_pairs: Vec<(BTreeSet<String>, BTreeSet<String>)> = Vec::new();
    let mut pair_index: BTreeMap<(BTreeSet<String>, BTreeSet<String>), usize> = BTreeMap::new();
    let mut job_pair_ids: Vec<usize> = Vec::new();
    for (key, u1, u2, u1_id, u2_id, anc_id) in diamond_jobs {
        let desc = desc_cache[anc_id].as_ref().expect("cached");
        let a1 = anc_cache[u1_id].as_ref().expect("cached");
        let a2 = anc_cache[u2_id].as_ref().expect("cached");
        let same_nodes = desc
            .iter()
            .zip(a1.iter().zip(a2.iter()))
            .all(|(&d, (&x, &y))| (d & x) == (d & y));
        if same_nodes {
            // Ensure every node along the shared branch has readable filters so
            // `acc.branch_pairs` matches the unoptimized path identically.
            let readable = desc
                .iter()
                .zip(a1.iter())
                .enumerate()
                .all(|(wi, (&d, &x))| {
                    let mut w = d & x;
                    while w != 0 {
                        let tz = w.trailing_zeros() as usize;
                        let id = wi * 64 + tz;
                        w &= w - 1;
                        if filter_cache[id].as_ref().is_none_or(Option::is_none) {
                            return false;
                        }
                    }
                    true
                });
            if readable {
                let ancestor = &dense_graph.names[anc_id];
                let acc = diamonds.entry((key.clone(), ancestor.clone())).or_default();
                acc.branch_pairs += 1;
            }
            continue;
        }
        let collect = |anc: &[u64]| -> Option<BTreeSet<String>> {
            let mut out = BTreeSet::new();
            for (wi, (&d, &a)) in desc.iter().zip(anc.iter()).enumerate() {
                let mut w = d & a;
                while w != 0 {
                    let tz = w.trailing_zeros() as usize;
                    let id = wi * 64 + tz;
                    w &= w - 1;
                    let set = filter_cache[id].as_ref()?.as_ref()?;
                    for s in set {
                        out.insert(s.clone());
                    }
                }
            }
            Some(out)
        };
        let (Some(f1), Some(f2)) = (collect(a1), collect(a2)) else {
            continue;
        };
        let canon_key = (f1.clone(), f2.clone());
        let pid = match pair_index.get(&canon_key) {
            Some(&id) => id,
            None => {
                let id = unique_pairs.len();
                pair_index.insert(canon_key.clone(), id);
                unique_pairs.push(canon_key);
                id
            }
        };
        job_pair_ids.push(pid);
        job_filters.push((key, u1, u2, &dense_graph.names[anc_id], f1, f2));
    }
    let verdicts = kumosql_core::parallel::par_map_balanced(&unique_pairs, 8, |(f1, f2)| {
        let mut memo = DriftMemo::default();
        memo.classify(f1, f2)
    });
    for ((key, u1, u2, ancestor, f1, f2), pid) in job_filters.into_iter().zip(job_pair_ids) {
        let acc = diamonds.entry((key.clone(), ancestor.clone())).or_default();
        acc.branch_pairs += 1;
        let verdict = verdicts[pid].clone();
        if let Some(pair) = drift_pair((u1, &f1), (u2, &f2), verdict) {
            if acc.first_models.is_empty() {
                acc.first_models = [ancestor, u1, u2, key]
                    .into_iter()
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
            }
            acc.models
                .extend([ancestor.clone(), u1.clone(), u2.clone()]);
            acc.pairs.push(pair);
        }
    }
    for ((key, ancestor), acc) in diamonds {
        if acc.pairs.is_empty() {
            continue;
        }
        let mult = role_multiplier(generated_map[&key], weights);
        let penalty = round4(weights.diamond_drift_weight * mult);
        tangle_breakdown.diamond_drift += penalty;
        let summary: Vec<String> = acc
            .pairs
            .iter()
            .map(|p| format!("'{}' vs '{}' ({})", p.first, p.second, p.relation))
            .collect();
        // The fingerprint stays that of the first drifted pair; the models list every branch.
        let mut finding = UntangleFinding::new(
            "diamond_drift",
            penalty,
            acc.first_models,
            format!(
                "diamond from '{ancestor}' into '{key}': {} of {} branch pairs filter differently: {}",
                acc.pairs.len(),
                acc.branch_pairs,
                summary.join(", ")
            ),
            &format!("{ancestor}->{key}"),
        );
        let mut all = acc.models;
        all.insert(key.clone());
        finding.models = all.into_iter().collect();
        finding.drift = Some(DiamondDrift {
            model: key.clone(),
            ancestor: ancestor.clone(),
            branch_pairs: acc.branch_pairs,
            drifted_pairs: acc.pairs.len(),
            pairs: acc.pairs,
        });
        findings.push(finding);
    }
    tangle_breakdown.diamond_drift = round4(tangle_breakdown.diamond_drift);

    // 4d. Orphan query models (only when usage data is provided).
    let mut orphan_flags: BTreeMap<String, bool> = BTreeMap::new();
    if let Some(rollup) = &usage_rollup {
        for key in &scored_keys {
            let is_orphan = rollup
                .models
                .get(key)
                .map(|mu| mu.rolled_up.is_zero())
                .unwrap_or(true);
            orphan_flags.insert(key.clone(), is_orphan);
            if is_orphan {
                let mult = role_multiplier(generated_map[key], weights);
                let penalty = round4(weights.orphan_weight * mult);
                tangle_breakdown.orphans += penalty;
                findings.push(UntangleFinding::new(
                    "orphan_model",
                    penalty,
                    vec![key.clone()],
                    format!("model '{key}' has zero direct and rolled-up usage"),
                    "",
                ));
            }
        }
    }
    tangle_breakdown.orphans = round4(tangle_breakdown.orphans);

    let dag_tangle_total = tangle_breakdown.total();

    // -------------------------------------------------------------- assemble report
    let models: Vec<ModelUntangleScore> = scored_keys
        .iter()
        .map(|key| {
            let model = &pipeline.models[key];
            let (raw_complexity, complexity_estimated, complexity_score) = complexity_by_model[key];
            ModelUntangleScore {
                model: key.clone(),
                kind: model.kind.as_str().to_string(),
                path: model.path.clone(),
                generated: generated_map[key],
                endpoint: endpoint_map[key],
                raw_complexity,
                complexity_estimated,
                complexity_score,
                is_wrapper: wrapper_flags.get(key).copied().unwrap_or(false),
                wrapper_penalty: wrapper_penalties.get(key).copied().unwrap_or(0.0),
                dag_depth: depths.get(key).copied().unwrap_or(0),
                orphan: orphan_flags.get(key).copied().unwrap_or(false),
            }
        })
        .collect();

    // Impact: size x copies x readers. Readers are the model itself plus every model that reads
    // (directly or not) one of the finding's models.
    let mut readers_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for f in &mut findings {
        let mut readers: BTreeSet<String> = BTreeSet::new();
        for m in &f.models {
            let down = readers_of
                .entry(m.clone())
                .or_insert_with(|| read_graph.descendants_exclusive(m));
            readers.extend(down.iter().cloned());
        }
        for m in &f.models {
            readers.remove(m);
        }
        let (size, exposure) = match &f.drift {
            // Drift: the drifted branch pairs, scaled by how much the model is used.
            Some(d) => (
                d.drifted_pairs.max(1),
                usage_rollup
                    .as_ref()
                    .and_then(|u| u.models.get(&d.model))
                    .map_or(0, |mu| {
                        let m = &mu.rolled_up;
                        m.query_count
                            .saturating_add(m.report_views)
                            .saturating_add(m.dashboard_views)
                    }),
            ),
            None => (f.nodes.unwrap_or(1), 0),
        };
        f.impact = round4(
            size as f64
                * f.models.len().max(1) as f64
                * (1 + readers.len()) as f64
                * (1.0 + exposure as f64),
        );
    }
    findings.sort_by(|a, b| {
        b.impact
            .total_cmp(&a.impact)
            .then_with(|| b.penalty.total_cmp(&a.penalty))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.models.cmp(&b.models))
            .then_with(|| a.detail.cmp(&b.detail))
    });
    unknown.sort_by(|a, b| a.model.cmp(&b.model).then_with(|| a.code.cmp(&b.code)));

    let components = UntangleComponents {
        complexity: complexity_total,
        duplication: duplication_total,
        duplication_breakdown: dup_breakdown,
        wrappers: wrappers_total,
        dag_tangle: dag_tangle_total,
        dag_tangle_breakdown: tangle_breakdown,
    };
    // Axes: each total is the sum of its findings (complexity: of the model scores).
    let axis_totals: BTreeMap<&'static str, f64> = BTreeMap::from([
        ("complexity", components.complexity),
        ("duplication", components.duplication),
        (
            "depth",
            components.dag_tangle_breakdown.report_chains
                + components.dag_tangle_breakdown.excess_depth,
        ),
        ("wrappers", components.wrappers),
        (
            "filter_drift",
            components.dag_tangle_breakdown.diamond_drift,
        ),
        ("orphans", components.dag_tangle_breakdown.orphans),
    ]);
    let total_score = round4(
        axis_totals
            .iter()
            .map(|(axis, total)| total * axis_weight(&config.score_weights, axis))
            .sum(),
    );
    let per_model = model_axis_scores(&models, &findings);
    let axes = axis_reports(&per_model, &axis_totals, &config.score_weights);

    let mut group_by: Vec<GroupBy> = Vec::new();
    for by in &config.group_by {
        if !group_by.contains(by) {
            group_by.push(*by);
        }
    }
    let membership: Vec<BTreeMap<String, Vec<String>>> = group_by
        .iter()
        .map(|by| {
            scored_keys
                .iter()
                .map(|k| {
                    (
                        k.clone(),
                        groups_of(&pipeline.models[k], *by, &config.tag_groups),
                    )
                })
                .collect()
        })
        .collect();
    let groups = build_groupings(
        &group_by,
        &membership,
        &per_model,
        &config.score_weights,
        total_score,
        &mut findings,
    );

    UntangleReport {
        total_score,
        components,
        weights: weights.clone(),
        models,
        findings,
        axes,
        groups,
        findings_summary: None,
        suppressions: None,
        usage_rollup,
        unknown,
    }
}

/// Compare two [`UntangleReport`] snapshots (`after - before`).
pub fn diff_untangle(before: &UntangleReport, after: &UntangleReport) -> UntangleDiff {
    let total_delta = round4(after.total_score - before.total_score);
    let component_deltas = ComponentDeltas {
        complexity: round4(after.components.complexity - before.components.complexity),
        duplication: round4(after.components.duplication - before.components.duplication),
        duplication_breakdown: after
            .components
            .duplication_breakdown
            .delta(&before.components.duplication_breakdown),
        wrappers: round4(after.components.wrappers - before.components.wrappers),
        dag_tangle: round4(after.components.dag_tangle - before.components.dag_tangle),
        dag_tangle_breakdown: after
            .components
            .dag_tangle_breakdown
            .delta(&before.components.dag_tangle_breakdown),
    };

    let before_map: BTreeMap<&str, f64> = before
        .models
        .iter()
        .map(|m| {
            (
                m.model.as_str(),
                round4(m.complexity_score + m.wrapper_penalty),
            )
        })
        .collect();
    let after_map: BTreeMap<&str, f64> = after
        .models
        .iter()
        .map(|m| {
            (
                m.model.as_str(),
                round4(m.complexity_score + m.wrapper_penalty),
            )
        })
        .collect();

    let mut added_models = Vec::new();
    let mut removed_models = Vec::new();
    let mut improved_models = Vec::new();
    let mut regressed_models = Vec::new();

    for (model, &b_score) in &before_map {
        match after_map.get(model) {
            None => removed_models.push((*model).to_string()),
            Some(&a_score) => {
                let delta = round4(a_score - b_score);
                if delta < -DELTA_EPSILON {
                    improved_models.push(ModelDelta {
                        model: (*model).to_string(),
                        before_score: b_score,
                        after_score: a_score,
                        delta,
                    });
                } else if delta > DELTA_EPSILON {
                    regressed_models.push(ModelDelta {
                        model: (*model).to_string(),
                        before_score: b_score,
                        after_score: a_score,
                        delta,
                    });
                }
            }
        }
    }
    for model in after_map.keys() {
        if !before_map.contains_key(model) {
            added_models.push((*model).to_string());
        }
    }

    improved_models.sort_by(|a, b| {
        a.delta
            .total_cmp(&b.delta)
            .then_with(|| a.model.cmp(&b.model))
    });
    regressed_models.sort_by(|a, b| {
        b.delta
            .total_cmp(&a.delta)
            .then_with(|| a.model.cmp(&b.model))
    });

    UntangleDiff {
        before_total: before.total_score,
        after_total: after.total_score,
        total_delta,
        improved: total_delta < -DELTA_EPSILON,
        component_deltas,
        improved_models,
        regressed_models,
        added_models,
        removed_models,
        group_deltas: diff_groups(&before.groups, &after.groups),
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_pipeline::load_from_files;

    fn project(files: &[(&str, &str)]) -> Pipeline {
        let map: BTreeMap<String, String> = files
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        load_from_files(&map, None).expect("project loads")
    }

    #[test]
    fn inlining_two_moderate_models_into_one_worsens_score() {
        let separate = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/customers.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "customers" }"#,
            ),
            (
                "definitions/orders_enriched.sqlx",
                r#"config { type: "table" }
SELECT
  o.order_id,
  o.customer_id,
  CASE WHEN o.amount > 500 THEN 'large' WHEN o.amount > 100 THEN 'medium' ELSE 'small' END AS tier,
  CASE WHEN o.status = 'paid' AND o.refunded = FALSE THEN o.amount ELSE 0 END AS net_amount,
  SUM(o.amount) OVER (PARTITION BY o.customer_id ORDER BY o.created_at) AS running_total
FROM ${ref("orders")} AS o
WHERE o.created_at >= DATE '2025-01-01' AND o.region IN ('US', 'EU')"#,
            ),
            (
                "definitions/sales_daily.sqlx",
                r#"config { type: "table" }
SELECT
  c.segment,
  DATE_TRUNC(e.order_date, DAY) AS day,
  CASE WHEN c.country = 'US' THEN 'domestic' WHEN c.country = 'CA' THEN 'north' ELSE 'intl' END AS market,
  CASE WHEN c.active = TRUE AND c.tier = 'gold' THEN 1 ELSE 0 END AS is_priority,
  COUNT(*) OVER (PARTITION BY c.segment ORDER BY c.signup_date) AS segment_rank
FROM ${ref("orders_enriched")} AS e
JOIN ${ref("customers")} AS c ON e.customer_id = c.customer_id
WHERE c.deleted_at IS NULL AND c.segment IS NOT NULL"#,
            ),
        ]);

        let inlined = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/customers.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "customers" }"#,
            ),
            (
                "definitions/sales_daily.sqlx",
                r#"config { type: "table" }
WITH orders_enriched AS (
  SELECT
    o.order_id,
    o.customer_id,
    CASE WHEN o.amount > 500 THEN 'large' WHEN o.amount > 100 THEN 'medium' ELSE 'small' END AS tier,
    CASE WHEN o.status = 'paid' AND o.refunded = FALSE THEN o.amount ELSE 0 END AS net_amount,
    SUM(o.amount) OVER (PARTITION BY o.customer_id ORDER BY o.created_at) AS running_total
  FROM ${ref("orders")} AS o
  WHERE o.created_at >= DATE '2025-01-01' AND o.region IN ('US', 'EU')
)
SELECT
  c.segment,
  DATE_TRUNC(e.order_date, DAY) AS day,
  CASE WHEN c.country = 'US' THEN 'domestic' WHEN c.country = 'CA' THEN 'north' ELSE 'intl' END AS market,
  CASE WHEN c.active = TRUE AND c.tier = 'gold' THEN 1 ELSE 0 END AS is_priority,
  COUNT(*) OVER (PARTITION BY c.segment ORDER BY c.signup_date) AS segment_rank
FROM orders_enriched AS e
JOIN ${ref("customers")} AS c ON e.customer_id = c.customer_id
WHERE c.deleted_at IS NULL AND c.segment IS NOT NULL"#,
            ),
        ]);

        let cfg = UntangleConfig::default();
        let r_sep = score_pipeline(&separate, &cfg, None);
        let r_in = score_pipeline(&inlined, &cfg, None);
        assert!(
            r_in.components.complexity > r_sep.components.complexity,
            "inlined complexity {} should exceed separate {}",
            r_in.components.complexity,
            r_sep.components.complexity
        );
        assert!(
            r_in.total_score > r_sep.total_score,
            "inlined total {} should exceed separate {}",
            r_in.total_score,
            r_sep.total_score
        );
    }

    #[test]
    fn replacing_hand_maintained_duplicates_with_core_and_generated_cubes_improves_score() {
        let duplicated = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/customers.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "customers" }"#,
            ),
            (
                "definitions/sales_by_region.sqlx",
                r#"config { type: "table" }
SELECT
  c.region,
  CASE WHEN o.status = 'paid' THEN 'ok' WHEN o.status = 'pending' THEN 'wait' ELSE 'other' END AS status_group,
  SUM(COALESCE(o.amount, 0) * o.quantity) AS revenue
FROM ${ref("orders")} AS o
JOIN ${ref("customers")} AS c ON o.customer_id = c.customer_id
WHERE o.created_at >= DATE '2025-01-01'
GROUP BY c.region, status_group"#,
            ),
            (
                "definitions/sales_by_channel.sqlx",
                r#"config { type: "table" }
SELECT
  c.channel,
  CASE WHEN o.status = 'paid' THEN 'ok' WHEN o.status = 'pending' THEN 'wait' ELSE 'other' END AS status_group,
  SUM(COALESCE(o.amount, 0) * o.quantity) AS revenue
FROM ${ref("orders")} AS o
JOIN ${ref("customers")} AS c ON o.customer_id = c.customer_id
WHERE o.created_at >= DATE '2025-01-01'
GROUP BY c.channel, status_group"#,
            ),
            (
                "definitions/sales_by_segment.sqlx",
                r#"config { type: "table" }
SELECT
  c.segment,
  CASE WHEN o.status = 'paid' THEN 'ok' WHEN o.status = 'pending' THEN 'wait' ELSE 'other' END AS status_group,
  SUM(COALESCE(o.amount, 0) * o.quantity) AS revenue
FROM ${ref("orders")} AS o
JOIN ${ref("customers")} AS c ON o.customer_id = c.customer_id
WHERE o.created_at >= DATE '2025-01-01'
GROUP BY c.segment, status_group"#,
            ),
        ]);

        let refactored = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/customers.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "customers" }"#,
            ),
            (
                "definitions/core_sales.sqlx",
                r#"config { type: "table" }
SELECT
  c.region,
  c.channel,
  c.segment,
  CASE WHEN o.status = 'paid' THEN 'ok' WHEN o.status = 'pending' THEN 'wait' ELSE 'other' END AS status_group,
  COALESCE(o.amount, 0) * o.quantity AS revenue
FROM ${ref("orders")} AS o
JOIN ${ref("customers")} AS c ON o.customer_id = c.customer_id
WHERE o.created_at >= DATE '2025-01-01'"#,
            ),
            (
                "definitions/generated/cube_region.sqlx",
                r#"config { type: "table", tags: ["generated"] }
SELECT region, status_group, SUM(revenue) AS revenue FROM ${ref("core_sales")} GROUP BY region, status_group"#,
            ),
            (
                "definitions/generated/cube_channel.sqlx",
                r#"config { type: "table", tags: ["generated"] }
SELECT channel, status_group, SUM(revenue) AS revenue FROM ${ref("core_sales")} GROUP BY channel, status_group"#,
            ),
            (
                "definitions/generated/cube_segment.sqlx",
                r#"config { type: "table", tags: ["generated"] }
SELECT segment, status_group, SUM(revenue) AS revenue FROM ${ref("core_sales")} GROUP BY segment, status_group"#,
            ),
        ]);

        let mut cfg = UntangleConfig::default();
        cfg.generated_tags.insert("generated".to_string());
        let before = score_pipeline(&duplicated, &cfg, None);
        let after = score_pipeline(&refactored, &cfg, None);

        assert!(
            before.components.duplication > 0.0,
            "expected duplication penalty before refactor, got {before:?}"
        );
        assert!(
            after.components.duplication < before.components.duplication,
            "expected duplication to drop: before={}, after={}",
            before.components.duplication,
            after.components.duplication
        );
        assert!(
            after.total_score < before.total_score,
            "expected total score to improve: before={}, after={}",
            before.total_score,
            after.total_score
        );
        let diff = diff_untangle(&before, &after);
        assert!(diff.improved);
        assert!(diff.total_delta < 0.0);
    }

    #[test]
    fn diamond_usage_rollup_does_not_double_count() {
        let pipe = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "table" } SELECT 1 AS id, 10 AS amount"#,
            ),
            (
                "definitions/left_branch.sqlx",
                r#"config { type: "table" } SELECT id, amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/right_branch.sqlx",
                r#"config { type: "table" } SELECT id, amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/exec_dashboard.sqlx",
                r#"config { type: "table" }
SELECT l.id, l.amount + r.amount AS total
FROM ${ref("left_branch")} AS l
JOIN ${ref("right_branch")} AS r ON l.id = r.id"#,
            ),
        ]);

        let csv = "\
table_name,query_count_last_10_days,report_views,dashboard_views,cost_score
`p.d.orders`,5,0,0,1.5
D.LEFT_BRANCH,10,1,0,2.5
right_branch,20,2,0,3.0
exec_dashboard,100,4,12,5.0
missing_table,7,1,1,0.5
";
        let usage = UsageTable::from_csv(csv).expect("csv parses");
        let rollup = rollup_usage(&pipe, &usage);

        let orders = &rollup.models["p.d.orders"];
        assert_eq!(orders.direct.query_count, 5);
        // Must count exec_dashboard ONCE (5 + 10 + 20 + 100 = 135, NOT 235!).
        assert_eq!(orders.rolled_up.query_count, 135);
        assert_eq!(orders.rolled_up.report_views, 7);
        assert_eq!(orders.rolled_up.dashboard_views, 12);
        assert_eq!(orders.rolled_up.extra.get("cost_score"), Some(&12.0));
        assert_eq!(
            orders.downstream_consumers,
            vec!["p.d.exec_dashboard", "p.d.left_branch", "p.d.right_branch"]
        );
        assert_eq!(rollup.unmatched_tables, vec!["missing_table"]);
        assert_eq!(rollup.matched_rows, 4);
        assert_eq!(rollup.total_rows, 5);

        // JSON object wrapper forms also work with case-insensitive aliases.
        let json = r#"{"usage":[{"MODEL":"orders","reads":5,"report_views":1,"dashboard_views":2,"latency_ms":12.34}]}"#;
        let parsed = UsageTable::from_json(json).expect("json parses");
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].table, "orders");
        assert_eq!(parsed.rows[0].query_count, 5);
        assert_eq!(parsed.rows[0].extra.get("latency_ms"), Some(&12.34));
    }

    #[test]
    fn usage_parser_rejects_bad_inputs_without_leaking_values() {
        let err = UsageTable::from_csv("table,query_count\nsecret_table_xyz,not_a_num\n")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secret_table_xyz"));
        assert!(!err.contains("not_a_num"));

        let err2 = UsageTable::from_json(r#"{"other":[]}"#)
            .unwrap_err()
            .to_string();
        assert!(err2.contains("rows") && err2.contains("usage"));

        let err3 = UsageTable::from_json(r#"[{"table":"secret_model","queries":-5}]"#)
            .unwrap_err()
            .to_string();
        assert!(!err3.contains("secret_model"));

        let err4 = UsageTable::from_json(r#"{"jobs":[{"job_id":"j1","schedule":"0 * * * *"}]}"#)
            .unwrap_err()
            .to_string();
        assert!(
            err4.contains("jobs") && err4.contains("table references"),
            "{err4}"
        );
        assert!(!err4.contains("j1"), "{err4}");

        let err5 = UsageTable::from_json(r#"{"dashboards":[{"name":"exec_board","owner":"bi"}]}"#)
            .unwrap_err()
            .to_string();
        assert!(
            err5.contains("dashboards") && err5.contains("table references"),
            "{err5}"
        );
        assert!(!err5.contains("exec_board"), "{err5}");
    }

    #[test]
    fn diamond_drift_detects_differing_filters_and_ignores_identical_filters() {
        let drifted = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/orders_paid.sqlx",
                r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS paid_amt
FROM ${ref("orders")} AS o
WHERE o.status = 'paid' AND o.amount > 0
GROUP BY customer_id"#,
            ),
            (
                "definitions/orders_refunded.sqlx",
                r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS refunded_amt
FROM ${ref("orders")} AS ord
WHERE ord.status = 'refunded' AND ord.amount > 0
GROUP BY customer_id"#,
            ),
            (
                "definitions/customer_summary.sqlx",
                r#"config { type: "table" }
SELECT p.customer_id, p.paid_amt, r.refunded_amt
FROM ${ref("orders_paid")} AS p
JOIN ${ref("orders_refunded")} AS r ON p.customer_id = r.customer_id"#,
            ),
        ]);

        let identical = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/branch_a.sqlx",
                r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS total_amt
FROM ${ref("orders")} AS o
WHERE o.status = 'paid' AND o.amount > 0
GROUP BY customer_id"#,
            ),
            (
                "definitions/branch_b.sqlx",
                r#"config { type: "table" }
SELECT customer_id, COUNT(*) AS order_cnt
FROM ${ref("orders")} AS ord
WHERE ord.amount > 0 AND ord.status = 'paid'
GROUP BY customer_id"#,
            ),
            (
                "definitions/customer_summary.sqlx",
                r#"config { type: "table" }
SELECT a.customer_id, a.total_amt, b.order_cnt
FROM ${ref("branch_a")} AS a
JOIN ${ref("branch_b")} AS b ON a.customer_id = b.customer_id"#,
            ),
        ]);

        let cfg = UntangleConfig::default();
        let r_drifted = score_pipeline(&drifted, &cfg, None);
        assert!(
            r_drifted.findings.iter().any(|f| f.kind == "diamond_drift"),
            "expected diamond_drift finding, got {:?}",
            r_drifted.findings
        );
        assert!(r_drifted.components.dag_tangle_breakdown.diamond_drift > 0.0);

        let r_identical = score_pipeline(&identical, &cfg, None);
        assert!(
            !r_identical
                .findings
                .iter()
                .any(|f| f.kind == "diamond_drift"),
            "did not expect false diamond_drift finding, got {:?}",
            r_identical.findings
        );
        assert_eq!(
            r_identical.components.dag_tangle_breakdown.diamond_drift,
            0.0
        );
    }

    /// A diamond over `shop.orders` whose branches filter with `f1` and `f2`.
    fn diamond_with(f1: &str, f2: &str) -> Pipeline {
        let branch = |name: &str, alias: &str, filter: &str| {
            (
                format!("definitions/{name}.sqlx"),
                format!(
                    "config {{ type: \"table\" }}\nSELECT customer_id, amount\nFROM ${{ref(\"orders\")}} AS {alias}\nWHERE {filter}"
                ),
            )
        };
        let files = [
            (
                "workflow_settings.yaml".to_string(),
                "defaultProject: p\ndefaultDataset: d\n".to_string(),
            ),
            (
                "definitions/orders.sqlx".to_string(),
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#.to_string(),
            ),
            branch("branch_a", "o", &f1.replace("{t}", "o")),
            branch("branch_b", "ord", &f2.replace("{t}", "ord")),
            (
                "definitions/customer_summary.sqlx".to_string(),
                "config { type: \"table\" }\nSELECT a.customer_id, a.amount, b.amount AS other\nFROM ${ref(\"branch_a\")} AS a\nJOIN ${ref(\"branch_b\")} AS b ON a.customer_id = b.customer_id".to_string(),
            ),
        ];
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        project(&refs)
    }

    fn drift_of(f1: &str, f2: &str) -> Option<crate::untangle_drift::DiamondDrift> {
        let report = score_pipeline(&diamond_with(f1, f2), &UntangleConfig::default(), None);
        report
            .findings
            .into_iter()
            .find(|f| f.kind == "diamond_drift")
            .map(|f| f.drift.expect("drift detail"))
    }

    #[test]
    fn diamond_alias_and_formatting_differences_give_no_finding() {
        for (f1, f2) in [
            (
                "{t}.status = 'paid' AND {t}.amount > 0",
                "0 < {t}.amount   AND\n  'paid' = {t}.status",
            ),
            ("{t}.status = 'paid'", "(({t}.status) = 'paid')"),
            ("{t}.amount > 0 AND {t}.amount > 0", "{t}.amount > 0"),
            ("{t}.amount > 0 AND {t}.amount > -1", "{t}.amount > 0"),
        ] {
            assert!(drift_of(f1, f2).is_none(), "{f1} vs {f2}");
        }
    }

    #[test]
    fn diamond_subset_names_differing_predicate_and_example() {
        let d = drift_of("{t}.status IN ('a', 'b')", "{t}.status = 'a'").expect("drift");
        assert!(d.model.ends_with("customer_summary") && d.ancestor.ends_with("orders"));
        assert_eq!((d.branch_pairs, d.drifted_pairs), (1, 1));
        let p = &d.pairs[0];
        assert_eq!(p.relation, "subset");
        assert_eq!(p.narrower.as_deref(), Some("p.d.branch_b"));
        assert_eq!(p.first_only, vec!["status IN ('a', 'b')".to_string()]);
        assert_eq!(p.second_only, vec!["status = 'a'".to_string()]);
        assert_eq!(p.examples.len(), 1);
        assert_eq!(p.examples[0].admitted_by, "p.d.branch_a");
        assert_eq!(p.examples[0].dropped_by, "p.d.branch_b");
        assert_eq!(p.examples[0].values["status"], "'b'");
    }

    #[test]
    fn diamond_disjoint_and_conflicting_and_undecided() {
        let d = drift_of("{t}.status = 'paid'", "{t}.status = 'refunded'").expect("drift");
        assert_eq!(d.pairs[0].relation, "disjoint");
        assert!(d.pairs[0].examples.is_empty());

        let d = drift_of("{t}.amount > 5", "{t}.amount < 10").expect("drift");
        let p = &d.pairs[0];
        assert_eq!(p.relation, "conflicting");
        assert_eq!(p.examples.len(), 2);
        assert_ne!(p.examples[0].admitted_by, p.examples[1].admitted_by);
        let d = drift_of("LOWER({t}.note) = 'x'", "UPPER({t}.note) = 'x'").expect("drift");
        let p = &d.pairs[0];
        assert_eq!(p.relation, "undecided");
        assert!(p.examples.is_empty() && p.narrower.is_none() && p.note.is_some());
        assert!(d.pairs[0].examples.is_empty() || d.pairs[0].relation == "conflicting");
    }

    #[test]
    fn diamond_fingerprint_is_kind_key_and_models() {
        let report = score_pipeline(
            &diamond_with("{t}.status = 'paid'", "{t}.status = 'refunded'"),
            &UntangleConfig::default(),
            None,
        );
        let f = report
            .findings
            .iter()
            .find(|f| f.kind == "diamond_drift")
            .unwrap();
        let d = f.drift.as_ref().unwrap();
        assert_eq!(
            f.fingerprint,
            finding_fingerprint(
                "diamond_drift",
                &format!("{}->{}", d.ancestor, d.model),
                &f.models
            )
        );
    }

    #[test]
    fn diamond_groups_branch_pairs_per_model_and_ancestor() {
        let branch = |name: &str, filter: &str| {
            (
                format!("definitions/{name}.sqlx"),
                format!(
                    "config {{ type: \"table\" }}\nSELECT customer_id, amount\nFROM ${{ref(\"orders\")}} AS o\nWHERE {filter}"
                ),
            )
        };
        let files = [
            ("workflow_settings.yaml".to_string(), "defaultProject: p\ndefaultDataset: d\n".to_string()),
            (
                "definitions/orders.sqlx".to_string(),
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#.to_string(),
            ),
            branch("b1", "o.status = 'paid'"),
            branch("b2", "'paid' = o.status"),
            branch("b3", "o.status = 'refunded'"),
            (
                "definitions/summary.sqlx".to_string(),
                "config { type: \"table\" }\nSELECT a.customer_id\nFROM ${ref(\"b1\")} AS a\nJOIN ${ref(\"b2\")} AS b ON a.customer_id = b.customer_id\nJOIN ${ref(\"b3\")} AS c ON a.customer_id = c.customer_id".to_string(),
            ),
        ];
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let report = score_pipeline(&project(&refs), &UntangleConfig::default(), None);
        let found: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.kind == "diamond_drift")
            .collect();
        assert_eq!(found.len(), 1, "one finding per model and ancestor");
        let d = found[0].drift.as_ref().unwrap();
        // b1/b2 are the same filter; each differs from b3.
        assert_eq!((d.branch_pairs, d.drifted_pairs), (3, 2));
        assert!(d.pairs.iter().all(|p| p.relation == "disjoint"));
    }
    #[test]
    fn wrapper_detection_uses_transforms_and_exempts_endpoints_and_generated() {
        let pipe = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/orders_wrapper.sqlx",
                r#"config { type: "view" }
SELECT order_id AS id, CAST(amount AS NUMERIC) AS amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/orders_endpoint.sqlx",
                r#"config { type: "view" }
SELECT order_id AS id, amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/orders_gen.sqlx",
                r#"config { type: "view", tags: ["generated"] }
SELECT order_id AS id, amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/sales_daily.sqlx",
                r#"config { type: "table" }
SELECT order_date, SUM(amount) AS revenue FROM ${ref("orders")} GROUP BY order_date"#,
            ),
        ]);

        let mut cfg = UntangleConfig::default();
        cfg.generated_tags.insert("generated".to_string());
        cfg.endpoint_models.insert("orders_endpoint".to_string());
        let report = score_pipeline(&pipe, &cfg, None);

        let by_model: BTreeMap<&str, &ModelUntangleScore> = report
            .models
            .iter()
            .map(|m| (m.model.as_str(), m))
            .collect();
        assert!(by_model["p.d.orders_wrapper"].is_wrapper);
        assert_eq!(
            by_model["p.d.orders_wrapper"].wrapper_penalty,
            cfg.weights.wrapper_weight
        );
        assert!(by_model["p.d.orders_endpoint"].is_wrapper);
        assert_eq!(by_model["p.d.orders_endpoint"].wrapper_penalty, 0.0);
        assert!(by_model["p.d.orders_gen"].is_wrapper);
        assert_eq!(by_model["p.d.orders_gen"].wrapper_penalty, 0.0);
        assert!(!by_model["p.d.sales_daily"].is_wrapper);
        assert_eq!(report.components.wrappers, cfg.weights.wrapper_weight);
    }

    #[test]
    fn report_chain_depth_and_orphan_penalty_with_usage() {
        let pipe = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/raw_orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/unused_check.sqlx",
                r#"config { type: "assertion" } SELECT order_id FROM ${ref("orders")} WHERE amount < 0"#,
            ),
            (
                "definitions/s1.sqlx",
                r#"config { type: "table" } SELECT order_id, amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/s2.sqlx",
                r#"config { type: "table" } SELECT order_id, amount + 1 AS amount FROM ${ref("s1")}"#,
            ),
            (
                "definitions/s3.sqlx",
                r#"config { type: "table" } SELECT order_id, amount + 1 AS amount FROM ${ref("s2")}"#,
            ),
            (
                "definitions/sales_report.sqlx",
                r#"config { type: "table" } SELECT order_id, SUM(amount) AS total FROM ${ref("s3")} GROUP BY order_id"#,
            ),
            (
                "definitions/exec_dashboard.sqlx",
                r#"config { type: "table" } SELECT order_id, total * 2 AS scaled FROM ${ref("sales_report")}"#,
            ),
            (
                "definitions/stale_model.sqlx",
                r#"config { type: "table" } SELECT order_id, amount * 3 AS triple FROM ${ref("orders")}"#,
            ),
        ]);

        let usage = UsageTable::from_csv(
            "table,query_count,report_views,dashboard_views\n\
             sales_report,10,5,0\n\
             exec_dashboard,50,0,20\n",
        )
        .unwrap();

        let cfg = UntangleConfig::default();
        let without_usage = score_pipeline(&pipe, &cfg, None);
        assert_eq!(without_usage.components.dag_tangle_breakdown.orphans, 0.0);
        assert!(without_usage.usage_rollup.is_none());

        let with_usage = score_pipeline(&pipe, &cfg, Some(&usage));
        assert!(with_usage.usage_rollup.is_some());
        assert!(
            with_usage.findings.iter().any(|f| f.kind == "report_chain"),
            "expected report_chain finding, got {:?}",
            with_usage.findings
        );
        assert!(
            with_usage.findings.iter().any(|f| f.kind == "excess_depth"),
            "expected excess_depth finding, got {:?}",
            with_usage.findings
        );
        let orphan_models: Vec<&str> = with_usage
            .models
            .iter()
            .filter(|m| m.orphan)
            .map(|m| m.model.as_str())
            .collect();
        assert_eq!(orphan_models, vec!["p.d.stale_model"]);
        assert_eq!(
            with_usage.components.dag_tangle_breakdown.orphans,
            cfg.weights.orphan_weight
        );
    }

    #[test]
    fn diff_untangle_is_deterministic_and_tracks_changes() {
        let before_pipe = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "table" } SELECT id, amount FROM raw_orders WHERE status = 'paid'"#,
            ),
            (
                "definitions/wrapper.sqlx",
                r#"config { type: "view" } SELECT id, amount FROM ${ref("orders")}"#,
            ),
            (
                "definitions/old_model.sqlx",
                r#"config { type: "table" } SELECT id FROM raw_orders"#,
            ),
        ]);
        let after_pipe = project(&[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "table" } SELECT id, amount FROM raw_orders WHERE status = 'paid'"#,
            ),
            (
                "definitions/new_model.sqlx",
                r#"config { type: "table" } SELECT id, SUM(amount) AS total FROM ${ref("orders")} GROUP BY id"#,
            ),
        ]);
        let cfg = UntangleConfig::default();
        let before = score_pipeline(&before_pipe, &cfg, None);
        let after = score_pipeline(&after_pipe, &cfg, None);
        let d1 = diff_untangle(&before, &after);
        let d2 = diff_untangle(&before, &after);
        assert_eq!(d1, d2);
        assert_eq!(
            d1.total_delta,
            round4(after.total_score - before.total_score)
        );
        assert_eq!(d1.added_models, vec!["p.d.new_model"]);
        assert_eq!(d1.removed_models, vec!["p.d.old_model", "p.d.wrapper"]);
        let self_diff = diff_untangle(&before, &before);
        assert_eq!(self_diff.total_delta, 0.0);
        assert!(!self_diff.improved);
        assert!(self_diff.improved_models.is_empty());
        assert!(self_diff.regressed_models.is_empty());
    }

    // ---------------------------------------------------------- groups, noise, fingerprints

    use crate::untangle_groups::{GroupBy, AXES};
    use crate::untangle_noise::{apply_noise_control, parse_date, NoiseOptions, SuppressionFile};

    const SETTINGS: (&str, &str) = (
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    const ORDERS: (&str, &str) = (
        "definitions/orders.sqlx",
        r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
    );
    const SALES_B: (&str, &str) = (
        "definitions/marts/sales_b.sqlx",
        r#"config { type: "table", tags: ["finance"] }
SELECT customer_id, SUM(amount) AS revenue, COALESCE(NULLIF(TRIM(region), ''), 'unknown') AS region_clean
FROM ${ref("orders")}
WHERE status = 'paid'
GROUP BY customer_id, region"#,
    );
    const OPS: (&str, &str) = (
        "definitions/ops/ops_rollup.sqlx",
        r#"config { type: "table", tags: ["ops"] }
SELECT customer_id, COALESCE(NULLIF(TRIM(region), ''), 'unknown') AS region_clean
FROM ${ref("orders")}"#,
    );

    fn sales_a(sql: &str) -> (String, String) {
        (
            "definitions/staging/sales_a.sqlx".to_string(),
            format!("config {{ type: \"table\", tags: [\"finance\", \"daily\"] }}\n{sql}"),
        )
    }

    fn dup_project(a_sql: &str) -> Pipeline {
        let a = sales_a(a_sql);
        project(&[SETTINGS, ORDERS, (&a.0, &a.1), SALES_B, OPS])
    }

    const A_PLAIN: &str = "SELECT customer_id, SUM(amount) AS revenue, COALESCE(NULLIF(TRIM(region), ''), 'unknown') AS region_clean\nFROM ${ref(\"orders\")}\nWHERE status = 'paid'\nGROUP BY customer_id, region";

    fn fingerprints(report: &UntangleReport) -> BTreeMap<String, String> {
        report
            .findings
            .iter()
            .map(|f| {
                (
                    format!("{}|{}", f.kind, f.models.join(",")),
                    f.fingerprint.clone(),
                )
            })
            .collect()
    }

    fn options(top: Option<usize>, today: &str) -> NoiseOptions<'static> {
        NoiseOptions {
            top,
            min_nodes: 0,
            kinds: BTreeSet::new(),
            suppressions: None,
            today: parse_date(today).unwrap(),
        }
    }

    #[test]
    fn fingerprints_survive_formatting_changes() {
        let plain = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let reformatted = "/* the daily numbers */\nselect   customer_id,\n   sum( amount )   as revenue,\n   coalesce( nullif( trim( region ), '' ),  'unknown' ) as region_clean -- cleaned\n  from ${ref(\"orders\")}\n\n where status   =  'paid'\n group by customer_id,\n region";
        let again = score_pipeline(&dup_project(reformatted), &UntangleConfig::default(), None);
        let before = fingerprints(&plain);
        assert!(
            before.keys().any(|k| k.starts_with("exact_duplicate")),
            "{before:?}"
        );
        assert!(before.keys().any(|k| k.starts_with("repeated_expression")));
        assert_eq!(before, fingerprints(&again));
        for f in &plain.findings {
            assert_eq!(f.fingerprint.len(), 16);
        }
        // A real change of the SQL changes the fingerprint of the duplicate.
        let changed = A_PLAIN.replace("'paid'", "'open'");
        let other = score_pipeline(&dup_project(&changed), &UntangleConfig::default(), None);
        assert_ne!(before, fingerprints(&other));
    }

    #[test]
    fn repeated_expression_is_one_finding_listing_its_sites() {
        let report = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let found: Vec<&UntangleFinding> = report
            .findings
            .iter()
            .filter(|f| f.kind == "repeated_expression")
            .collect();
        let coalesce: Vec<_> = found
            .iter()
            .filter(|f| f.sites.iter().any(|s| s.model == "p.d.ops_rollup"))
            .collect();
        assert_eq!(coalesce.len(), 1, "{found:?}");
        let sites: Vec<&str> = coalesce[0].sites.iter().map(|s| s.model.as_str()).collect();
        assert_eq!(sites, vec!["p.d.ops_rollup", "p.d.sales_a", "p.d.sales_b"]);
        assert!(coalesce[0].nodes.unwrap() >= 5);
        assert!(
            coalesce[0].detail.contains("also covers 2"),
            "{}",
            coalesce[0].detail
        );
        assert!(coalesce[0].impact > 0.0);
    }

    #[test]
    fn findings_are_ranked_by_impact_with_readers() {
        let report = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let impacts: Vec<f64> = report.findings.iter().map(|f| f.impact).collect();
        let mut sorted = impacts.clone();
        sorted.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(impacts, sorted);
        // size x copies x readers: a duplicate read by a downstream model ranks higher.
        let a = sales_a(A_PLAIN);
        let reader = (
            "definitions/marts/reader.sqlx",
            r#"config { type: "table" } SELECT customer_id FROM ${ref("sales_a")}"#,
        );
        let with_reader = project(&[SETTINGS, ORDERS, (&a.0, &a.1), SALES_B, OPS, reader]);
        let r2 = score_pipeline(&with_reader, &UntangleConfig::default(), None);
        let dup = |r: &UntangleReport| {
            r.findings
                .iter()
                .find(|f| f.kind == "exact_duplicate")
                .unwrap()
                .impact
        };
        assert!(dup(&r2) > dup(&report));
        let f = r2
            .findings
            .iter()
            .find(|f| f.kind == "exact_duplicate")
            .unwrap();
        assert_eq!(f.impact, round4(f.nodes.unwrap() as f64 * 2.0 * 2.0));
    }

    #[test]
    fn groups_count_a_model_in_each_tag_and_once_in_totals() {
        let cfg = UntangleConfig {
            group_by: vec![
                GroupBy::Tag,
                GroupBy::Folder,
                GroupBy::Schema,
                GroupBy::TagGroup,
            ],
            tag_groups: BTreeMap::from([("money".to_string(), vec!["FINANCE".to_string()])]),
            ..UntangleConfig::default()
        };
        let report = score_pipeline(&dup_project(A_PLAIN), &cfg, None);
        let tags = report.groups.iter().find(|g| g.by == "tag").unwrap();
        let by_name: BTreeMap<&str, &crate::untangle_groups::GroupEntry> =
            tags.groups.iter().map(|g| (g.group.as_str(), g)).collect();
        // sales_a has two tags (finance, daily); sales_b one (finance); ops_rollup one.
        assert_eq!(by_name["finance"].models, 2);
        assert_eq!(by_name["daily"].models, 1);
        assert_eq!(by_name["ops"].models, 1);
        assert_eq!(tags.total_models, 3);
        assert_eq!(tags.total_models, report.models.len());
        // Totals are not inflated: the report total is the same with and without grouping.
        let plain = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        assert_eq!(report.total_score, plain.total_score);
        // The model that is in two groups counts fully in both.
        let a_score = {
            let per = crate::untangle_groups::model_axis_scores(&report.models, &report.findings);
            AXES.iter()
                .map(|a| per[a].get("p.d.sales_a").copied().unwrap_or(0.0))
                .sum::<f64>()
        };
        assert!(by_name["daily"].score >= round4(a_score) - 0.001);
        assert!(by_name["daily"].score > 0.0);
        // Every finding is attributed to its groups, for every grouping.
        for f in &report.findings {
            for by in ["tag", "folder", "schema", "tag-group"] {
                assert!(f.groups.contains_key(by), "{} lacks {by}", f.kind);
            }
        }
        let dup = report
            .findings
            .iter()
            .find(|f| f.kind == "exact_duplicate")
            .unwrap();
        assert_eq!(dup.groups["tag"], vec!["daily", "finance"]);
        assert_eq!(dup.groups["folder"], vec!["marts", "staging"]);
        assert_eq!(dup.groups["tag-group"], vec!["money"]);
        let folders = report.groups.iter().find(|g| g.by == "folder").unwrap();
        let names: BTreeSet<&str> = folders.groups.iter().map(|g| g.group.as_str()).collect();
        assert_eq!(names, BTreeSet::from(["marts", "ops", "staging"]));
        let schemas = report.groups.iter().find(|g| g.by == "schema").unwrap();
        assert_eq!(schemas.groups.len(), 1);
        assert_eq!(schemas.groups[0].models, 3);
        // Groups are listed largest first.
        let scores: Vec<f64> = tags.groups.iter().map(|g| g.score).collect();
        let mut sorted = scores.clone();
        sorted.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(scores, sorted);
    }

    #[test]
    fn models_without_a_tag_fall_in_the_none_group() {
        let cfg = UntangleConfig {
            group_by: vec![GroupBy::Tag],
            ..UntangleConfig::default()
        };
        let p = project(&[
            SETTINGS,
            ORDERS,
            (
                "definitions/plain.sqlx",
                r#"config { type: "table" } SELECT id FROM ${ref("orders")}"#,
            ),
        ]);
        let report = score_pipeline(&p, &cfg, None);
        assert_eq!(report.groups[0].groups[0].group, "(none)");
    }

    #[test]
    fn axes_have_totals_and_per_model_shares_and_weights_scale_the_total() {
        let report = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        assert_eq!(report.axes.len(), AXES.len());
        let sum: f64 = report.axes.iter().map(|a| a.weighted_total).sum();
        assert!((sum - report.total_score).abs() < 0.001);
        for axis in &report.axes {
            if axis.total > 0.0 {
                let shares: f64 = axis.models.iter().map(|m| m.share).sum();
                assert!((shares - 1.0).abs() < 0.01, "{}: {shares}", axis.axis);
                let own: f64 = axis.models.iter().map(|m| m.score).sum();
                assert!((own - axis.total).abs() < 0.01, "{}", axis.axis);
            }
        }
        let dup = report
            .axes
            .iter()
            .find(|a| a.axis == "duplication")
            .unwrap();
        assert!(dup.total > 0.0);
        let weighted = score_pipeline(
            &dup_project(A_PLAIN),
            &UntangleConfig {
                score_weights: BTreeMap::from([
                    ("duplication".to_string(), 3.0),
                    ("complexity".to_string(), 0.0),
                ]),
                ..UntangleConfig::default()
            },
            None,
        );
        let expect = round4(dup.total * 3.0 + report.components.wrappers);
        assert_eq!(weighted.total_score, expect);
        assert_eq!(weighted.components, report.components);
        let w = weighted
            .axes
            .iter()
            .find(|a| a.axis == "duplication")
            .unwrap();
        assert_eq!(w.weight, 3.0);
        assert_eq!(w.weighted_total, round4(dup.total * 3.0));
    }

    #[test]
    fn group_deltas_are_sorted_by_the_size_of_the_change() {
        let cfg = UntangleConfig {
            group_by: vec![GroupBy::Folder],
            ..UntangleConfig::default()
        };
        let before = score_pipeline(&dup_project(A_PLAIN), &cfg, None);
        // After: the staging copy is removed (staging group disappears, marts improves) and a
        // large new model lands in a new folder.
        let big = (
            "definitions/new_area/big.sqlx",
            r#"config { type: "table" }
SELECT a.customer_id,
  CASE WHEN a.amount > 500 THEN 'large' WHEN a.amount > 100 THEN 'medium' ELSE 'small' END AS tier,
  SUM(a.amount) OVER (PARTITION BY a.customer_id ORDER BY a.created_at) AS running
FROM ${ref("orders")} AS a
JOIN ${ref("orders")} AS b ON a.order_id = b.order_id
WHERE a.status = 'paid' AND b.region IN ('US', 'EU')"#,
        );
        let after_p = project(&[SETTINGS, ORDERS, SALES_B, OPS, big]);
        let after = score_pipeline(&after_p, &cfg, None);
        let diff = diff_untangle(&before, &after);
        assert!(!diff.group_deltas.is_empty());
        let sizes: Vec<f64> = diff.group_deltas.iter().map(|d| d.delta.abs()).collect();
        let mut sorted = sizes.clone();
        sorted.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(sizes, sorted);
        let by: BTreeMap<&str, &crate::untangle_groups::GroupDelta> = diff
            .group_deltas
            .iter()
            .map(|d| (d.group.as_str(), d))
            .collect();
        assert!(by["staging"].delta < 0.0);
        assert_eq!(by["staging"].after_models, 0);
        assert!(by["new_area"].delta > 0.0);
        assert_eq!(by["new_area"].before_models, 0);
        // Deterministic.
        assert_eq!(diff, diff_untangle(&before, &after));
        // Without a grouping there are no group deltas.
        let plain = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        assert!(diff_untangle(&plain, &plain).group_deltas.is_empty());
    }

    #[test]
    fn top_n_hides_and_counts_what_it_cuts() {
        let full = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let n = full.findings.len();
        assert!(n >= 2, "{n}");
        let mut all = full.clone();
        apply_noise_control(&mut all, &options(None, "2026-12-19"));
        assert_eq!(all.findings, full.findings);
        let s = all.findings_summary.as_ref().unwrap();
        assert_eq!((s.total, s.shown, s.hidden_by_top, s.top), (n, n, 0, None));

        let mut top = full.clone();
        apply_noise_control(&mut top, &options(Some(1), "2026-12-19"));
        assert_eq!(top.findings, full.findings[..1].to_vec());
        let s = top.findings_summary.as_ref().unwrap();
        assert_eq!(
            (s.total, s.shown, s.hidden_by_top, s.top),
            (n, 1, n - 1, Some(1))
        );
        assert_eq!(
            s.total,
            s.shown + s.hidden_by_filters + s.suppressed + s.hidden_by_top
        );
        let by_kind_total: usize = s.by_kind.iter().map(|k| k.total).sum();
        let by_kind_shown: usize = s.by_kind.iter().map(|k| k.shown).sum();
        let by_kind_top: usize = s.by_kind.iter().map(|k| k.hidden_by_top).sum();
        assert_eq!((by_kind_total, by_kind_shown, by_kind_top), (n, 1, n - 1));
        // The score does not change.
        assert_eq!(top.total_score, full.total_score);
    }

    #[test]
    fn kinds_and_min_nodes_filter_and_are_counted() {
        let full = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let mut only = full.clone();
        let mut opts = options(None, "2026-12-19");
        opts.kinds = BTreeSet::from(["exact_duplicate".to_string()]);
        apply_noise_control(&mut only, &opts);
        assert!(only.findings.iter().all(|f| f.kind == "exact_duplicate"));
        let s = only.findings_summary.as_ref().unwrap();
        assert_eq!(
            s.hidden_by_filters,
            full.findings.len() - only.findings.len()
        );
        assert_eq!(s.total, full.findings.len());

        let mut big = full.clone();
        let mut opts = options(None, "2026-12-19");
        opts.min_nodes = 1000;
        apply_noise_control(&mut big, &opts);
        // Findings with a size are hidden; the ones without a size stay.
        assert!(big.findings.iter().all(|f| f.nodes.is_none()));
        let sized = full.findings.iter().filter(|f| f.nodes.is_some()).count();
        assert!(sized > 0);
        assert_eq!(
            big.findings_summary.as_ref().unwrap().hidden_by_filters,
            sized
        );
    }

    #[test]
    fn suppressions_match_by_fingerprint_models_and_glob_and_are_counted() {
        let full = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let dup = full
            .findings
            .iter()
            .find(|f| f.kind == "exact_duplicate")
            .unwrap();
        let file = SuppressionFile::parse(&format!(
            "suppressions:\n  - fingerprint: {}\n    reason: deliberate mirror\n  - models: [p.d.ops_rollup, p.d.sales_b]\n    kind: repeated_expression\n    reason: two audiences\n  - glob: \"p.d.nothing_*\"\n    reason: stale entry\n",
            dup.fingerprint
        ))
        .unwrap();
        let mut report = full.clone();
        let mut opts = options(None, "2026-12-19");
        opts.suppressions = Some(&file);
        apply_noise_control(&mut report, &opts);
        assert!(report
            .findings
            .iter()
            .all(|f| f.fingerprint != dup.fingerprint));
        let s = report.findings_summary.as_ref().unwrap();
        assert!(s.suppressed >= 2, "{s:?}");
        assert_eq!(
            s.total,
            s.shown + s.hidden_by_filters + s.suppressed + s.hidden_by_top
        );
        let sup = report.suppressions.as_ref().unwrap();
        assert_eq!(sup.today, "2026-12-19");
        let statuses: Vec<&str> = sup.entries.iter().map(|e| e.status.as_str()).collect();
        assert_eq!(statuses, vec!["applied", "applied", "unmatched"]);
        assert_eq!((sup.applied, sup.expired, sup.unmatched), (2, 0, 1));
        // A glob that covers every model of a finding.
        let glob = SuppressionFile::parse(
            "suppressions:\n  - glob: \"p.d.s*\"\n    reason: sales models\n",
        )
        .unwrap();
        let mut by_glob = full.clone();
        let mut opts = options(None, "2026-12-19");
        opts.suppressions = Some(&glob);
        apply_noise_control(&mut by_glob, &opts);
        assert!(by_glob
            .findings
            .iter()
            .all(|f| !f.models.iter().all(|m| m.starts_with("p.d.s"))));
        assert!(by_glob.findings_summary.as_ref().unwrap().suppressed > 0);
    }

    #[test]
    fn expired_suppressions_are_reported_and_not_applied() {
        let full = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let dup = full
            .findings
            .iter()
            .find(|f| f.kind == "exact_duplicate")
            .unwrap();
        let file = SuppressionFile::parse(&format!(
            "suppressions:\n  - fingerprint: {}\n    reason: until the merge\n    expires: 2026-12-18\n",
            dup.fingerprint
        ))
        .unwrap();
        // The day after the expiry: reported as expired, the finding is listed again.
        let mut late = full.clone();
        let mut opts = options(None, "2026-12-19");
        opts.suppressions = Some(&file);
        apply_noise_control(&mut late, &opts);
        assert!(late
            .findings
            .iter()
            .any(|f| f.fingerprint == dup.fingerprint));
        let sup = late.suppressions.as_ref().unwrap();
        assert_eq!((sup.applied, sup.expired), (0, 1));
        assert_eq!(sup.entries[0].status, "expired");
        assert_eq!(sup.entries[0].expires.as_deref(), Some("2026-12-18"));
        assert_eq!(sup.entries[0].matched_findings, 1);
        assert_eq!(late.findings_summary.as_ref().unwrap().suppressed, 0);
        // On the expiry day itself it still applies; the clock is only the parameter.
        let mut on_day = full.clone();
        let mut opts = options(None, "2026-12-18");
        opts.suppressions = Some(&file);
        apply_noise_control(&mut on_day, &opts);
        assert!(on_day
            .findings
            .iter()
            .all(|f| f.fingerprint != dup.fingerprint));
        assert_eq!(on_day.suppressions.as_ref().unwrap().expired, 0);
    }

    #[test]
    fn suppression_by_fingerprint_survives_reformatting() {
        let plain = score_pipeline(&dup_project(A_PLAIN), &UntangleConfig::default(), None);
        let dup = plain
            .findings
            .iter()
            .find(|f| f.kind == "exact_duplicate")
            .unwrap();
        let file = SuppressionFile::parse(&format!(
            "suppressions:\n  - fingerprint: {}\n    reason: mirror\n",
            dup.fingerprint
        ))
        .unwrap();
        let reformatted = "select customer_id, sum(amount) as revenue,\n  coalesce(nullif(trim(region), ''), 'unknown') as region_clean\nfrom ${ref(\"orders\")} where status = 'paid'\ngroup by customer_id, region -- same thing";
        let mut report =
            score_pipeline(&dup_project(reformatted), &UntangleConfig::default(), None);
        let mut opts = options(None, "2026-12-19");
        opts.suppressions = Some(&file);
        apply_noise_control(&mut report, &opts);
        assert!(report.findings.iter().all(|f| f.kind != "exact_duplicate"));
        assert_eq!(report.suppressions.as_ref().unwrap().applied, 1);
    }

    fn candidate(
        fingerprint: &str,
        nodes: usize,
        text: &str,
        sites: &[(&str, &str, usize)],
    ) -> (UntangleFinding, String) {
        let mut finding = UntangleFinding::new(
            "repeated_expression",
            1.0,
            vec!["m".to_string()],
            String::new(),
            fingerprint,
        );
        finding.fingerprint = fingerprint.to_string();
        finding.nodes = Some(nodes);
        finding.sites = sites
            .iter()
            .map(|(model, place, count)| FindingSite {
                model: (*model).to_string(),
                place: (*place).to_string(),
                count: *count,
            })
            .collect();
        (finding, text.to_string())
    }

    fn folded(candidates: Vec<(UntangleFinding, String)>) -> Vec<(String, usize)> {
        fold_subexpressions(candidates)
            .into_iter()
            .map(|(f, covered)| (f.fingerprint, covered))
            .collect()
    }

    const SITES: [(&str, &str, usize); 2] = [("a", "column 1", 1), ("b", "WHERE", 2)];

    #[test]
    fn folding_nothing_or_one_candidate_changes_nothing() {
        assert!(folded(Vec::new()).is_empty());
        let one = candidate("f1", 5, "x + 1", &SITES);
        assert_eq!(folded(vec![one]), vec![("f1".to_string(), 0)]);
        // A candidate with no sites at all still forms a group of its own.
        let bare = candidate("f2", 5, "x + 1", &[]);
        assert_eq!(folded(vec![bare]), vec![("f2".to_string(), 0)]);
    }

    #[test]
    fn a_smaller_expression_at_the_same_sites_folds_into_the_larger() {
        let out = folded(vec![
            candidate("small", 3, "y + 1", &SITES),
            candidate("big", 9, "f(y + 1) * 2", &SITES),
            candidate("mid", 5, "f(y + 1)", &SITES),
        ]);
        assert_eq!(out, vec![("big".to_string(), 2)]);
    }

    #[test]
    fn the_site_count_and_order_do_not_matter_but_the_site_set_does() {
        let reordered = [("b", "WHERE", 7), ("a", "column 1", 3)];
        let out = folded(vec![
            candidate("big", 9, "f(y + 1) * 2", &SITES),
            candidate("same", 3, "y + 1", &reordered),
            candidate("fewer", 3, "y + 1", &SITES[..1]),
            candidate(
                "more",
                3,
                "y + 1",
                &[("a", "column 1", 1), ("b", "WHERE", 1), ("c", "WHERE", 1)],
            ),
            candidate(
                "elsewhere",
                3,
                "y + 1",
                &[("a", "column 2", 1), ("b", "WHERE", 1)],
            ),
        ]);
        let names: Vec<_> = out.iter().map(|(f, c)| (f.as_str(), *c)).collect();
        assert_eq!(
            names,
            vec![("big", 1), ("elsewhere", 0), ("fewer", 0), ("more", 0)]
        );
    }

    #[test]
    fn an_equal_size_or_unrelated_text_is_not_folded() {
        let out = folded(vec![
            candidate("a", 5, "x + 1", &SITES),
            // Same size: a tie is never a container.
            candidate("b", 5, "x + 1", &SITES),
            // Smaller but not inside the kept text.
            candidate("c", 3, "z * 2", &SITES),
        ]);
        let names: Vec<_> = out.iter().map(|(f, c)| (f.as_str(), *c)).collect();
        assert_eq!(names, vec![("a", 0), ("b", 0), ("c", 0)]);
    }

    #[test]
    fn ties_are_ordered_by_fingerprint_and_the_first_container_wins() {
        let out = folded(vec![
            candidate("zz", 9, "g(y + 1)", &SITES),
            candidate("aa", 9, "f(y + 1)", &SITES),
            candidate("small", 3, "y + 1", &SITES),
        ]);
        // `aa` sorts first among the equal-sized, so it is kept first and absorbs the small one.
        assert_eq!(out, vec![("aa".to_string(), 1), ("zz".to_string(), 0)]);
    }

    /// The comparison of every kept finding in turn, with a set built per pair.
    fn naive(mut candidates: Vec<(UntangleFinding, String)>) -> Vec<(String, usize)> {
        candidates.sort_by(|a, b| {
            b.0.nodes
                .cmp(&a.0.nodes)
                .then_with(|| a.0.fingerprint.cmp(&b.0.fingerprint))
        });
        let mut kept: Vec<(UntangleFinding, String, usize)> = Vec::new();
        for (finding, text) in candidates {
            let places: BTreeSet<(&str, &str)> = finding
                .sites
                .iter()
                .map(|s| (s.model.as_str(), s.place.as_str()))
                .collect();
            let parent = kept.iter_mut().find(|(k, k_text, _)| {
                k.nodes > finding.nodes
                    && k_text.contains(text.as_str())
                    && k.sites
                        .iter()
                        .map(|s| (s.model.as_str(), s.place.as_str()))
                        .collect::<BTreeSet<_>>()
                        == places
            });
            match parent {
                Some((_, _, covered)) => *covered += 1,
                None => kept.push((finding, text, 0)),
            }
        }
        kept.into_iter()
            .map(|(f, _, c)| (f.fingerprint, c))
            .collect()
    }

    #[test]
    fn grouping_gives_the_same_answer_as_comparing_every_pair() {
        // A deterministic spread of candidates: nested texts, a few site sets, many ties.
        let site_sets: [Vec<(&str, &str, usize)>; 4] = [
            vec![("a", "column 1", 1), ("b", "WHERE", 1)],
            vec![("a", "column 1", 1)],
            vec![("a", "column 1", 2), ("b", "WHERE", 1), ("c", "JOIN ON", 1)],
            vec![],
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |m: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % m) as usize
        };
        for round in 0..20 {
            let mut candidates = Vec::new();
            for i in 0..60 {
                let depth = 1 + next(5);
                let mut text = format!("c{}", next(3));
                for _ in 0..depth {
                    text = format!("f{}({text})", next(3));
                }
                let sites = &site_sets[next(4)];
                candidates.push(candidate(
                    &format!("fp{round}_{i:02}"),
                    depth * 2 + 1,
                    &text,
                    sites,
                ));
            }
            assert_eq!(
                folded(candidates.clone()),
                naive(candidates),
                "round {round}"
            );
        }
    }
}
