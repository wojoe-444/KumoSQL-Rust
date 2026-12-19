//! Pipeline untangling metric and upstream usage rollup.
//!
//! This module scores a [`Pipeline`] along four orthogonal, deterministic dimensions so teams can
//! measure whether a refactor actually reduces maintenance surface instead of shifting complexity:
//!
//! 1. **Complexity**: per-model structural complexity from [`kumosql_sql::complexity`] raised to
//!    a superlinear exponent `alpha > 1` (preventing teams from gaming the metric by inlining
//!    several moderate models into one monolithic query), plus a fixed per-model cost, scaled by
//!    whether the model is hand-maintained or generated.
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

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use kumosql_pipeline::transforms::transform_summary;
use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_sql::ast::{BinaryOperator, Expr, Query, Select, SetExpr, TableFactor};
use kumosql_sql::parser::parse_query;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::duplicates::{duplicate_selects, near_duplicate_selects};
use crate::expression_search::{build_index, canonical_root};
use crate::sqlutil::select_sites;
use crate::view_candidates::{mine as mine_view_candidates, MAX_TABLES as VIEW_MAX_TABLES};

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
        let file = File::open(path)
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
                    return Err(UsageError(
                        "usage JSON object must contain a 'rows' or 'usage' array".to_string(),
                    ));
                }
            }
            _ => {
                return Err(UsageError(
                    "usage JSON must be an array of objects or an object with 'rows' or 'usage'"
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

fn is_generated(key: &str, model: &Model, config: &UntangleConfig) -> bool {
    if matches_model_set(&config.generated_models, key, model) {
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

fn is_subsumed_by_exact(models: &BTreeSet<String>, exact_groups: &[BTreeSet<String>]) -> bool {
    exact_groups.iter().any(|g| models.is_subset(g))
}

// ------------------------------------------------------------------ expression & filter helpers

fn is_trivial_comparison(text: &str) -> bool {
    let wrapped = format!("SELECT 1 WHERE {text}");
    let Ok(query) = parse_query(&wrapped) else {
        return false;
    };
    let SetExpr::Select(sel) = &query.body else {
        return false;
    };
    let Some(expr) = &sel.where_clause else {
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

    fn ancestors_inclusive(&self, start: &str) -> BTreeSet<String> {
        let mut visited = BTreeSet::new();
        visited.insert(start.to_string());
        let mut queue = VecDeque::new();
        queue.push_back(start.to_string());
        while let Some(curr) = queue.pop_front() {
            if let Some(parents) = self.upstream.get(&curr) {
                for p in parents {
                    if visited.insert(p.clone()) {
                        queue.push_back(p.clone());
                    }
                }
            }
        }
        visited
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

fn branch_filters(
    pipeline: &Pipeline,
    path_nodes: &BTreeSet<String>,
    aliases_by_model: &BTreeMap<String, BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for node in path_nodes {
        let Some(model) = pipeline.models.get(node) else {
            continue;
        };
        if !is_query_model(model) {
            continue;
        }
        let filters = pipeline.model_filters(node)?;
        let empty_aliases = BTreeSet::new();
        let model_aliases = aliases_by_model.get(node).unwrap_or(&empty_aliases);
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
    }
    Some(out)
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

    let mut generated_map: BTreeMap<String, bool> = BTreeMap::new();
    let mut endpoint_map: BTreeMap<String, bool> = BTreeMap::new();
    for key in &scored_keys {
        let model = &pipeline.models[key];
        generated_map.insert(key.clone(), is_generated(key, model, config));
        endpoint_map.insert(key.clone(), is_explicit_endpoint(key, model, config));
    }

    let depths = compute_dag_depths(pipeline);
    let mut unknown = Vec::new();
    let mut findings = Vec::new();

    // -------------------------------------------------------------- 1. complexity
    let mut complexity_by_model: BTreeMap<String, (f64, bool, f64)> = BTreeMap::new();
    let mut complexity_total = 0.0;
    for key in &scored_keys {
        let model = &pipeline.models[key];
        let (raw, estimated) = if model.sql.trim().is_empty() {
            unknown.push(UntangleUnknown {
                model: key.clone(),
                code: "empty_sql".to_string(),
                reason: "model has empty SQL; complexity set to 0".to_string(),
            });
            (0.0, true)
        } else {
            match kumosql_sql::complexity(&model.sql) {
                Ok(c) => (round4(c.score), false),
                Err(_) => {
                    unknown.push(UntangleUnknown {
                        model: key.clone(),
                        code: "unparsed_complexity".to_string(),
                        reason: "query could not be parsed for structural complexity; using length estimate"
                            .to_string(),
                    });
                    (
                        round4((model.sql.chars().count() as f64 / 80.0).max(1.0)),
                        true,
                    )
                }
            }
        };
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

    for group in duplicate_selects(pipeline, EXACT_DUP_MIN_NODES) {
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
        exact_group_models.push(models.clone());
        if extra <= 0.0 {
            continue;
        }
        let size_factor = 1.0 + (group.node_count as f64 / 20.0).min(3.0);
        let penalty = round4(weights.duplication_weight * extra * size_factor);
        dup_breakdown.exact_duplicates += penalty;
        findings.push(UntangleFinding {
            kind: "exact_duplicate".to_string(),
            penalty,
            models: models.into_iter().collect(),
            detail: format!("exact duplicate SELECT ({} AST nodes)", group.node_count),
        });
    }
    dup_breakdown.exact_duplicates = round4(dup_breakdown.exact_duplicates);

    for cluster in near_duplicate_selects(pipeline, NEAR_DUP_MIN_NODES, NEAR_DUP_THRESHOLD) {
        let models: BTreeSet<String> = cluster
            .variants
            .iter()
            .flat_map(|v| v.occurrences.iter().map(|(m, _)| m.clone()))
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models) {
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
        findings.push(UntangleFinding {
            kind: "near_duplicate".to_string(),
            penalty,
            models: models.into_iter().collect(),
            detail: format!(
                "near-duplicate cluster ({}, min similarity {:.3})",
                cluster.kind, min_sim
            ),
        });
    }
    dup_breakdown.near_duplicates = round4(dup_breakdown.near_duplicates);

    let expr_index = build_index(pipeline, None);
    let mut ladder_exact_hashes: BTreeSet<String> = BTreeSet::new();
    let mut ladders_by_sig: BTreeMap<String, (BTreeSet<String>, usize)> = BTreeMap::new();
    for occ in &expr_index.ladders {
        ladder_exact_hashes.insert(occ.exact.clone());
        if !scored_set.contains(&occ.model) {
            continue;
        }
        if let Some(ladder) = &occ.ladder {
            let entry = ladders_by_sig
                .entry(ladder.signature.clone())
                .or_insert_with(|| (BTreeSet::new(), ladder.branches.len()));
            entry.0.insert(occ.model.clone());
        }
    }
    for (sig, (models, branches)) in ladders_by_sig {
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models) {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        if extra <= 0.0 {
            continue;
        }
        let branch_factor = 1.0 + (branches as f64 * 0.1).min(2.0);
        let penalty = round4(weights.duplication_weight * 0.6 * extra * branch_factor);
        dup_breakdown.repeated_case_ladders += penalty;
        findings.push(UntangleFinding {
            kind: "repeated_case_ladder".to_string(),
            penalty,
            models: models.into_iter().collect(),
            detail: format!("repeated CASE/crosswalk ladder (sig {sig}, {branches} branches)"),
        });
    }
    dup_breakdown.repeated_case_ladders = round4(dup_breakdown.repeated_case_ladders);

    for (hash, occs) in &expr_index.exact {
        if ladder_exact_hashes.contains(hash) {
            continue;
        }
        let models: BTreeSet<String> = occs
            .iter()
            .map(|o| o.model.clone())
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models) {
            continue;
        }
        let Some(text) = occs.iter().find_map(|o| o.text.as_deref()) else {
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
        dup_breakdown.repeated_expressions += penalty;
        findings.push(UntangleFinding {
            kind: "repeated_expression".to_string(),
            penalty,
            models: models.into_iter().collect(),
            detail: format!("repeated non-trivial expression (hash {hash})"),
        });
    }
    dup_breakdown.repeated_expressions = round4(dup_breakdown.repeated_expressions);

    let view_queries: BTreeMap<String, String> = scored_keys
        .iter()
        .filter_map(|k| {
            let sql = pipeline.models[k].sql.trim();
            if sql.is_empty() {
                None
            } else {
                Some((k.clone(), sql.to_string()))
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
    for candidate in mine_view_candidates(&view_queries, &view_schema, 2, VIEW_MAX_TABLES) {
        let size = candidate.size();
        let models: BTreeSet<String> = candidate
            .queries
            .into_iter()
            .filter(|m| scored_set.contains(m))
            .collect();
        if models.len() < 2 || is_subsumed_by_exact(&models, &exact_group_models) {
            continue;
        }
        let extra = duplicate_extra_weight(&models, &generated_map, weights);
        if extra <= 0.0 {
            continue;
        }
        let penalty = round4(weights.duplication_weight * 0.5 * extra * (size - 1) as f64);
        dup_breakdown.shared_join_shapes += penalty;
        findings.push(UntangleFinding {
            kind: "shared_join_shape".to_string(),
            penalty,
            models: models.into_iter().collect(),
            detail: format!("shared {size}-table join shape"),
        });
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
            findings.push(UntangleFinding {
                kind: "wrapper_model".to_string(),
                penalty,
                models: vec![table.table.clone()],
                detail: format!(
                    "pure reshape/pass-through model ({} columns, {} inputs)",
                    table.columns.len(),
                    input_count
                ),
            });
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
                findings.push(UntangleFinding {
                    kind: "report_chain".to_string(),
                    penalty,
                    models: vec![parent.clone(), key.clone()],
                    detail: format!("report-like model '{key}' reads report-like model '{parent}'"),
                });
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
            findings.push(UntangleFinding {
                kind: "excess_depth".to_string(),
                penalty,
                models: vec![key.clone()],
                detail: format!(
                    "DAG depth {depth} exceeds threshold {}",
                    weights.depth_threshold
                ),
            });
        }
    }
    tangle_breakdown.excess_depth = round4(tangle_breakdown.excess_depth);

    // 4c. Diamond re-joins with drifted filters.
    let read_graph = ReadGraph::build(pipeline);
    let parsed_queries = pipeline.parsed_queries();
    let aliases_by_model: BTreeMap<String, BTreeSet<String>> = parsed_queries
        .iter()
        .map(|(k, q)| (k.clone(), query_source_aliases(q)))
        .collect();
    let mut anc_cache: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut desc_cache: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reported_diamonds: BTreeSet<(String, String)> = BTreeSet::new();

    for key in &scored_keys {
        let Some(direct_parents_set) = read_graph.upstream.get(key) else {
            continue;
        };
        if direct_parents_set.len() < 2 {
            continue;
        }
        let direct_parents: Vec<&String> = direct_parents_set.iter().collect();
        for p in &direct_parents {
            anc_cache
                .entry((*p).clone())
                .or_insert_with(|| read_graph.ancestors_inclusive(p));
        }

        for i in 0..direct_parents.len() {
            for j in (i + 1)..direct_parents.len() {
                let u1 = direct_parents[i];
                let u2 = direct_parents[j];
                let a1 = &anc_cache[u1];
                let a2 = &anc_cache[u2];
                let common: BTreeSet<String> = a1.intersection(a2).cloned().collect();
                if common.is_empty() {
                    continue;
                }
                for c in &common {
                    desc_cache
                        .entry(c.clone())
                        .or_insert_with(|| read_graph.descendants_exclusive(c));
                }
                // Keep only lowest common ancestors among `common`.
                let lcas: Vec<String> = common
                    .iter()
                    .filter(|cand| {
                        let desc = &desc_cache[*cand];
                        !common
                            .iter()
                            .any(|other| other != *cand && desc.contains(other))
                    })
                    .cloned()
                    .collect();

                for ancestor in lcas {
                    if reported_diamonds.contains(&(key.clone(), ancestor.clone())) {
                        continue;
                    }
                    let desc = &desc_cache[&ancestor];
                    let path1: BTreeSet<String> = desc.intersection(a1).cloned().collect();
                    let path2: BTreeSet<String> = desc.intersection(a2).cloned().collect();
                    let (Some(f1), Some(f2)) = (
                        branch_filters(pipeline, &path1, &aliases_by_model),
                        branch_filters(pipeline, &path2, &aliases_by_model),
                    ) else {
                        continue;
                    };
                    if f1 != f2 {
                        reported_diamonds.insert((key.clone(), ancestor.clone()));
                        let mult = role_multiplier(generated_map[key], weights);
                        let penalty = round4(weights.diamond_drift_weight * mult);
                        tangle_breakdown.diamond_drift += penalty;
                        let mut diamond_models = BTreeSet::new();
                        diamond_models.insert(ancestor.clone());
                        diamond_models.insert(u1.clone());
                        diamond_models.insert(u2.clone());
                        diamond_models.insert(key.clone());
                        let f1_desc = if f1.is_empty() {
                            "<unfiltered>".to_string()
                        } else {
                            f1.iter().cloned().collect::<Vec<_>>().join(" AND ")
                        };
                        let f2_desc = if f2.is_empty() {
                            "<unfiltered>".to_string()
                        } else {
                            f2.iter().cloned().collect::<Vec<_>>().join(" AND ")
                        };
                        findings.push(UntangleFinding {
                            kind: "diamond_drift".to_string(),
                            penalty,
                            models: diamond_models.into_iter().collect(),
                            detail: format!(
                                "diamond from '{ancestor}' into '{key}' via '{u1}' ({f1_desc}) and '{u2}' ({f2_desc})"
                            ),
                        });
                    }
                }
            }
        }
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
                findings.push(UntangleFinding {
                    kind: "orphan_model".to_string(),
                    penalty,
                    models: vec![key.clone()],
                    detail: format!("model '{key}' has zero direct and rolled-up usage"),
                });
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

    findings.sort_by(|a, b| {
        b.penalty
            .total_cmp(&a.penalty)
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
    let total_score = round4(
        components.complexity
            + components.duplication
            + components.wrappers
            + components.dag_tangle,
    );

    UntangleReport {
        total_score,
        components,
        weights: weights.clone(),
        models,
        findings,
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
}
