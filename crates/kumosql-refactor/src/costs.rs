//! Attribute measured job cost to pipeline graph nodes and edges.
//!
//! Use [`attribute_costs_sql`] or [`build_cost_sql`] with named SQL queries and [`ObservedJob`]s.
//! [`parse_jobs`] reads JSON or JSON lines in memory and [`parse_jobs_csv`] reads CSV text.
//! Nothing here touches the network.
//!
//! Measured and estimated cost are separate: a [`Cost`] has a [`CostSource`] and refuses to be added
//! to a cost of the other source, so planner bytes never leak into measured totals. A job whose
//! billed bytes are missing or unreadable is *unmeasured*: it is left out of every total and counted
//! under `excluded.unmeasured`; a missing measurement is never read as zero.
//!
//! Attribution assigns a job's whole cost to exactly one place and records the method; a job's cost
//! is never split across the tables it read. Whatever cannot be assigned goes to an explicit
//! `unattributed` bucket with a reason code, so `attributed + unattributed == total` exactly.
//!
//! A query with no destination that reads several graph nodes lands on the outermost node it read
//! (the one not upstream of another one it read): a read of a view lands on the view, not on its
//! base tables. With several outermost nodes it is unattributed as `multiple_readers`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kumosql_pipeline::graph::reference_label;
use kumosql_pipeline::Pipeline;
use serde_json::{json, Map, Value};

use crate::util::{iso_z_micros, parse_iso, present, round_to};

pub const TIB: u64 = 1 << 40;

/// Reason codes of the unattributed bucket.
pub const REASONS: &[(&str, &str)] = &[
    (
        "temporary_destination",
        "The job wrote to a temporary or anonymous table.",
    ),
    (
        "unmatched_destination",
        "The destination table is not a node in the graph.",
    ),
    (
        "ambiguous_destination",
        "The destination matches more than one graph node.",
    ),
    (
        "no_matching_references",
        "The job read no table that is a node in the graph.",
    ),
    (
        "multiple_readers",
        "The job read several unrelated graph nodes and its cost cannot be split.",
    ),
    (
        "script_without_children",
        "A script job whose child jobs are not in the input.",
    ),
    (
        "no_tables",
        "The job records neither a destination nor referenced tables.",
    ),
];

pub const INVOICE_EXCLUSIONS: &str = "This is billed bytes from the supplied job history times the caller's rate. An invoice also covers things this does not: BI Engine and reservation (slot capacity) charges, storage, streaming and other services, discounts, credits and taxes, and jobs outside the supplied history or window. Jobs without measured bytes billed are left out.";

/// Job label keys that may carry a target table, in priority order.
pub const DEFAULT_LABEL_KEYS: &[&str] = &["target", "action_target"];

/// Where a cost figure comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum CostSource {
    #[default]
    Measured,
    Estimated,
}

impl CostSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CostSource::Measured => "measured",
            CostSource::Estimated => "estimated",
        }
    }
}

/// Summed cost of a set of jobs. Integers only, so sums are exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cost {
    pub source: CostSource,
    pub bytes_billed: u64,
    pub bytes_processed: u64,
    pub slot_ms: u64,
    pub job_count: u64,
}

impl Cost {
    /// A planner (dry run) figure: only bytes processed exist for it.
    pub fn estimated(bytes_processed: u64) -> Cost {
        Cost {
            source: CostSource::Estimated,
            bytes_billed: 0,
            bytes_processed,
            slot_ms: 0,
            job_count: 1,
        }
    }

    /// The sum, refused across sources.
    pub fn try_add(self, other: Cost) -> Result<Cost, String> {
        if self.source != other.source {
            return Err(format!(
                "cannot combine {} cost with {} cost",
                self.source.as_str(),
                other.source.as_str()
            ));
        }
        Ok(Cost {
            source: self.source,
            bytes_billed: self.bytes_billed + other.bytes_billed,
            bytes_processed: self.bytes_processed + other.bytes_processed,
            slot_ms: self.slot_ms + other.slot_ms,
            job_count: self.job_count + other.job_count,
        })
    }

    fn plus(self, other: Cost) -> Cost {
        // every cost in an attribution is measured; a mix is a programming error
        self.try_add(other).unwrap_or(self)
    }

    pub fn to_json(&self) -> Value {
        json!({"source": self.source.as_str(), "bytes_billed": self.bytes_billed,
               "bytes_processed": self.bytes_processed, "slot_ms": self.slot_ms, "jobs": self.job_count})
    }
}

/// One executed job with the fields that were measured for it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ObservedJob {
    pub job_id: String,
    /// ISO-8601 UTC (`...Z`).
    pub creation_time: Option<String>,
    pub project: String,
    pub location: String,
    pub user_email: String,
    pub statement_type: String,
    pub destination_table: Option<Value>,
    pub referenced_tables: Vec<Value>,
    pub total_bytes_processed: Option<u64>,
    pub total_bytes_billed: Option<u64>,
    pub total_slot_ms: Option<u64>,
    pub cache_hit: bool,
    pub dry_run: bool,
    pub labels: BTreeMap<String, String>,
    pub query: String,
    pub error_result: Option<Value>,
    pub parent_job_id: String,
}

fn parse_json_or(text: &str, fallback: Value) -> Value {
    serde_json::from_str(text).unwrap_or(fallback)
}

/// A whole, non-negative number read exactly, or `None` when absent or unreadable ("not measured").
pub fn whole(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Bool(_) | Value::Null => None,
        Value::Number(n) => n.as_u64().or_else(|| {
            let f = n.as_f64()?;
            (f >= 0.0 && f.fract() == 0.0 && f < 1.8e19).then_some(f as u64)
        }),
        Value::String(text) => whole_text(text.trim()),
        _ => None,
    }
}

fn whole_text(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    if let Ok(n) = text.parse::<u64>() {
        return Some(n);
    }
    if text.starts_with('-') {
        return None;
    }
    if text.contains(['e', 'E']) {
        let f: f64 = text.parse().ok()?;
        return (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < 1.8e19).then_some(f as u64);
    }
    let (int, frac) = text.split_once('.')?;
    if !frac.chars().all(|c| c == '0') {
        return None;
    }
    let int = int.trim_start_matches('+');
    if int.is_empty() {
        return Some(0);
    }
    int.parse().ok()
}

fn boolean(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim().to_lowercase().as_str(), "1" | "true" | "yes"),
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    }
}

/// An ISO time (or epoch seconds or milliseconds) as UTC `...Z`.
pub fn normalize_time(value: Option<&Value>) -> Option<String> {
    let value = present(value)?;
    let epoch = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => {
            s.parse().ok()
        }
        _ => None,
    };
    if let Some(number) = epoch {
        let seconds = if number > 1e11 {
            number / 1000.0
        } else {
            number
        };
        let whole = seconds.floor();
        let nanos = ((seconds - whole) * 1e9).round() as u32;
        let time = chrono::DateTime::from_timestamp(whole as i64, nanos.min(999_999_999))?;
        return Some(iso_z_micros(&time));
    }
    let text = value.as_str()?;
    parse_iso(text).map(|t| iso_z_micros(&t))
}

/// `record` with a nested BigQuery Job resource (`jobReference`, `configuration`, `statistics`,
/// `status`) flattened to export names. Names already present at the top level win.
pub fn flatten_job_resource(record: &Map<String, Value>) -> Map<String, Value> {
    let section = |source: Option<&Value>, name: &str| -> Map<String, Value> {
        source
            .and_then(|s| s.get(name))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let top = Value::Object(record.clone());
    let reference = section(Some(&top), "jobReference");
    let configuration = section(Some(&top), "configuration");
    let statistics = section(Some(&top), "statistics");
    let status = section(Some(&top), "status");
    if reference.is_empty()
        && configuration.is_empty()
        && statistics.is_empty()
        && status.is_empty()
    {
        return record.clone();
    }
    let config_value = Value::Object(configuration.clone());
    let stats_value = Value::Object(statistics.clone());
    let query_config = section(Some(&config_value), "query");
    let query_stats = section(Some(&stats_value), "query");
    let first = |candidates: &[Option<&Value>]| -> Option<Value> {
        candidates.iter().find_map(|c| present(*c).cloned())
    };
    let nested: Vec<(&str, Option<Value>)> = vec![
        ("job_id", reference.get("jobId").cloned()),
        ("project_id", reference.get("projectId").cloned()),
        ("location", reference.get("location").cloned()),
        ("query", query_config.get("query").cloned()),
        (
            "destination_table",
            query_config.get("destinationTable").cloned(),
        ),
        ("dry_run", configuration.get("dryRun").cloned()),
        ("labels", configuration.get("labels").cloned()),
        ("statement_type", query_stats.get("statementType").cloned()),
        (
            "referenced_tables",
            first(&[
                query_stats.get("referencedTables"),
                query_config.get("referencedTables"),
            ]),
        ),
        (
            "total_bytes_billed",
            query_stats.get("totalBytesBilled").cloned(),
        ),
        (
            "total_bytes_processed",
            first(&[
                query_stats.get("totalBytesProcessed"),
                statistics.get("totalBytesProcessed"),
            ]),
        ),
        (
            "total_slot_ms",
            first(&[
                statistics.get("totalSlotMs"),
                query_stats.get("totalSlotMs"),
            ]),
        ),
        ("cache_hit", query_stats.get("cacheHit").cloned()),
        ("creation_time", statistics.get("creationTime").cloned()),
        ("parent_job_id", statistics.get("parentJobId").cloned()),
        ("error_result", status.get("errorResult").cloned()),
    ];
    let mut flat = record.clone();
    for (name, value) in nested {
        if let Some(value) = present(value.as_ref()) {
            if present(flat.get(name)).is_none() {
                flat.insert(name.to_string(), value.clone());
            }
        }
    }
    flat
}

fn text_of(value: Option<&Value>) -> String {
    match present(value) {
        Some(Value::String(s)) => s.clone(),
        Some(other) => crate::util::py_str(other),
        None => String::new(),
    }
}

impl ObservedJob {
    /// A measured read of one table. Only billed bytes are known.
    pub fn read(table: impl Into<String>, bytes_billed: u64) -> Self {
        Self {
            referenced_tables: vec![Value::String(table.into())],
            total_bytes_billed: Some(bytes_billed),
            ..Self::default()
        }
    }

    /// A measured write to a model or source. Only billed bytes are known.
    pub fn write(table: impl Into<String>, bytes_billed: u64) -> Self {
        Self {
            destination_table: Some(Value::String(table.into())),
            total_bytes_billed: Some(bytes_billed),
            ..Self::default()
        }
    }

    /// From a job-history export row or an API job resource. Measured fields that are absent or
    /// unreadable stay `None`: the job is unmeasured, not free.
    pub fn from_record(record: &Value) -> ObservedJob {
        let flat = record
            .as_object()
            .map(flatten_job_resource)
            .unwrap_or_default();
        let pick = |names: &[&str]| names.iter().find_map(|n| present(flat.get(*n)).cloned());
        let refs = match pick(&["referenced_tables"]) {
            None => Vec::new(),
            Some(Value::String(s)) => match parse_json_or(&s, Value::String(s.clone())) {
                Value::Array(items) => items,
                other => vec![other],
            },
            Some(Value::Array(items)) => items,
            Some(other) => vec![other],
        };
        let labels = match pick(&["labels"]) {
            Some(Value::String(s)) => parse_json_or(&s, json!({})),
            Some(other) => other,
            None => json!({}),
        };
        let labels: BTreeMap<String, String> = match labels {
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_object)
                .map(|item| (text_of(item.get("key")), text_of(item.get("value"))))
                .collect(),
            Value::Object(map) => map
                .iter()
                .map(|(k, v)| (k.clone(), text_of(Some(v))))
                .collect(),
            _ => BTreeMap::new(),
        };
        let destination = match pick(&["destination_table"]) {
            Some(Value::String(s)) if s.starts_with('{') => {
                Some(parse_json_or(&s, Value::String(s.clone())))
            }
            other => other,
        };
        ObservedJob {
            job_id: text_of(pick(&["job_id", "jobId"]).as_ref()),
            creation_time: normalize_time(pick(&["creation_time", "creationTime"]).as_ref()),
            project: text_of(pick(&["project_id", "project"]).as_ref()),
            location: text_of(pick(&["location"]).as_ref()),
            user_email: text_of(pick(&["user_email"]).as_ref()),
            statement_type: text_of(pick(&["statement_type"]).as_ref()).to_uppercase(),
            destination_table: destination,
            referenced_tables: refs,
            total_bytes_processed: whole(pick(&["total_bytes_processed"]).as_ref()),
            total_bytes_billed: whole(pick(&["total_bytes_billed"]).as_ref()),
            total_slot_ms: whole(pick(&["total_slot_ms"]).as_ref()),
            cache_hit: boolean(pick(&["cache_hit"]).as_ref()),
            dry_run: boolean(pick(&["dry_run", "dryRun"]).as_ref()),
            labels,
            query: text_of(pick(&["query"]).as_ref()),
            error_result: pick(&["error_result", "errorResult"]),
            parent_job_id: text_of(pick(&["parent_job_id"]).as_ref()),
        }
    }

    /// Cache hits and dry runs bill nothing, so they add no cost.
    pub fn counted(&self) -> bool {
        !(self.cache_hit || self.dry_run)
    }

    /// Billed bytes, the basis of every cost figure, were recorded.
    pub fn measured(&self) -> bool {
        self.total_bytes_billed.is_some()
    }

    /// Names of the measured fields this job does not carry.
    pub fn missing_measurements(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.total_bytes_billed.is_none() {
            out.push("total_bytes_billed");
        }
        if self.total_bytes_processed.is_none() {
            out.push("total_bytes_processed");
        }
        if self.total_slot_ms.is_none() {
            out.push("total_slot_ms");
        }
        out
    }

    /// The job's measured cost; an unmeasured job is an error (never zero).
    pub fn cost(&self) -> Result<Cost, String> {
        if !self.counted() {
            return Ok(Cost::default());
        }
        let billed = self.total_bytes_billed.ok_or_else(|| {
            format!(
                "job '{}' has no measured bytes billed; it is unmeasured, not free",
                self.job_id
            )
        })?;
        Ok(Cost {
            source: CostSource::Measured,
            bytes_billed: billed,
            bytes_processed: self.total_bytes_processed.unwrap_or(0),
            slot_ms: self.total_slot_ms.unwrap_or(0),
            job_count: 1,
        })
    }
}

/// The raw rows of an exported job history: a JSON array, JSON lines, or CSV (fields as exported).
pub fn read_job_records(path: &Path) -> Result<Vec<Value>, String> {
    let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| e.to_string())?;
    let is_csv = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv"));
    if is_csv {
        parse_csv_records(&text)
    } else {
        parse_records_text(&text)
    }
}

fn parse_csv_records(text: &str) -> Result<Vec<Value>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    let headers = reader.headers().map_err(|e| e.to_string())?.clone();
    let mut out = Vec::new();
    for row in reader.records() {
        let row = row.map_err(|e| e.to_string())?;
        let map: Map<String, Value> = headers
            .iter()
            .zip(row.iter())
            .map(|(h, v)| (h.to_string(), json!(v)))
            .collect();
        out.push(Value::Object(map));
    }
    Ok(out)
}

/// Rows from JSON array or JSON-lines text.
pub fn parse_records_text(text: &str) -> Result<Vec<Value>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let stripped = text.trim();
    if stripped.starts_with('[') {
        return match serde_json::from_str::<Value>(stripped).map_err(|e| e.to_string())? {
            Value::Array(items) => Ok(items),
            _ => Err("expected a JSON array".into()),
        };
    }
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| e.to_string()))
        .collect()
}

/// Convert in-memory export rows or BigQuery job resources into observations.
pub fn jobs_from_records(records: &[Value]) -> Vec<ObservedJob> {
    records.iter().map(ObservedJob::from_record).collect()
}

/// Parse a JSON array or JSON lines containing job records, entirely in memory.
pub fn parse_jobs(text: &str) -> Result<Vec<ObservedJob>, String> {
    Ok(jobs_from_records(&parse_records_text(text)?))
}

/// Parse CSV job records with a header row, entirely in memory.
pub fn parse_jobs_csv(text: &str) -> Result<Vec<ObservedJob>, String> {
    Ok(jobs_from_records(&parse_csv_records(text)?))
}

/// Load an exported job history: a JSON array, JSON lines, or CSV file.
pub fn load_jobs(path: &Path) -> Result<Vec<ObservedJob>, String> {
    Ok(jobs_from_records(&read_job_records(path)?))
}

/// Where one job's cost went, and how that was decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub job_id: String,
    pub node: Option<String>,
    pub method: String,
    pub reason: Option<String>,
}

/// The result of [`attribute_costs`].
#[derive(Debug, Clone, PartialEq)]
pub struct CostAttribution {
    pub total: Cost,
    pub nodes: BTreeMap<String, Cost>,
    pub node_methods: BTreeMap<String, BTreeMap<String, u64>>,
    pub unattributed: Cost,
    pub reasons: BTreeMap<String, Cost>,
    pub edges: BTreeMap<(String, String), (u64, bool)>,
    pub attributions: Vec<Attribution>,
    pub skipped: BTreeMap<String, u64>,
    pub window: (Option<String>, Option<String>),
    pub missing_fields: BTreeMap<String, u64>,
}

impl CostAttribution {
    pub fn attributed(&self) -> Cost {
        self.nodes.values().fold(Cost::default(), |a, b| a.plus(*b))
    }
}

/// Every node upstream of `key`.
pub fn ancestors(upstream: &BTreeMap<String, BTreeSet<String>>, key: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<String> = upstream.get(key).into_iter().flatten().cloned().collect();
    while let Some(node) = stack.pop() {
        if seen.insert(node.clone()) {
            stack.extend(upstream.get(&node).into_iter().flatten().cloned());
        }
    }
    seen
}

/// Whether a reference names a temporary or anonymous table (a dataset starting with `_`).
pub fn is_temporary(reference: &Value) -> bool {
    let Some(label) = reference_label(reference) else {
        return false;
    };
    let identity = kumosql_core::normalize_table_reference(&label, None, None);
    identity
        .dataset
        .as_deref()
        .is_some_and(|d| d.starts_with('_'))
}

/// How a job-history reference resolves to a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Matched(String),
    Ambiguous,
    Unmatched,
}

/// Resolve an observed reference exactly (no defaults, no suffix matching).
pub fn resolve_observed(pipeline: &Pipeline, reference: &Value) -> Resolution {
    let Some(label) = reference_label(reference) else {
        return Resolution::Unmatched;
    };
    match pipeline.resolve_observed(&label) {
        Some(key) => Resolution::Matched(key),
        None if pipeline.is_ambiguous(&label) => Resolution::Ambiguous,
        None => Resolution::Unmatched,
    }
}

/// The outermost of `refs`: those not upstream of another one.
pub fn outermost(upstream: &BTreeMap<String, BTreeSet<String>>, refs: &[String]) -> Vec<String> {
    let lineage: BTreeMap<&String, BTreeSet<String>> =
        refs.iter().map(|r| (r, ancestors(upstream, r))).collect();
    refs.iter()
        .filter(|n| {
            !refs
                .iter()
                .any(|other| other != *n && lineage[other].contains(*n))
        })
        .cloned()
        .collect()
}

/// Attribute jobs to inline `(name, sql)` models using the default labels and observed window.
///
/// ```
/// use kumosql_refactor::costs::{attribute_costs_sql, ObservedJob};
///
/// let jobs = [ObservedJob::write("daily", 80), ObservedJob::read("daily", 20)];
/// let costs = attribute_costs_sql([("daily", "SELECT 1 AS id")], &jobs);
/// assert_eq!(costs.nodes["daily"].bytes_billed, 100);
/// ```
pub fn attribute_costs_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    jobs: &[ObservedJob],
) -> CostAttribution {
    attribute_costs(
        &Pipeline::from_queries(models, None),
        jobs,
        DEFAULT_LABEL_KEYS,
        None,
    )
}

/// Like [`attribute_costs_sql`] for a query or script. A single unnamed query is called `query`.
pub fn attribute_costs_script(sql: &str, jobs: &[ObservedJob]) -> CostAttribution {
    attribute_costs(&Pipeline::from_sql(sql), jobs, DEFAULT_LABEL_KEYS, None)
}

/// Like [`attribute_costs_sql`] for `(name, sqlx)` definitions. SQLX config can override the name.
pub fn attribute_costs_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    jobs: &[ObservedJob],
) -> kumosql_pipeline::Result<CostAttribution> {
    Ok(attribute_costs(
        &inline_sqlx(models)?,
        jobs,
        DEFAULT_LABEL_KEYS,
        None,
    ))
}

// Give the in-memory loader a stem for each action so it can resolve config and ref() together.
pub(crate) fn inline_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
) -> kumosql_pipeline::Result<Pipeline> {
    use kumosql_pipeline::{load_from_files, PipelineError, ASSET_FAILURE_CODES};

    let mut files = BTreeMap::new();
    for (name, sqlx) in models {
        let name = name.as_ref();
        if name.is_empty() || name.contains(['/', '\\']) {
            return Err(PipelineError::Invalid("expected a SQLX action name".into()));
        }
        if files.insert(format!("{name}.sqlx"), sqlx.into()).is_some() {
            return Err(PipelineError::Invalid("duplicate SQLX action name".into()));
        }
    }
    let pipeline = load_from_files(&files, None)?;
    // The report cannot expose loader diagnostics. Refuse incomplete definitions
    // instead of charging a fallback target or silently dropping a model.
    if let Some(problem) = pipeline.diagnostics.iter().find(|d| {
        ASSET_FAILURE_CODES.contains(&d.code.as_str())
            || matches!(d.code.as_str(), "config_unreadable" | "invalid_config")
    }) {
        return Err(PipelineError::Load(format!(
            "inline SQLX: {}",
            problem.code
        )));
    }
    Ok(pipeline)
}

/// Join job cost to graph nodes and record exercised edges.
pub fn attribute_costs(
    pipeline: &Pipeline,
    jobs: &[ObservedJob],
    label_keys: &[&str],
    window: Option<(Option<String>, Option<String>)>,
) -> CostAttribution {
    let parents: BTreeSet<&String> = jobs
        .iter()
        .filter(|j| !j.parent_job_id.is_empty())
        .map(|j| &j.parent_job_id)
        .collect();
    let upstream = pipeline.upstream();
    let mut skipped: BTreeMap<String, u64> = BTreeMap::new();
    let mut missing: BTreeMap<String, u64> = BTreeMap::new();
    let mut nodes: BTreeMap<String, Cost> = BTreeMap::new();
    let mut methods: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut reasons: BTreeMap<String, Cost> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String), (u64, bool)> = BTreeMap::new();
    let mut attributions = Vec::new();
    let mut total = Cost::default();
    let mut unattributed = Cost::default();
    let mut times: Vec<String> = Vec::new();

    for job in jobs {
        if let Some(t) = &job.creation_time {
            times.push(t.clone());
        }
        if !job.counted() {
            *skipped
                .entry(
                    if job.cache_hit {
                        "cache_hit"
                    } else {
                        "dry_run"
                    }
                    .into(),
                )
                .or_default() += 1;
            continue;
        }
        if !job.job_id.is_empty() && parents.contains(&job.job_id) {
            // the children carry the cost; counting the parent too would double it
            *skipped.entry("script_parent".into()).or_default() += 1;
            continue;
        }
        let Ok(cost) = job.cost() else {
            *skipped.entry("unmeasured".into()).or_default() += 1;
            attributions.push(Attribution {
                job_id: job.job_id.clone(),
                node: None,
                method: "unmeasured".into(),
                reason: Some("no_measured_cost".into()),
            });
            continue;
        };
        for name in job.missing_measurements() {
            *missing.entry(name.into()).or_default() += 1;
        }
        total = total.plus(cost);
        let matched: Vec<String> = job
            .referenced_tables
            .iter()
            .filter_map(|r| match resolve_observed(pipeline, r) {
                Resolution::Matched(k) => Some(k),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut node: Option<String> = None;
        let mut method = String::new();
        let mut reason: Option<&str> = None;
        if let Some(destination) = &job.destination_table {
            match resolve_observed(pipeline, destination) {
                Resolution::Matched(key) => {
                    for parent in &matched {
                        if *parent == key {
                            continue;
                        }
                        let declared = upstream.get(&key).is_some_and(|u| u.contains(parent));
                        let edge = edges
                            .entry((parent.clone(), key.clone()))
                            .or_insert((0, declared));
                        edge.0 += 1;
                    }
                    node = Some(key);
                    method = "destination_table".into();
                }
                _ if is_temporary(destination) => reason = Some("temporary_destination"),
                Resolution::Ambiguous => reason = Some("ambiguous_destination"),
                Resolution::Unmatched => reason = Some("unmatched_destination"),
            }
        }
        if node.is_none() {
            for key in label_keys {
                if let Some(value) = job.labels.get(*key).filter(|v| !v.is_empty()) {
                    if let Resolution::Matched(found) = resolve_observed(pipeline, &json!(value)) {
                        node = Some(found);
                        method = "label".into();
                        reason = None;
                        break;
                    }
                }
            }
        }
        if node.is_none() && job.destination_table.is_none() {
            let outer = outermost(upstream, &matched);
            if outer.len() == 1 {
                node = Some(outer[0].clone());
                method = "reader".into();
            } else if !outer.is_empty() {
                reason = Some("multiple_readers");
            } else if !job.referenced_tables.is_empty() {
                reason = Some("no_matching_references");
            } else if job.statement_type == "SCRIPT" {
                reason = Some("script_without_children");
            } else {
                reason = Some("no_tables");
            }
        }
        match node {
            Some(node) => {
                let entry = nodes.entry(node.clone()).or_default();
                *entry = entry.plus(cost);
                *methods
                    .entry(node.clone())
                    .or_default()
                    .entry(method.clone())
                    .or_default() += 1;
                attributions.push(Attribution {
                    job_id: job.job_id.clone(),
                    node: Some(node),
                    method,
                    reason: None,
                });
            }
            None => {
                let reason = reason.unwrap_or("no_tables");
                unattributed = unattributed.plus(cost);
                let entry = reasons.entry(reason.into()).or_default();
                *entry = entry.plus(cost);
                attributions.push(Attribution {
                    job_id: job.job_id.clone(),
                    node: None,
                    method: "unattributed".into(),
                    reason: Some(reason.into()),
                });
            }
        }
    }
    let mut win = (times.iter().min().cloned(), times.iter().max().cloned());
    if let Some((start, end)) = window {
        if start.is_some() {
            win.0 = start;
        }
        if end.is_some() {
            win.1 = end;
        }
    }
    CostAttribution {
        total,
        nodes,
        node_methods: methods,
        unattributed,
        reasons,
        edges,
        attributions,
        skipped,
        window: win,
        missing_fields: missing,
    }
}

/// Options of [`build_cost`].
#[derive(Debug, Clone, Default)]
pub struct CostOptions {
    /// Price per TiB billed. Without one no money is invented: values are billed bytes.
    pub usd_per_tib: Option<f64>,
    pub currency: Option<String>,
    pub billing_model: Option<String>,
    pub region: Option<String>,
    pub label_keys: Option<Vec<String>>,
    pub window: Option<(Option<String>, Option<String>)>,
}

/// Build a billed-byte JSON report for `(name, sql)` models. Use [`build_cost`] for custom pricing.
pub fn build_cost_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    jobs: &[ObservedJob],
) -> Value {
    build_cost(
        &Pipeline::from_queries(models, None),
        jobs,
        &CostOptions::default(),
    )
}

/// Like [`build_cost_sql`] for a query or script, including DDL and views.
pub fn build_cost_script(sql: &str, jobs: &[ObservedJob]) -> Value {
    build_cost(&Pipeline::from_sql(sql), jobs, &CostOptions::default())
}

/// Like [`build_cost_sql`] for `(name, sqlx)` definitions.
pub fn build_cost_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    jobs: &[ObservedJob],
) -> kumosql_pipeline::Result<Value> {
    Ok(build_cost(
        &inline_sqlx(models)?,
        jobs,
        &CostOptions::default(),
    ))
}

/// The `/api/cost` payload for real job history.
pub fn build_cost(pipeline: &Pipeline, jobs: &[ObservedJob], options: &CostOptions) -> Value {
    let keys: Vec<&str> = match &options.label_keys {
        Some(keys) => keys.iter().map(String::as_str).collect(),
        None => DEFAULT_LABEL_KEYS.to_vec(),
    };
    let result = attribute_costs(pipeline, jobs, &keys, options.window.clone());
    let rate = options.usd_per_tib;
    let value = |cost: &Cost| -> Value {
        match rate {
            None => json!(cost.bytes_billed),
            Some(rate) => {
                crate::util::num(round_to(cost.bytes_billed as f64 / TIB as f64 * rate, 6))
            }
        }
    };
    let attributed = result.attributed();
    debug_assert_eq!(
        attributed.bytes_billed + result.unattributed.bytes_billed,
        result.total.bytes_billed
    );
    let mut ordered: Vec<(&String, &Cost)> = result.nodes.iter().collect();
    ordered.sort_by(|a, b| b.1.bytes_billed.cmp(&a.1.bytes_billed).then(a.0.cmp(b.0)));
    let currency = rate.map(|_| options.currency.clone().unwrap_or_else(|| "USD".into()));
    let locations: BTreeSet<&String> = jobs
        .iter()
        .filter(|j| !j.location.is_empty())
        .map(|j| &j.location)
        .collect();
    let reason_text = |code: &str| {
        REASONS
            .iter()
            .find(|(c, _)| *c == code)
            .map(|(_, d)| *d)
            .unwrap_or("")
    };
    json!({
        "basis": {
            "measure": "total_bytes_billed", "rate_per_tib": rate, "currency": currency,
            "billing_model": options.billing_model, "region": options.region,
            "job_locations": locations,
            "invoice_exclusions": rate.map(|_| INVOICE_EXCLUSIONS),
        },
        "currency": currency,
        "unit": if rate.is_some() { "currency" } else { "bytes_billed" },
        "window": {"start": result.window.0, "end": result.window.1},
        "totals": {"measured": value(&result.total), "attributed": value(&attributed), "unattributed": value(&result.unattributed)},
        "counts": {
            "jobs": result.total.job_count, "attributed": attributed.job_count,
            "unattributed": result.unattributed.job_count, "excluded": result.skipped,
            "unmeasured": result.skipped.get("unmeasured").copied().unwrap_or(0),
            "missing_fields": result.missing_fields,
        },
        "nodes": ordered.iter().map(|(key, cost)| json!({
            "node": key, "measured": value(cost), "runs": cost.job_count,
            "bytes_processed": cost.bytes_processed, "bytes_billed": cost.bytes_billed,
            "slot_ms": cost.slot_ms, "source": "measured",
            "methods": result.node_methods.get(*key).cloned().unwrap_or_default(),
        })).collect::<Vec<_>>(),
        "unattributed": result.reasons.iter().map(|(reason, cost)| json!({
            "reason": reason, "description": reason_text(reason), "measured": value(cost),
            "runs": cost.job_count, "bytes_billed": cost.bytes_billed,
        })).collect::<Vec<_>>(),
        "edges": result.edges.iter().map(|((up, down), (count, declared))| json!({
            "upstream": up, "downstream": down, "jobs": count, "declared": declared, "method": "exercised",
        })).collect::<Vec<_>>(),
    })
}
