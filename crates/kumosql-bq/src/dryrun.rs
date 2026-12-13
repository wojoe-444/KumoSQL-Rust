//! BigQuery dry runs for query planning and output-schema comparison, and bounded read-only queries.
//!
//! A dry run asks BigQuery to plan a query without executing it. It costs nothing and reads no
//! data, but it resolves every table and column, checks types, and returns the output schema and
//! an estimate of bytes processed. [`check_rewrite`] reports whether both queries planned with
//! matching schemas; that does not show their results are equal.
//!
//! [`run_bounded_query`] is the only function here that runs a query, and it does so with every
//! guard: one read-only SELECT checked locally, a dry run first (refused when BigQuery says it is
//! not a SELECT or when the estimate is over the byte cap), `maximumBytesBilled` on the job so
//! BigQuery itself refuses to bill past the cap, a `kumosql=<label>` job label, and a row cap.

use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};

use crate::auth::TokenProvider;
use crate::error::BqError;
use crate::sql_validation::{is_single_query, quote_table_path, validate_readonly_query};
use crate::transport::{BqTransport, HttpResponse, BIGQUERY_API};
use crate::util::{encode_query, quote_segment};

/// Output columns compare case-insensitively; these API spellings are normalised first.
fn normalize_type(raw: &str) -> String {
    match raw {
        "INTEGER" => "INT64",
        "FLOAT" => "FLOAT64",
        "BOOLEAN" => "BOOL",
        "RECORD" => "STRUCT",
        other => other,
    }
    .to_string()
}

/// One output column; `fields` holds STRUCT members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Field {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: String,
    pub mode: String,
    pub fields: Vec<Field>,
}

impl Field {
    pub fn new(name: &str, field_type: &str) -> Self {
        Self {
            name: name.to_string(),
            field_type: normalize_type(field_type),
            mode: "NULLABLE".to_string(),
            fields: Vec::new(),
        }
    }

    /// Read a field of a BigQuery `TableSchema`.
    pub fn from_api(raw: &Value) -> Self {
        let text = |key: &str| raw.get(key).and_then(Value::as_str).unwrap_or("");
        let mode = text("mode");
        Self {
            name: text("name").to_string(),
            field_type: normalize_type(text("type")),
            mode: if mode.is_empty() { "NULLABLE" } else { mode }.to_string(),
            fields: raw
                .get("fields")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(Field::from_api).collect())
                .unwrap_or_default(),
        }
    }

    /// `name TYPE<members> MODE`, the mode left out when it is NULLABLE.
    pub fn describe(&self) -> String {
        let inner = if self.fields.is_empty() {
            String::new()
        } else {
            let members: Vec<String> = self.fields.iter().map(Field::describe).collect();
            format!("<{}>", members.join(", "))
        };
        let mode = if self.mode == "NULLABLE" {
            String::new()
        } else {
            format!(" {}", self.mode)
        };
        format!("{} {}{inner}{mode}", self.name, self.field_type)
    }
}

/// What one dry run found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DryRunResult {
    pub ok: bool,
    pub schema: Vec<Field>,
    pub total_bytes_processed: Option<u64>,
    pub referenced_tables: Vec<String>,
    pub error_reason: Option<String>,
    pub error_message: Option<String>,
    pub error_location: Option<String>,
    /// False when a planned response carried no output schema: then `schema` is empty because
    /// nothing was observed, not because the query has no columns.
    pub schema_observed: bool,
    /// BigQuery's `statementType` (`SELECT`, `INSERT`, ...), when the response has one.
    pub statement_type: Option<String>,
    /// BigQuery's `statistics.query.totalBytesProcessedAccuracy` for the estimate (`PRECISE`,
    /// `UPPER_BOUND`, `LOWER_BOUND` or `UNKNOWN`); `None` when the response did not say.
    pub bytes_accuracy: Option<String>,
    /// The HTTP status of a refused dry run (401, 403, 404, 5xx, ...), so callers can tell auth
    /// from SQL errors.
    pub http_status: Option<u16>,
}

/// How BigQuery's `totalBytesProcessedAccuracy` values read in KumoSQL's summaries.
pub const BYTES_ACCURACY: &[(&str, &str)] = &[
    ("PRECISE", "exact"),
    ("UPPER_BOUND", "upper_bound"),
    ("LOWER_BOUND", "lower_bound"),
    ("UNKNOWN", "unknown"),
];

/// `exact`, `upper_bound`, `lower_bound` or `unknown` for a raw `totalBytesProcessedAccuracy`
/// (an unrecognised or missing value is `unknown`).
pub fn bytes_accuracy_label(raw: Option<&str>) -> &'static str {
    let upper = raw.unwrap_or("").trim().to_ascii_uppercase();
    BYTES_ACCURACY
        .iter()
        .find(|(key, _)| *key == upper)
        .map_or("unknown", |(_, label)| label)
}

impl DryRunResult {
    /// How exact the byte estimate is (`exact`, `upper_bound`, `lower_bound`, `unknown`), or
    /// `None` without an estimate.
    pub fn bytes_accuracy_label(&self) -> Option<&'static str> {
        self.total_bytes_processed
            .map(|_| bytes_accuracy_label(self.bytes_accuracy.as_deref()))
    }

    /// A planned query.
    pub fn planned(schema: Vec<Field>, total_bytes_processed: Option<u64>) -> Self {
        Self {
            ok: true,
            schema,
            total_bytes_processed,
            referenced_tables: Vec::new(),
            error_reason: None,
            error_message: None,
            error_location: None,
            schema_observed: true,
            statement_type: None,
            bytes_accuracy: None,
            http_status: None,
        }
    }

    /// A query BigQuery refused to plan.
    pub fn failed(reason: Option<&str>, message: &str) -> Self {
        Self {
            ok: false,
            schema: Vec::new(),
            total_bytes_processed: None,
            referenced_tables: Vec::new(),
            error_reason: reason.map(str::to_string),
            error_message: Some(message.to_string()),
            error_location: None,
            schema_observed: true,
            statement_type: None,
            bytes_accuracy: None,
            http_status: None,
        }
    }

    /// Read a `jobs.insert` answer (or its error).
    pub fn from_response(response: &HttpResponse) -> Self {
        let payload = &response.body;
        if response.is_error() {
            let error = payload
                .get("error")
                .filter(|e| e.is_object())
                .cloned()
                .unwrap_or(json!({}));
            let first = error
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|errors| errors.first())
                .cloned()
                .unwrap_or(json!({}));
            let text = |value: &Value, key: &str| {
                value
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            return Self {
                ok: false,
                schema: Vec::new(),
                total_bytes_processed: None,
                referenced_tables: Vec::new(),
                error_reason: text(&first, "reason").or_else(|| text(&error, "status")),
                error_message: Some(
                    text(&error, "message")
                        .or_else(|| text(&first, "message"))
                        .unwrap_or_else(|| format!("HTTP {}", response.status)),
                ),
                error_location: text(&first, "location"),
                schema_observed: true,
                statement_type: None,
                bytes_accuracy: None,
                http_status: Some(response.status),
            };
        }
        let statistics = payload.get("statistics").cloned().unwrap_or(json!({}));
        let query_stats = statistics.get("query").cloned().unwrap_or(json!({}));
        // Observed means the response carried a fields list; `{}` or `{"schema": {}}` observed nothing.
        let fields = query_stats
            .get("schema")
            .and_then(|schema| schema.get("fields"))
            .and_then(Value::as_array);
        let tables = query_stats
            .get("referencedTables")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|table| {
                        ["projectId", "datasetId", "tableId"]
                            .iter()
                            .filter_map(|key| {
                                table
                                    .get(*key)
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            })
                            .collect::<Vec<_>>()
                            .join(".")
                    })
                    .collect()
            })
            .unwrap_or_default();
        let processed = parse_count(statistics.get("totalBytesProcessed"))
            .or_else(|| parse_count(query_stats.get("totalBytesProcessed")));
        Self {
            ok: true,
            schema: fields
                .map(|items| items.iter().map(Field::from_api).collect())
                .unwrap_or_default(),
            total_bytes_processed: processed,
            referenced_tables: tables,
            error_reason: None,
            error_message: None,
            error_location: None,
            schema_observed: fields.is_some(),
            statement_type: query_stats
                .get("statementType")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            bytes_accuracy: query_stats
                .get("totalBytesProcessedAccuracy")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            http_status: None,
        }
    }
}

/// BigQuery sends 64-bit counts as strings.
pub(crate) fn parse_count(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::String(text) => text.trim().parse().ok(),
        Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

/// `planned_same_schema` as a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RewriteOutcome {
    NotRun,
    Passed,
    Failed,
}

impl RewriteOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for RewriteOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a rewrite planned with the same output schema as the original.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RewriteCheck {
    pub planned_same_schema: Option<bool>,
    pub reason: String,
    pub original: Option<DryRunResult>,
    pub rewritten: Option<DryRunResult>,
    pub schema_differences: Vec<String>,
}

impl RewriteCheck {
    fn new(planned_same_schema: Option<bool>, reason: impl Into<String>) -> Self {
        Self {
            planned_same_schema,
            reason: reason.into(),
            original: None,
            rewritten: None,
            schema_differences: Vec::new(),
        }
    }

    pub fn outcome(&self) -> RewriteOutcome {
        match self.planned_same_schema {
            None => RewriteOutcome::NotRun,
            Some(true) => RewriteOutcome::Passed,
            Some(false) => RewriteOutcome::Failed,
        }
    }

    /// Compatibility alias; prefer `planned_same_schema`.
    pub fn ok(&self) -> bool {
        self.planned_same_schema == Some(true)
    }

    pub fn original_planned(&self) -> Option<bool> {
        self.original.as_ref().map(|result| result.ok)
    }

    pub fn rewritten_planned(&self) -> Option<bool> {
        self.rewritten.as_ref().map(|result| result.ok)
    }

    /// `None` unless both queries planned and both schemas were actually observed.
    pub fn schema_matches(&self) -> Option<bool> {
        if self.original_planned() != Some(true) || self.rewritten_planned() != Some(true) {
            return None;
        }
        let (original, rewritten) = (self.original.as_ref()?, self.rewritten.as_ref()?);
        if !(original.schema_observed && rewritten.schema_observed) {
            return None;
        }
        Some(self.schema_differences.is_empty())
    }

    /// Rewritten minus original estimated bytes (an estimate, not a result metric).
    pub fn estimated_bytes_delta(&self) -> Option<i64> {
        let before = self.original.as_ref()?.total_bytes_processed?;
        let after = self.rewritten.as_ref()?.total_bytes_processed?;
        let delta = i128::from(after) - i128::from(before);
        Some(delta.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
    }

    /// Compatibility alias for [`RewriteCheck::estimated_bytes_delta`].
    pub fn bytes_delta(&self) -> Option<i64> {
        self.estimated_bytes_delta()
    }
}

fn bearer<T: TokenProvider + ?Sized>(token: &T) -> Result<Vec<(String, String)>, BqError> {
    Ok(vec![
        (
            "Authorization".to_string(),
            format!("Bearer {}", token.token()?),
        ),
        ("Content-Type".to_string(), "application/json".to_string()),
    ])
}

fn project_base(project: &str) -> Result<String, BqError> {
    if project.trim().is_empty() {
        return Err(BqError::BillingProjectRequired);
    }
    Ok(format!(
        "{BIGQUERY_API}/projects/{}",
        quote_segment(project)
    ))
}

/// Dry-run one GoogleSQL query in `project` (the project billed, not read).
///
/// BigQuery's refusals (bad SQL, no access, ...) come back as `Ok` with `ok == false`; `Err`
/// means no credentials or no answer.
pub fn dry_run<T: TokenProvider + ?Sized>(
    sql: &str,
    project: &str,
    location: Option<&str>,
    transport: &dyn BqTransport,
    token: &T,
) -> Result<DryRunResult, BqError> {
    let url = format!("{}/jobs", project_base(project)?);
    let mut body = json!({
        "configuration": {
            "dryRun": true,
            "query": {"query": sql, "useLegacySql": false},
        }
    });
    if let Some(location) = location.map(str::trim).filter(|l| !l.is_empty()) {
        body["jobReference"] = json!({"location": location});
    }
    let headers = bearer(token)?;
    let response = transport.post_json(&url, &headers, &body)?;
    Ok(DryRunResult::from_response(&response))
}

/// Describe how two output schemas differ; empty means identical.
///
/// Column names compare case-insensitively (as BigQuery does) but order, type, mode and nested
/// STRUCT members must all match.
pub fn schema_differences(before: &[Field], after: &[Field], prefix: &str) -> Vec<String> {
    let lower = |fields: &[Field]| {
        fields
            .iter()
            .map(|f| f.name.to_lowercase())
            .collect::<Vec<_>>()
    };
    if lower(before) != lower(after) {
        let names = |fields: &[Field]| {
            fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let label = if prefix.is_empty() { "columns" } else { prefix };
        return vec![format!(
            "{label}: [{}] != [{}]",
            names(before),
            names(after)
        )];
    }
    let mut differences = Vec::new();
    for (left, right) in before.iter().zip(after) {
        let path = format!("{prefix}{}", left.name);
        if (&left.field_type, &left.mode) != (&right.field_type, &right.mode) {
            differences.push(format!(
                "{path}: {} != {}",
                left.describe(),
                right.describe()
            ));
        } else if !left.fields.is_empty() || !right.fields.is_empty() {
            differences.extend(schema_differences(
                &left.fields,
                &right.fields,
                &format!("{path}."),
            ));
        }
    }
    differences
}

/// Dry-run both queries and compare their output schemas.
///
/// A matching plan and schema do not establish that the queries return the same rows. Byte
/// counts are estimates and are reported separately.
pub fn check_rewrite<T: TokenProvider + ?Sized>(
    original_sql: &str,
    rewritten_sql: &str,
    project: &str,
    location: Option<&str>,
    transport: &dyn BqTransport,
    token: &T,
) -> Result<RewriteCheck, BqError> {
    if !is_single_query(original_sql) || !is_single_query(rewritten_sql) {
        return Ok(RewriteCheck::new(
            None,
            "planner check was not run: both inputs must be single SELECT statements",
        ));
    }
    let original = dry_run(original_sql, project, location, transport, token)?;
    let rewritten = dry_run(rewritten_sql, project, location, transport, token)?;
    let with = |check: RewriteCheck| RewriteCheck {
        original: Some(original.clone()),
        rewritten: Some(rewritten.clone()),
        ..check
    };
    if !original.ok {
        let message = original.error_message.clone().unwrap_or_default();
        return Ok(with(RewriteCheck::new(
            Some(false),
            format!("original SQL could not be planned: {message}"),
        )));
    }
    if !rewritten.ok {
        let message = rewritten.error_message.clone().unwrap_or_default();
        return Ok(with(RewriteCheck::new(
            Some(false),
            format!("rewritten SQL could not be planned: {message}"),
        )));
    }
    let unobserved: Vec<&str> = [("original", &original), ("rewritten", &rewritten)]
        .iter()
        .filter(|(_, result)| !result.schema_observed)
        .map(|(name, _)| *name)
        .collect();
    if !unobserved.is_empty() {
        return Ok(with(RewriteCheck::new(
            None,
            format!(
                "both SQL statements planned, but the dry run returned no output schema for the {} SQL; \
                 schemas were not compared",
                unobserved.join(" and ")
            ),
        )));
    }
    let differences = schema_differences(&original.schema, &rewritten.schema, "");
    if !differences.is_empty() {
        return Ok(with(RewriteCheck {
            schema_differences: differences,
            ..RewriteCheck::new(
                Some(false),
                "both SQL statements planned, but their output schemas differ",
            )
        }));
    }
    Ok(with(RewriteCheck::new(
        Some(true),
        "both SQL statements planned and their output schemas match; results were not compared",
    )))
}

/// Top-level column names and types per table, and the tables that could not be described.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TableSchemas {
    pub schemas: IndexMap<String, IndexMap<String, String>>,
    pub errors: IndexMap<String, String>,
}

/// Read top-level column names and types for tables via free `SELECT *` dry runs.
///
/// The whole batch is validated first, so a later path containing SQL punctuation stops the call
/// before any credentials are fetched or any request is built.
pub fn fetch_table_schemas<T: TokenProvider + ?Sized>(
    tables: &[&str],
    project: &str,
    location: Option<&str>,
    transport: &dyn BqTransport,
    token: &T,
) -> Result<TableSchemas, BqError> {
    let quoted = tables
        .iter()
        .map(|table| quote_table_path(table))
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = TableSchemas::default();
    for (table, reference) in tables.iter().zip(quoted) {
        let result = dry_run(
            &format!("SELECT * FROM {reference}"),
            project,
            location,
            transport,
            token,
        )?;
        if result.ok && result.schema_observed {
            let columns = result
                .schema
                .iter()
                .map(|field| (field.name.clone(), field.field_type.clone()))
                .collect();
            out.schemas.insert(table.to_string(), columns);
        } else if result.ok {
            out.errors.insert(
                table.to_string(),
                "the dry run returned no schema".to_string(),
            );
        } else {
            let message = result
                .error_message
                .unwrap_or_else(|| "dry run failed".to_string());
            out.errors.insert(table.to_string(), message);
        }
    }
    Ok(out)
}

// -------------------------------------------------------------------------- bounded query

/// Limits for [`run_bounded_query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedQueryOptions {
    /// `maximumBytesBilled`: BigQuery refuses to bill more; the dry-run estimate is checked first.
    pub byte_cap: u64,
    /// More rows than this is an error, not a silent cut.
    pub max_rows: usize,
    /// The value of the `kumosql` job label (lowercase letters, digits, `_` and `-`; at most 63).
    pub label: String,
    /// How long to keep polling an unfinished job.
    pub timeout: Duration,
    /// `useQueryCache`.
    pub use_query_cache: bool,
}

impl Default for BoundedQueryOptions {
    fn default() -> Self {
        Self {
            byte_cap: crate::settings::DEFAULT_MAX_BYTES_BILLED,
            max_rows: 10_000,
            label: "query".to_string(),
            timeout: Duration::from_secs(120),
            use_query_cache: true,
        }
    }
}

/// What one bounded query returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryRun {
    pub columns: Vec<String>,
    /// Cell values as text: strings as they are, `NULL` as `None`, nested values as JSON.
    pub rows: Vec<Vec<Option<String>>>,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
    pub cache_hit: bool,
    pub job_id: Option<String>,
    pub location: Option<String>,
}

const PAGE_SIZE: usize = 10_000;
const POLL_TIMEOUT_MS: &str = "30000";

fn api_error(response: &HttpResponse) -> BqError {
    let error = response.body.get("error");
    let first = error
        .and_then(|e| e.get("errors"))
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .filter(|first| first.is_object());
    let text = |value: Option<&Value>, key: &str| {
        value
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    BqError::Api {
        status: response.status,
        message: response
            .error_message()
            .or_else(|| text(first, "message"))
            .unwrap_or_else(|| format!("BigQuery returned HTTP {}", response.status)),
        reason: text(first, "reason")
            .or_else(|| text(error, "status"))
            .unwrap_or_default(),
    }
}

fn cell_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= 63
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Run one read-only query in `project` under every guard (see the module documentation).
pub fn run_bounded_query<T: TokenProvider + ?Sized>(
    sql: &str,
    project: &str,
    location: Option<&str>,
    transport: &dyn BqTransport,
    token: &T,
    options: &BoundedQueryOptions,
) -> Result<QueryRun, BqError> {
    validate_readonly_query(sql)?;
    if options.byte_cap == 0 {
        return Err(BqError::InvalidInput(
            "the byte cap must be at least 1 byte".to_string(),
        ));
    }
    if options.max_rows == 0 {
        return Err(BqError::InvalidInput(
            "max_rows must be at least 1".to_string(),
        ));
    }
    if !valid_label(&options.label) {
        return Err(BqError::InvalidInput(
            "the job label must be 1-63 lowercase letters, digits, '_' or '-'".to_string(),
        ));
    }
    let base = project_base(project)?;

    let plan = dry_run(sql, project, location, transport, token)?;
    if !plan.ok {
        return Err(BqError::Rejected(plan.error_message.unwrap_or_default()));
    }
    if let Some(kind) = plan
        .statement_type
        .as_deref()
        .filter(|kind| *kind != "SELECT")
    {
        return Err(BqError::InvalidInput(format!(
            "BigQuery reads this as a {kind} statement; only SELECT queries are run"
        )));
    }
    if let Some(estimated) = plan
        .total_bytes_processed
        .filter(|estimate| *estimate > options.byte_cap)
    {
        return Err(BqError::OverCap {
            estimated,
            cap: options.byte_cap,
        });
    }

    let page_size = options.max_rows.saturating_add(1).min(PAGE_SIZE);
    let mut body = json!({
        "query": sql,
        "useLegacySql": false,
        "useQueryCache": options.use_query_cache,
        "maximumBytesBilled": options.byte_cap.to_string(),
        "maxResults": page_size,
        "timeoutMs": 30_000,
        "labels": {"kumosql": options.label},
    });
    if let Some(location) = location.map(str::trim).filter(|l| !l.is_empty()) {
        body["location"] = json!(location);
    }
    let headers = bearer(token)?;
    let response = transport.post_json(&format!("{base}/queries"), &headers, &body)?;
    if response.is_error() {
        return Err(api_error(&response));
    }
    let mut payload = response.body;
    let job_id = payload
        .pointer("/jobReference/jobId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let job_location = payload
        .pointer("/jobReference/location")
        .and_then(Value::as_str)
        .map(str::to_string);
    let fetch = |params: &[(&str, &str)]| -> Result<Value, BqError> {
        let id = job_id.as_deref().ok_or_else(|| {
            BqError::InvalidInput("BigQuery did not say which job ran the query".to_string())
        })?;
        let mut query: Vec<(&str, &str)> = params.to_vec();
        if let Some(location) = job_location.as_deref() {
            query.push(("location", location));
        }
        let url = format!(
            "{base}/queries/{}?{}",
            quote_segment(id),
            encode_query(&query)
        );
        let page = transport.get_json(&url, &headers)?;
        if page.is_error() {
            return Err(api_error(&page));
        }
        Ok(page.body)
    };

    let started = Instant::now();
    while !payload
        .get("jobComplete")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        if started.elapsed() >= options.timeout {
            return Err(BqError::Timeout);
        }
        payload = fetch(&[("timeoutMs", POLL_TIMEOUT_MS)])?;
    }

    let mut columns: Vec<String> = payload
        .pointer("/schema/fields")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .map(|field| {
                    field
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    if columns.is_empty() {
        columns = plan.schema.iter().map(|field| field.name.clone()).collect();
    }
    let mut bytes_billed = parse_count(payload.get("totalBytesBilled"));
    let cache_hit = payload
        .get("cacheHit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let page_size_text = page_size.to_string();
    let mut rows = Vec::new();
    loop {
        for row in payload
            .get("rows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let cells = row.get("f").and_then(Value::as_array);
            let values = (0..columns.len())
                .map(|index| {
                    cell_text(
                        cells
                            .and_then(|cells| cells.get(index))
                            .and_then(|cell| cell.get("v")),
                    )
                })
                .collect();
            rows.push(values);
            if rows.len() > options.max_rows {
                return Err(BqError::TooManyRows(options.max_rows));
            }
        }
        let Some(page_token) = payload
            .get("pageToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
        else {
            break;
        };
        payload = fetch(&[
            ("pageToken", page_token.as_str()),
            ("maxResults", page_size_text.as_str()),
        ])?;
        bytes_billed = bytes_billed.or_else(|| parse_count(payload.get("totalBytesBilled")));
    }
    Ok(QueryRun {
        columns,
        rows,
        estimated_bytes: plan.total_bytes_processed,
        bytes_billed,
        cache_hit,
        job_id,
        location: job_location,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{HttpMethod, MockTransport, TransportError};

    fn planned(schema: Value, bytes: &str) -> Value {
        json!({"statistics": {"totalBytesProcessed": bytes, "query": {"schema": schema, "statementType": "SELECT"}}})
    }

    fn schema(fields: &[(&str, &str)]) -> Value {
        json!({"fields": fields.iter().map(|(n, t)| json!({"name": n, "type": t})).collect::<Vec<_>>()})
    }

    /// Answer dry runs by SQL text; other requests fall through to routes.
    fn by_sql(mock: &MockTransport, answers: Vec<(&'static str, u16, Value)>) {
        mock.set_handler(move |request| {
            let dry = request
                .body
                .as_ref()?
                .pointer("/configuration/dryRun")?
                .as_bool()?;
            let sql = request.sql()?;
            answers
                .iter()
                .find(|(want, _, _)| dry && *want == sql)
                .map(|(_, status, body)| Ok(HttpResponse::new(*status, body.clone())))
        });
    }

    #[test]
    fn field_normalizes_types_and_describes_structs() {
        let field = Field::from_api(&json!({
            "name": "s", "type": "RECORD", "mode": "REPEATED",
            "fields": [{"name": "a", "type": "INTEGER"}, {"name": "b", "type": "BOOLEAN", "mode": "REQUIRED"}]
        }));
        assert_eq!(field.field_type, "STRUCT");
        assert_eq!(field.fields[0].field_type, "INT64");
        assert_eq!(field.fields[0].mode, "NULLABLE");
        assert_eq!(
            field.describe(),
            "s STRUCT<a INT64, b BOOL REQUIRED> REPEATED"
        );
        assert_eq!(
            Field::from_api(&json!({"name": "f", "type": "FLOAT", "mode": ""})).describe(),
            "f FLOAT64"
        );
    }

    #[test]
    fn dry_run_sends_a_dry_run_job_and_reads_the_plan() {
        let mock = MockTransport::new();
        mock.on(
            HttpMethod::Post,
            "/projects/bill-proj/jobs",
            200,
            json!({"statistics": {"totalBytesProcessed": "2048", "query": {
                "schema": schema(&[("id", "INTEGER")]),
                "statementType": "SELECT",
                "referencedTables": [{"projectId": "p", "datasetId": "d", "tableId": "t"}],
            }}}),
        );
        let result = dry_run(
            "SELECT id FROM `p.d.t`",
            "bill-proj",
            Some("EU"),
            &mock,
            "tok",
        )
        .unwrap();
        assert!(result.ok && result.schema_observed);
        assert_eq!(result.total_bytes_processed, Some(2048));
        assert_eq!(result.referenced_tables, vec!["p.d.t"]);
        assert_eq!(result.schema, vec![Field::new("id", "INT64")]);
        assert_eq!(result.statement_type.as_deref(), Some("SELECT"));
        assert_eq!(result.bytes_accuracy, None);
        assert_eq!(result.bytes_accuracy_label(), Some("unknown"));
        assert_eq!(result.http_status, None);
        let request = &mock.requests()[0];
        assert_eq!(
            request.url,
            format!("{BIGQUERY_API}/projects/bill-proj/jobs")
        );
        assert_eq!(request.header("Authorization"), Some("Bearer tok"));
        let body = request.body.as_ref().unwrap();
        assert_eq!(body["configuration"]["dryRun"], true);
        assert_eq!(body["configuration"]["query"]["useLegacySql"], false);
        assert_eq!(body["jobReference"]["location"], "EU");
    }

    #[test]
    fn dry_run_reads_errors_like_the_python_version() {
        let mock = MockTransport::new();
        mock.on_once(
            HttpMethod::Post,
            "/jobs",
            400,
            json!({"error": {"message": "Unrecognized name: x at [1:8]", "status": "INVALID_ARGUMENT",
                             "errors": [{"reason": "invalidQuery", "location": "q", "message": "inner"}]}}),
        );
        mock.on_once(HttpMethod::Post, "/jobs", 500, json!({}));
        mock.on_once(HttpMethod::Post, "/jobs", 403, json!({"error": {"status": "PERMISSION_DENIED", "errors": [{"message": "Access Denied: Table p:d.t"}]}}));
        let first = dry_run("SELECT x", "p", None, &mock, "t").unwrap();
        assert!(!first.ok);
        assert_eq!(first.error_reason.as_deref(), Some("invalidQuery"));
        assert_eq!(
            first.error_message.as_deref(),
            Some("Unrecognized name: x at [1:8]")
        );
        assert_eq!(first.error_location.as_deref(), Some("q"));
        let second = dry_run("SELECT 1", "p", None, &mock, "t").unwrap();
        assert_eq!(second.error_message.as_deref(), Some("HTTP 500"));
        let third = dry_run("SELECT 1", "p", None, &mock, "t").unwrap();
        assert_eq!(third.error_reason.as_deref(), Some("PERMISSION_DENIED"));
        assert_eq!(
            third.error_message.as_deref(),
            Some("Access Denied: Table p:d.t")
        );
        assert!(mock.requests()[0]
            .body
            .as_ref()
            .unwrap()
            .get("jobReference")
            .is_none());
        assert_eq!(first.http_status, Some(400));
        assert_eq!(second.http_status, Some(500));
        assert_eq!(third.http_status, Some(403));
        assert_eq!(third.bytes_accuracy_label(), None);
    }

    #[test]
    fn dry_run_reads_the_estimate_accuracy() {
        for (raw, label) in [
            ("PRECISE", "exact"),
            ("UPPER_BOUND", "upper_bound"),
            ("LOWER_BOUND", "lower_bound"),
            ("UNKNOWN", "unknown"),
            ("SOMETHING_NEW", "unknown"),
        ] {
            let response = HttpResponse::new(
                200,
                json!({"statistics": {"totalBytesProcessed": "10", "query": {
                    "totalBytesProcessedAccuracy": raw, "statementType": "SCRIPT"}}}),
            );
            let result = DryRunResult::from_response(&response);
            assert_eq!(result.bytes_accuracy.as_deref(), Some(raw));
            assert_eq!(result.bytes_accuracy_label(), Some(label));
            assert_eq!(result.statement_type.as_deref(), Some("SCRIPT"));
            assert_eq!(result.http_status, None);
        }
        let empty = DryRunResult::from_response(&HttpResponse::new(
            200,
            json!({"statistics": {"query": {"totalBytesProcessedAccuracy": "", "statementType": ""}}}),
        ));
        assert_eq!(empty.bytes_accuracy, None);
        assert_eq!(empty.statement_type, None);
        assert_eq!(empty.bytes_accuracy_label(), None);
        assert_eq!(bytes_accuracy_label(Some("precise")), "exact");
        assert_eq!(bytes_accuracy_label(None), "unknown");
    }

    #[test]
    fn dry_run_without_schema_is_not_observed() {
        let mock = MockTransport::new();
        mock.on_once(
            HttpMethod::Post,
            "/jobs",
            200,
            json!({"statistics": {"query": {"schema": {}}}}),
        );
        mock.on_once(
            HttpMethod::Post,
            "/jobs",
            200,
            json!({"statistics": {"query": {"totalBytesProcessed": "7"}}}),
        );
        let empty = dry_run("SELECT 1", "p", None, &mock, "t").unwrap();
        assert!(empty.ok && !empty.schema_observed && empty.total_bytes_processed.is_none());
        let from_query_stats = dry_run("SELECT 1", "p", None, &mock, "t").unwrap();
        assert_eq!(from_query_stats.total_bytes_processed, Some(7));
    }

    #[test]
    fn dry_run_needs_credentials_and_a_project() {
        let mock = MockTransport::new();
        assert!(matches!(
            dry_run("SELECT 1", "p", None, &mock, ""),
            Err(BqError::Auth(_))
        ));
        assert!(matches!(
            dry_run("SELECT 1", " ", None, &mock, "t"),
            Err(BqError::BillingProjectRequired)
        ));
        mock.fail(
            HttpMethod::Post,
            "/jobs",
            TransportError::Connect("offline".into()),
        );
        assert!(matches!(
            dry_run("SELECT 1", "p", None, &mock, "t"),
            Err(BqError::Transport(_))
        ));
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn dry_run_encodes_the_project_in_the_path() {
        let mock = MockTransport::new();
        mock.push(200, json!({}));
        dry_run("SELECT 1", "example.com:proj/../x", None, &mock, "t").unwrap();
        assert_eq!(
            mock.requests()[0].url,
            format!("{BIGQUERY_API}/projects/example.com%3Aproj%2F..%2Fx/jobs")
        );
    }

    #[test]
    fn schema_differences_compare_order_type_mode_and_members() {
        let a = vec![Field::new("ID", "INT64"), Field::new("name", "STRING")];
        let b = vec![Field::new("id", "INTEGER"), Field::new("name", "STRING")];
        assert!(schema_differences(&a, &b, "").is_empty());
        let reordered = vec![b[1].clone(), b[0].clone()];
        assert_eq!(
            schema_differences(&a, &reordered, ""),
            vec!["columns: [ID, name] != [name, id]"]
        );
        let mut required = b.clone();
        required[1].mode = "REQUIRED".into();
        assert_eq!(
            schema_differences(&a, &required, ""),
            vec!["name: name STRING != name STRING REQUIRED"]
        );
        let nested = |inner: &str| {
            let mut s = Field::new("s", "STRUCT");
            s.fields = vec![Field::new("x", inner)];
            vec![s]
        };
        assert_eq!(
            schema_differences(&nested("INT64"), &nested("STRING"), ""),
            vec!["s.x: x INT64 != x STRING"]
        );
    }

    #[test]
    fn check_rewrite_passes_matching_schemas() {
        let mock = MockTransport::new();
        by_sql(
            &mock,
            vec![
                (
                    "SELECT a FROM t",
                    200,
                    planned(schema(&[("a", "INTEGER")]), "100"),
                ),
                (
                    "SELECT a FROM t WHERE TRUE",
                    200,
                    planned(schema(&[("A", "INT64")]), "60"),
                ),
            ],
        );
        let check = check_rewrite(
            "SELECT a FROM t",
            "SELECT a FROM t WHERE TRUE",
            "p",
            None,
            &mock,
            "t",
        )
        .unwrap();
        assert_eq!(check.outcome(), RewriteOutcome::Passed);
        assert!(check.ok());
        assert_eq!(check.schema_matches(), Some(true));
        assert_eq!(check.estimated_bytes_delta(), Some(-40));
        assert_eq!(check.bytes_delta(), Some(-40));
        assert!(check.reason.contains("results were not compared"));
    }

    #[test]
    fn check_rewrite_reports_differences_and_failures() {
        let mock = MockTransport::new();
        by_sql(
            &mock,
            vec![
                (
                    "SELECT a FROM t",
                    200,
                    planned(schema(&[("a", "INT64")]), "1"),
                ),
                (
                    "SELECT b FROM t",
                    200,
                    planned(schema(&[("b", "INT64")]), "1"),
                ),
                (
                    "SELECT bad",
                    400,
                    json!({"error": {"message": "Unrecognized name: bad"}}),
                ),
                ("SELECT 1", 200, json!({"statistics": {"query": {}}})),
            ],
        );
        let differ =
            check_rewrite("SELECT a FROM t", "SELECT b FROM t", "p", None, &mock, "t").unwrap();
        assert_eq!(differ.outcome(), RewriteOutcome::Failed);
        assert_eq!(differ.schema_differences, vec!["columns: [a] != [b]"]);
        assert_eq!(differ.schema_matches(), Some(false));

        let broken = check_rewrite("SELECT a FROM t", "SELECT bad", "p", None, &mock, "t").unwrap();
        assert_eq!(broken.planned_same_schema, Some(false));
        assert_eq!(
            broken.reason,
            "rewritten SQL could not be planned: Unrecognized name: bad"
        );
        assert_eq!(broken.rewritten_planned(), Some(false));
        assert_eq!(broken.schema_matches(), None);

        let original_broken =
            check_rewrite("SELECT bad", "SELECT a FROM t", "p", None, &mock, "t").unwrap();
        assert!(original_broken
            .reason
            .starts_with("original SQL could not be planned"));

        let unobserved =
            check_rewrite("SELECT 1", "SELECT a FROM t", "p", None, &mock, "t").unwrap();
        assert_eq!(unobserved.outcome(), RewriteOutcome::NotRun);
        assert!(unobserved
            .reason
            .contains("no output schema for the original SQL"));
        assert_eq!(unobserved.schema_matches(), None);
    }

    #[test]
    fn check_rewrite_refuses_non_queries_without_a_request() {
        let mock = MockTransport::new();
        for (a, b) in [
            ("DELETE FROM t WHERE TRUE", "SELECT 1"),
            ("SELECT 1", "SELECT 1; SELECT 2"),
        ] {
            let check = check_rewrite(a, b, "p", None, &mock, "t").unwrap();
            assert_eq!(check.outcome(), RewriteOutcome::NotRun);
            assert!(check.original.is_none() && check.estimated_bytes_delta().is_none());
        }
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn fetch_table_schemas_validates_the_whole_batch_first() {
        let mock = MockTransport::new();
        let error = fetch_table_schemas(
            &["p.d.ok", "p.d.t`; DROP TABLE x"],
            "bill",
            None,
            &mock,
            "t",
        )
        .unwrap_err();
        assert!(matches!(error, BqError::InvalidInput(_)));
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn fetch_table_schemas_reads_each_table() {
        let mock = MockTransport::new();
        by_sql(
            &mock,
            vec![
                (
                    "SELECT * FROM `p.d.a`",
                    200,
                    planned(schema(&[("id", "INTEGER"), ("v", "STRING")]), "1"),
                ),
                (
                    "SELECT * FROM `p.d.b`",
                    404,
                    json!({"error": {"message": "Not found: Table p:d.b"}}),
                ),
                ("SELECT * FROM `p.d.c`", 200, json!({"statistics": {}})),
            ],
        );
        let out =
            fetch_table_schemas(&["p.d.a", "p.d.b", "p.d.c"], "bill", None, &mock, "t").unwrap();
        assert_eq!(
            out.schemas["p.d.a"],
            IndexMap::from([
                ("id".to_string(), "INT64".to_string()),
                ("v".to_string(), "STRING".to_string())
            ])
        );
        assert_eq!(out.errors["p.d.b"], "Not found: Table p:d.b");
        assert_eq!(out.errors["p.d.c"], "the dry run returned no schema");
    }

    // ------------------------------------------------------------------- bounded queries

    /// Synthetic inputs and recorded request bodies only. No live transport,
    /// credentials, headers or response diagnostics enter this stream.
    #[test]
    #[ignore = "used by experiments/check_lean.py"]
    fn bounded_post_replay() {
        use crate::auth::AuthError;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Tokens(usize, AtomicUsize);
        impl TokenProvider for Tokens {
            fn token(&self) -> Result<String, AuthError> {
                if self.1.fetch_add(1, Ordering::Relaxed) < self.0 {
                    Ok("synthetic".to_owned())
                } else {
                    Err(AuthError::NoCredentials)
                }
            }
        }

        let replies = [
            (200, json!({})),
            (399, json!({})),
            (400, json!({})),
            (200, json!({"error": null})),
            (200, json!({"error": {"message": "refused"}})),
            (200, json!({"statistics": null})),
            (
                200,
                json!({"statistics": {"query": {"statementType": "SCRIPT"}}}),
            ),
            (
                200,
                json!({"statistics": {"query": {"statementType": "select"}}}),
            ),
            (200, json!({"statistics": {"query": {"statementType": ""}}})),
            (200, json!({"statistics": {"query": {"statementType": 1}}})),
            (
                200,
                json!({"statistics": {"query": {"statementType": "SELECT", "totalBytesProcessed": "11"}}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": "10", "query": {"totalBytesProcessed": "11"}}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": 11, "query": {"totalBytesProcessed": "10"}}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": 0, "query": {"totalBytesProcessed": 11}}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": "\u{2003}+0011 "}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": "18446744073709551615"}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": "18446744073709551616"}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": "-1", "query": {"totalBytesProcessed": 11}}}),
            ),
            (
                200,
                json!({"statistics": {"totalBytesProcessed": "bad", "query": {"totalBytesProcessed": 10}}}),
            ),
            (200, json!({"statistics": {"totalBytesProcessed": 11.5}})),
            (200, json!({"statistics": {"totalBytesProcessed": 10}})),
            (200, json!({"statistics": {"totalBytesProcessed": -1}})),
        ];
        let mut id = 0;
        let mut observe = |sql: &str,
                           project: &str,
                           region: Option<&str>,
                           opts: BoundedQueryOptions,
                           tokens: usize,
                           reply: Option<&(u16, Value)>| {
            let mock = MockTransport::new();
            if let Some((status, value)) = reply {
                mock.on(HttpMethod::Post, "/jobs", *status, value.clone());
            } else {
                mock.fail(
                    HttpMethod::Post,
                    "/jobs",
                    TransportError::Connect("offline".into()),
                );
            }
            // Stop at the execution boundary, independently of the final result.
            mock.fail(
                HttpMethod::Post,
                "/queries",
                TransportError::Connect("offline".into()),
            );
            let _ = run_bounded_query(
                sql,
                project,
                region,
                &mock,
                &Tokens(tokens, AtomicUsize::new(0)),
                &opts,
            );
            let posts: Vec<_> = mock
                .requests()
                .into_iter()
                .map(|r| {
                    assert_eq!(r.method, HttpMethod::Post);
                    (r.url, r.body.unwrap())
                })
                .collect();
            let row = (
                id,
                sql,
                project,
                region,
                opts.byte_cap,
                opts.max_rows,
                opts.label,
                opts.use_query_cache,
                tokens,
                reply,
                posts,
            );
            println!("BOUNDED {}", serde_json::to_string(&row).unwrap());
            id += 1;
        };
        for reply in &replies {
            observe(
                "SELECT ';' /* ok */",
                "bill",
                Some(" EU "),
                options(10, 2),
                2,
                Some(reply),
            );
        }
        let ok = Some(&replies[0]);
        for sql in [
            "",
            "DELETE FROM x",
            "SELECT 1; SELECT 2",
            "SELECT '",
            "SELECT a.set",
            "SELECT a FOR UPDATE",
        ] {
            observe(sql, "bill", None, options(10, 2), 2, ok);
        }
        for project in ["", " \t"] {
            observe("SELECT 1", project, None, options(10, 2), 2, ok);
        }
        for (cap, rows) in [(0, 2), (10, 0), (10, 9999), (u64::MAX, usize::MAX)] {
            observe("SELECT 1", "bill", Some(" "), options(cap, rows), 2, ok);
        }
        for label in ["", "A", "a-9_", &"a".repeat(63), &"a".repeat(64)] {
            observe(
                "SELECT 1",
                "bill",
                None,
                BoundedQueryOptions {
                    label: label.into(),
                    use_query_cache: false,
                    ..options(10, 2)
                },
                2,
                ok,
            );
        }
        for tokens in [0, 1] {
            observe("SELECT 1", "bill", None, options(10, 2), tokens, ok);
        }
        observe("SELECT 1", "bill", None, options(10, 2), 2, None);
    }

    fn options(cap: u64, rows: usize) -> BoundedQueryOptions {
        BoundedQueryOptions {
            byte_cap: cap,
            max_rows: rows,
            label: "test_run".into(),
            ..Default::default()
        }
    }

    fn query_mock(estimate: &str) -> MockTransport {
        let mock = MockTransport::new();
        mock.on(
            HttpMethod::Post,
            "/jobs",
            200,
            planned(schema(&[("a", "STRING"), ("b", "INT64")]), estimate),
        );
        mock
    }

    #[test]
    fn bounded_query_dry_runs_then_runs_with_cap_and_label() {
        let mock = query_mock("1000");
        mock.on(HttpMethod::Post, "/queries", 200, json!({
            "jobReference": {"jobId": "job_1", "location": "EU"},
            "jobComplete": true,
            "schema": schema(&[("a", "STRING"), ("b", "INTEGER")]),
            "rows": [{"f": [{"v": "x"}, {"v": "1"}]}, {"f": [{"v": null}, {"v": [{"v": "2"}]}]}],
            "totalBytesBilled": "10485760",
            "cacheHit": false,
        }));
        let run = run_bounded_query(
            "SELECT a, b FROM t",
            "bill",
            Some("EU"),
            &mock,
            "tok",
            &options(5_000, 10),
        )
        .unwrap();
        assert_eq!(run.columns, vec!["a", "b"]);
        assert_eq!(
            run.rows,
            vec![
                vec![Some("x".to_string()), Some("1".to_string())],
                vec![None, Some(r#"[{"v":"2"}]"#.to_string())],
            ]
        );
        assert_eq!(run.estimated_bytes, Some(1000));
        assert_eq!(run.bytes_billed, Some(10_485_760));
        assert_eq!(run.job_id.as_deref(), Some("job_1"));

        let requests = mock.requests();
        assert_eq!(requests.len(), 2, "one dry run, one query");
        assert_eq!(
            requests[0].body.as_ref().unwrap()["configuration"]["dryRun"],
            true
        );
        let body = requests[1].body.as_ref().unwrap();
        assert_eq!(
            requests[1].url,
            format!("{BIGQUERY_API}/projects/bill/queries")
        );
        assert_eq!(body["maximumBytesBilled"], "5000");
        assert_eq!(body["labels"], json!({"kumosql": "test_run"}));
        assert_eq!(body["useLegacySql"], false);
        assert_eq!(body["location"], "EU");
        assert_eq!(
            body["maxResults"], 11,
            "one more row than allowed, to notice overflow"
        );
    }

    #[test]
    fn bounded_query_refuses_over_cap_before_running() {
        let mock = query_mock("50000");
        let error = run_bounded_query(
            "SELECT * FROM t",
            "bill",
            None,
            &mock,
            "tok",
            &options(1024, 10),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(matches!(
            error,
            BqError::OverCap {
                estimated: 50000,
                cap: 1024
            }
        ));
        assert!(
            message.contains("48.8 KiB") && message.contains("1.0 KiB"),
            "{message}"
        );
        assert!(message.contains("LIMIT does not cut bytes"));
        assert_eq!(mock.requests_to("/queries").len(), 0);
    }

    #[test]
    fn bounded_query_refuses_writes_without_any_request() {
        let mock = query_mock("1");
        for sql in [
            "DELETE FROM d.t WHERE TRUE",
            "SELECT 1; DROP TABLE d.t",
            "CREATE TABLE d.x AS SELECT 1",
        ] {
            assert!(matches!(
                run_bounded_query(sql, "bill", None, &mock, "tok", &options(1 << 20, 10)),
                Err(BqError::InvalidInput(_))
            ));
        }
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn bounded_query_trusts_bigquerys_statement_type() {
        let mock = MockTransport::new();
        mock.on(
            HttpMethod::Post,
            "/jobs",
            200,
            json!({"statistics": {"query": {"statementType": "INSERT"}}}),
        );
        let error = run_bounded_query(
            "SELECT 1",
            "bill",
            None,
            &mock,
            "tok",
            &options(1 << 20, 10),
        )
        .unwrap_err();
        assert!(error.to_string().contains("INSERT statement"));
        assert_eq!(mock.requests_to("/queries").len(), 0);
    }

    #[test]
    fn bounded_query_validates_options() {
        let mock = query_mock("1");
        let mut bad = options(1 << 20, 10);
        for label in ["", "Upper", "has space", &"x".repeat(64)] {
            bad.label = label.to_string();
            assert!(matches!(
                run_bounded_query("SELECT 1", "bill", None, &mock, "tok", &bad),
                Err(BqError::InvalidInput(_))
            ));
        }
        assert!(
            run_bounded_query("SELECT 1", "bill", None, &mock, "tok", &options(0, 10)).is_err()
        );
        assert!(run_bounded_query("SELECT 1", "bill", None, &mock, "tok", &options(1, 0)).is_err());
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn bounded_query_reports_rejections_and_api_errors() {
        let mock = MockTransport::new();
        mock.on_once(
            HttpMethod::Post,
            "/jobs",
            400,
            json!({"error": {"message": "Syntax error"}}),
        );
        let error = run_bounded_query(
            "SELECT 1",
            "bill",
            None,
            &mock,
            "tok",
            &options(1 << 20, 10),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "BigQuery rejected the query: Syntax error"
        );

        mock.on(
            HttpMethod::Post,
            "/jobs",
            200,
            planned(schema(&[("a", "INT64")]), "1"),
        );
        mock.on(
            HttpMethod::Post,
            "/queries",
            403,
            json!({"error": {"message": "Quota exceeded"}}),
        );
        let error = run_bounded_query(
            "SELECT 1",
            "bill",
            None,
            &mock,
            "tok",
            &options(1 << 20, 10),
        )
        .unwrap_err();
        assert!(matches!(error, BqError::Api { status: 403, .. }));
        assert_eq!(error.to_string(), "Quota exceeded");
        assert!(!error.is_byte_cap());
    }

    #[test]
    fn a_bytes_billed_limit_refusal_is_told_by_its_reason_or_its_text() {
        let refused = |body: Value| {
            let mock = MockTransport::new();
            mock.on(
                HttpMethod::Post,
                "/jobs",
                200,
                planned(schema(&[("a", "INT64")]), "1"),
            );
            mock.on(HttpMethod::Post, "/queries", 400, body);
            run_bounded_query(
                "SELECT 1",
                "bill",
                None,
                &mock,
                "tok",
                &options(1 << 20, 10),
            )
            .unwrap_err()
        };
        // the reason BigQuery gives, whatever the message says
        let error = refused(json!({"error": {"message": "Custom limit error",
                                             "errors": [{"reason": "bytesBilledLimitExceeded"}]}}));
        assert!(
            matches!(&error, BqError::Api { status: 400, reason, .. } if reason == "bytesBilledLimitExceeded")
        );
        assert_eq!(error.to_string(), "Custom limit error");
        assert!(error.is_byte_cap());
        // no reason: the message tells it
        let error = refused(
            json!({"error": {"message": "Query exceeded limit for bytes billed: 10000000."}}),
        );
        assert!(matches!(&error, BqError::Api { reason, .. } if reason.is_empty()));
        assert!(error.is_byte_cap());
        // the reason falls back to error.status, the message to the first error's
        let error = refused(json!({"error": {"status": "INVALID_ARGUMENT",
                                             "errors": [{"message": "inner"}]}}));
        assert!(
            matches!(&error, BqError::Api { reason, message, .. } if reason == "INVALID_ARGUMENT" && message == "inner")
        );
        assert!(!error.is_byte_cap());
        // another refusal is not one; words that only contain "cap" are not either
        let error = refused(
            json!({"error": {"message": "Capacity exceeded for escaped capital",
                                             "errors": [{"reason": "invalidQuery"}]}}),
        );
        assert!(!error.is_byte_cap());
        assert!(BqError::OverCap {
            estimated: 10,
            cap: 1
        }
        .is_byte_cap());
        assert!(BqError::Rejected("maximumBytesBilled is too low".into()).is_byte_cap());
        assert!(!BqError::Rejected("Syntax error".into()).is_byte_cap());
        assert!(
            !BqError::InvalidInput("the byte cap must be at least 1 byte".into()).is_byte_cap()
        );
    }

    /// Offline script of transport replies. Export only synthetic response
    /// bodies, result data and GET URLs, never headers or diagnostics.
    #[test]
    #[ignore = "used by experiments/check_lean.py"]
    fn page_replay() {
        let plan = planned(schema(&[("a", "STRING"), ("b", "INT64")]), "1");
        let mut id = 0;
        let mut observe = |limit: usize, expired: bool, frames: Vec<(u16, Value)>| {
            let mock = MockTransport::new();
            mock.on(HttpMethod::Post, "/jobs", 200, plan.clone());
            for (status, body) in &frames {
                mock.push(*status, body.clone());
            }
            let mut opts = options(10, limit);
            if expired {
                opts.timeout = Duration::ZERO;
            }
            let result =
                match run_bounded_query("SELECT 1", "bill", None, &mock, "synthetic", &opts) {
                    Ok(run) => json!(run),
                    Err(BqError::TooManyRows(n)) => {
                        assert_eq!(n, limit);
                        json!("overflow")
                    }
                    Err(BqError::Timeout) => json!("timeout"),
                    Err(_) => json!("failed"),
                };
            let requests = mock.requests();
            assert_eq!(requests[0].method, HttpMethod::Post);
            assert_eq!(requests[1].method, HttpMethod::Post);
            let urls: Vec<_> = requests[2..]
                .iter()
                .map(|r| {
                    assert_eq!(r.method, HttpMethod::Get);
                    &r.url
                })
                .collect();
            let row = (id, limit, expired, &plan, frames, urls, result);
            println!("PAGES {}", serde_json::to_string(&row).unwrap());
            id += 1;
        };

        let wait = json!({"jobComplete": false, "jobReference": {"jobId":"j/1","location":"US"},
                          "rows":[{}], "totalBytesBilled":"500"});
        let first = json!({"jobComplete":true, "jobReference":{"jobId":"changed","location":"EU"},
                           "schema":{"fields":[{"name":"k"}]}, "rows":[{"f":[{"v":"a"}]}],
                           "cacheHit":true,"pageToken":"a +&/", "totalBytesBilled":"0"});
        let next = json!({"rows":[{"f":[{"v":"b"},{"v":"extra"}]}],"totalBytesBilled":7});
        for limit in [1, 2, 3, 10_000] {
            observe(
                limit,
                false,
                vec![
                    (200, wait.clone()),
                    (200, wait.clone()),
                    (200, first.clone()),
                    (200, next.clone()),
                ],
            );
        }
        for payload in [
            json!({}),
            json!({"jobComplete":"false","pageToken":""}),
            json!({"jobComplete":false}),
            json!({"pageToken":"next"}),
            json!({"error":null}),
            json!({"schema":{"fields":[]},"rows":[{}, {"f":[{"v":null},{"v":"x"}]}]}),
            json!({"schema":{"fields":[{},{"name":"x"}]},"rows":[{"f":[{"v":true},{"v":7}]}]}),
            json!({"rows":[{"f":[{"v":[1,null]},{"v":"雪"}]}, {"f":null}]}),
            json!({"rows":[{}, {}, {}], "pageToken":"never"}),
        ] {
            observe(2, false, vec![(200, payload)]);
        }
        observe(2, true, vec![(200, wait.clone()), (200, next.clone())]);
        observe(2, false, vec![(200, wait.clone()), (400, json!({}))]);
        observe(2, false, vec![(200, wait)]);
        observe(2, false, vec![(500, json!({}))]);
        observe(2, false, vec![]);
        observe(
            2,
            false,
            vec![(200, first.clone()), (200, json!({"error":{}}))],
        );
        observe(2, false, vec![(200, first)]);
        let empty = json!({"jobReference":{"jobId":"j"},"pageToken":"next",
                           "totalBytesBilled":"bad", "rows":[]});
        let middle = json!({"pageToken":"next", "jobComplete":false,
                            "rows":[{"f":[{"v":"first"}]}], "totalBytesBilled":"9"});
        for limit in [1, 2, 3] {
            observe(
                limit,
                true,
                vec![
                    (200, empty.clone()),
                    (200, middle.clone()),
                    (200, next.clone()),
                ],
            );
        }
        observe(
            1,
            false,
            vec![(200, empty), (200, middle.clone()), (200, middle)],
        );
    }

    #[test]
    fn bounded_query_polls_and_pages() {
        let mock = query_mock("1");
        mock.on(
            HttpMethod::Post,
            "/queries",
            200,
            json!({"jobReference": {"jobId": "j/1", "location": "US"}, "jobComplete": false}),
        );
        mock.on_once(
            HttpMethod::Get,
            "/queries/j%2F1",
            200,
            json!({"jobComplete": false}),
        );
        mock.on_once(HttpMethod::Get, "/queries/j%2F1", 200, json!({
            "jobComplete": true, "schema": schema(&[("a", "STRING")]),
            "rows": [{"f": [{"v": "1"}]}], "pageToken": "next", "totalBytesBilled": "0", "cacheHit": true,
        }));
        mock.on_once(
            HttpMethod::Get,
            "/queries/j%2F1",
            200,
            json!({"jobComplete": true, "rows": [{"f": [{"v": "2"}]}]}),
        );
        let run = run_bounded_query(
            "SELECT a FROM t",
            "bill",
            None,
            &mock,
            "tok",
            &options(1 << 20, 10),
        )
        .unwrap();
        assert_eq!(
            run.rows,
            vec![vec![Some("1".into())], vec![Some("2".into())]]
        );
        assert!(run.cache_hit);
        assert_eq!(run.bytes_billed, Some(0));
        let gets = mock.requests_to("/queries/j%2F1");
        assert_eq!(gets.len(), 3);
        assert_eq!(gets[0].query_param("timeoutMs").as_deref(), Some("30000"));
        assert_eq!(gets[0].query_param("location").as_deref(), Some("US"));
        assert_eq!(gets[2].query_param("pageToken").as_deref(), Some("next"));
        assert_eq!(gets[2].query_param("maxResults").as_deref(), Some("11"));
    }

    #[test]
    fn bounded_query_enforces_max_rows_and_timeout() {
        let mock = query_mock("1");
        mock.on(HttpMethod::Post, "/queries", 200, json!({
            "jobReference": {"jobId": "j"}, "jobComplete": true, "schema": schema(&[("a", "STRING")]),
            "rows": [{"f": [{"v": "1"}]}, {"f": [{"v": "2"}]}, {"f": [{"v": "3"}]}],
        }));
        let error = run_bounded_query(
            "SELECT a FROM t",
            "bill",
            None,
            &mock,
            "tok",
            &options(1 << 20, 2),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the query returns more than 2 rows; narrow it"
        );

        let slow = query_mock("1");
        slow.on(
            HttpMethod::Post,
            "/queries",
            200,
            json!({"jobReference": {"jobId": "j"}, "jobComplete": false}),
        );
        let mut quick = options(1 << 20, 2);
        quick.timeout = Duration::ZERO;
        assert!(matches!(
            run_bounded_query("SELECT 1", "bill", None, &slow, "tok", &quick),
            Err(BqError::Timeout)
        ));
    }
}
