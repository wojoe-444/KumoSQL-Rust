//! The warehouse's live columns, read from an `INFORMATION_SCHEMA.COLUMNS` export.
//!
//! Lineage built from loaded SQL only knows the columns of tables that loaded SQL writes or that
//! the caller declares. A table outside that set (a raw table, a table another team's job writes)
//! has unknown columns, so an unqualified column next to it cannot be placed and a `SELECT *` over
//! it cannot be expanded. A [`WarehouseSchema`] fills that gap from a schema export the caller
//! made of their own warehouse:
//!
//! ```sql
//! SELECT table_catalog, table_schema, table_name, column_name, ordinal_position, data_type
//! FROM `my-project.region-us.INFORMATION_SCHEMA.COLUMNS`
//! ```
//!
//! saved as a JSON array, JSON lines or CSV ([`read_information_schema_columns`],
//! [`parse_information_schema_columns_str`]). `INFORMATION_SCHEMA.COLUMN_FIELD_PATHS` exports are
//! read too (only top-level columns are kept). Attach it with
//! [`crate::Pipeline::with_warehouse_schema`] or [`crate::LoadOptions::warehouse_schema`]; job
//! pipelines built with [`crate::job_sql::with_jobs`] keep the one of the pipeline they start from.
//!
//! What it changes in lineage:
//!
//! * columns of tables it lists are known, so unqualified columns resolve to the one input that
//!   has them and a `SELECT *` over such a table expands;
//! * an `INSERT` without a column list into a table it lists maps the selected columns to the
//!   table's columns by position;
//! * a table it does not list, in a dataset it covers ([`WarehouseSchema::datasets`]), is reported
//!   as `source_table_missing` instead of leaving its columns unresolved. A snapshot of one dataset
//!   says nothing about other datasets: tables there stay unknown.
//!
//! Columns from loaded SQL always win: a table a loaded model or job writes has that model's
//! columns, and a `CREATE TABLE` column list in loaded SQL wins over the snapshot. The snapshot is
//! the warehouse as it was when it was exported, which may differ from the schema a job saw when
//! it ran; where a snapshot expanded a `*` or mapped an `INSERT`, the pipeline says so
//! ([`crate::Pipeline::schema_expansions`]), with [`WarehouseSchema::captured_at`] when known.
//!
//! Reading is local: nothing here contacts BigQuery.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PipelineError, Result};
use crate::pipeline::split_reference;
use crate::types::SourceSchema;

/// Bytes an export may hold at most.
pub const MAX_EXPORT_BYTES: u64 = 512 * 1024 * 1024;

/// The columns of a warehouse's tables as an `INFORMATION_SCHEMA.COLUMNS` export lists them, and
/// the datasets the export covers. See the [module docs](self).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(from = "WarehouseSchemaData", into = "WarehouseSchemaData")]
pub struct WarehouseSchema {
    tables: SourceSchema,
    datasets: BTreeSet<String>,
    captured_at: Option<String>,
    source: String,
    /// Lowercase `project.dataset.table` -> key in `tables`.
    by_key: HashMap<String, String>,
    /// Lowercase `dataset.table` -> keys in `tables`.
    by_tail: HashMap<String, Vec<String>>,
    /// Lowercase `project.dataset` of every covered dataset.
    covered: BTreeSet<String>,
}

impl PartialEq for WarehouseSchema {
    fn eq(&self, other: &Self) -> bool {
        // the lookup indexes follow from these
        self.tables == other.tables
            && self.datasets == other.datasets
            && self.captured_at == other.captured_at
            && self.source == other.source
    }
}

impl Eq for WarehouseSchema {}

#[derive(Serialize, Deserialize)]
struct WarehouseSchemaData {
    tables: SourceSchema,
    #[serde(default)]
    datasets: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    captured_at: Option<String>,
    #[serde(default)]
    source: String,
}

impl From<WarehouseSchemaData> for WarehouseSchema {
    fn from(data: WarehouseSchemaData) -> Self {
        let mut out = WarehouseSchema {
            captured_at: data.captured_at,
            source: data.source,
            ..WarehouseSchema::default()
        };
        for (table, columns) in data.tables {
            out.insert_table(table, columns);
        }
        for dataset in data.datasets {
            out.cover_dataset(dataset);
        }
        out
    }
}

impl From<WarehouseSchema> for WarehouseSchemaData {
    fn from(schema: WarehouseSchema) -> Self {
        WarehouseSchemaData {
            tables: schema.tables,
            datasets: schema.datasets,
            captured_at: schema.captured_at,
            source: schema.source,
        }
    }
}

/// Where the columns a `*` expanded to, or an `INSERT` was mapped onto, came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaOrigin {
    /// The output columns of a loaded model or job step that writes the table.
    Model,
    /// The column list of a `CREATE TABLE` statement in loaded SQL (a script's own definition).
    Script,
    /// Columns the caller declared ([`crate::Pipeline::source_schema`]: a schema file, DDL,
    /// declarations).
    Declared,
    /// The [`WarehouseSchema`] snapshot: the warehouse's columns when it was exported.
    Snapshot,
}

impl SchemaOrigin {
    /// The snake-case name (`model`, `script`, `declared`, `snapshot`).
    pub fn as_str(self) -> &'static str {
        match self {
            SchemaOrigin::Model => "model",
            SchemaOrigin::Script => "script",
            SchemaOrigin::Declared => "declared",
            SchemaOrigin::Snapshot => "snapshot",
        }
    }
}

/// What a known column list was used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpansionKind {
    /// A `SELECT *` (or `alias.*`) over the table was expanded to its columns.
    Star,
    /// An `INSERT` without a column list into the table: the selected columns were mapped to the
    /// table's columns by position.
    InsertColumns,
    /// An `INSERT` without a column list into a table whose columns are not known anywhere (no
    /// loaded DDL, declared schema or snapshot lists them), whose selected columns all have names
    /// of their own (`SELECT oid AS id, total AS amount`): those names were taken as the table's
    /// columns. An assumption: BigQuery fills the table by position. `origin` is `model` (the
    /// statement's own query); a snapshot that lists the table replaces it.
    InsertByName,
}

/// One use of a table's known columns by a model's query: a `*` expanded over it, or an `INSERT`
/// mapped onto it, with where those columns came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SchemaExpansion {
    /// The table whose columns were used (its key, or its name as written outside the pipeline).
    pub table: String,
    pub kind: ExpansionKind,
    /// The table's columns, in order.
    pub columns: Vec<String>,
    pub origin: SchemaOrigin,
    /// When the snapshot was captured, for [`SchemaOrigin::Snapshot`] (as the caller gave it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
}

impl WarehouseSchema {
    /// An empty snapshot that covers no dataset.
    pub fn new() -> Self {
        Self::default()
    }

    /// A snapshot of `tables` (keys `project.dataset.table`), covering the datasets they are in.
    pub fn from_source_schema(tables: SourceSchema) -> Self {
        let mut out = WarehouseSchema::new();
        for (table, columns) in tables {
            out.insert_table(table, columns);
        }
        out
    }

    /// Add a table (key `project.dataset.table`) with its columns in order, and cover its dataset.
    /// A table already present keeps its columns.
    pub fn insert_table(&mut self, table: impl Into<String>, columns: IndexMap<String, String>) {
        let table = table.into();
        let parts = split_reference(&table);
        if parts.is_empty() {
            return;
        }
        let key = parts.join(".");
        let lower = key.to_lowercase();
        if self.by_key.contains_key(&lower) {
            return;
        }
        if parts.len() >= 2 {
            let tail = parts[parts.len() - 2..].join(".").to_lowercase();
            self.by_tail.entry(tail).or_default().push(key.clone());
            self.cover_dataset(parts[..parts.len() - 1].join("."));
        }
        self.by_key.insert(lower, key.clone());
        self.tables.insert(key, columns);
    }

    /// Mark a dataset (`project.dataset`) as covered: a table in it that the snapshot does not
    /// list does not exist. Datasets of listed tables are covered already; use this for a dataset
    /// the export covered that has no tables.
    pub fn cover_dataset(&mut self, dataset: impl Into<String>) -> &mut Self {
        let parts = split_reference(&dataset.into());
        if parts.len() >= 2 {
            let name = parts.join(".");
            self.covered.insert(name.to_lowercase());
            self.datasets.insert(name);
        }
        self
    }

    /// This snapshot with the time it was captured, as free text (for example RFC 3339). Shown
    /// where the snapshot expanded a `*` or mapped an `INSERT`.
    pub fn with_captured_at(mut self, captured_at: impl Into<String>) -> Self {
        self.captured_at = Some(captured_at.into());
        self
    }

    /// This snapshot with a label for where it came from (a file name, by default).
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    /// Add every table and covered dataset of `other`; tables already present keep their columns.
    pub fn merge(&mut self, other: WarehouseSchema) {
        for (table, columns) in other.tables {
            self.insert_table(table, columns);
        }
        for dataset in other.datasets {
            self.cover_dataset(dataset);
        }
        if self.captured_at.is_none() {
            self.captured_at = other.captured_at;
        }
    }

    /// When the snapshot was captured, if the caller said.
    pub fn captured_at(&self) -> Option<&str> {
        self.captured_at.as_deref()
    }

    /// Where the snapshot was read from.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Every table's columns (key `project.dataset.table`, columns in `ordinal_position` order,
    /// each with its data type as exported).
    pub fn tables(&self) -> &SourceSchema {
        &self.tables
    }

    /// The datasets (`project.dataset`) the snapshot covers.
    pub fn datasets(&self) -> &BTreeSet<String> {
        &self.datasets
    }

    /// How many tables it lists.
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// Whether it lists no table.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The key of the table a reference names, with BigQuery's defaults for partial names: a
    /// `dataset.table` takes `default_project` when one is given, and otherwise matches the one
    /// listed table that ends that way; a bare `table` needs both defaults. `None` when the
    /// snapshot does not list it or several tables match.
    pub fn resolve(
        &self,
        reference: &str,
        default_project: &str,
        default_dataset: &str,
    ) -> Option<&str> {
        let parts = qualified(reference, default_project, default_dataset)?;
        if parts.len() >= 3 {
            let key = parts.join(".").to_lowercase();
            return self.by_key.get(&key).map(String::as_str);
        }
        let tail = parts.join(".").to_lowercase();
        match self.by_tail.get(&tail).map(Vec::as_slice) {
            Some([one]) => Some(one.as_str()),
            _ => None,
        }
    }

    /// The columns of the table a reference names (see [`Self::resolve`]).
    pub fn columns(
        &self,
        reference: &str,
        default_project: &str,
        default_dataset: &str,
    ) -> Option<&IndexMap<String, String>> {
        let key = self.resolve(reference, default_project, default_dataset)?;
        self.tables.get(key)
    }

    /// Whether the snapshot covers the dataset of the table a reference names, so it can say
    /// whether that table exists. A `dataset.table` without a default project is covered only
    /// when the snapshot covers a single project.
    pub fn covers(&self, reference: &str, default_project: &str, default_dataset: &str) -> bool {
        if reference.contains('*') {
            return false;
        }
        let Some(parts) = qualified(reference, default_project, default_dataset) else {
            return false;
        };
        let dataset: Vec<String> = parts[..parts.len() - 1]
            .iter()
            .map(|p| p.to_lowercase())
            .collect();
        if dataset
            .iter()
            .any(|p| p.contains("information_schema") || p.starts_with('_'))
        {
            return false;
        }
        match dataset.len() {
            0 => false,
            1 => {
                let projects: BTreeSet<&str> = self
                    .covered
                    .iter()
                    .filter_map(|d| d.rsplit_once('.').map(|(p, _)| p))
                    .collect();
                projects.len() == 1
                    && self
                        .covered
                        .iter()
                        .any(|d| d.rsplit_once('.').is_some_and(|(_, n)| n == dataset[0]))
            }
            _ => self
                .covered
                .contains(&dataset[dataset.len() - 2..].join(".")),
        }
    }

    /// Whether the snapshot shows that the table a reference names does not exist: it covers the
    /// table's dataset and does not list the table.
    pub fn is_missing(
        &self,
        reference: &str,
        default_project: &str,
        default_dataset: &str,
    ) -> bool {
        self.covers(reference, default_project, default_dataset)
            && self
                .resolve(reference, default_project, default_dataset)
                .is_none()
            && !self.has_tail_match(reference, default_project, default_dataset)
    }

    /// A partial name several listed tables end with is not missing, only ambiguous.
    fn has_tail_match(&self, reference: &str, project: &str, dataset: &str) -> bool {
        let Some(parts) = qualified(reference, project, dataset) else {
            return false;
        };
        parts.len() < 3
            && self
                .by_tail
                .get(&parts.join(".").to_lowercase())
                .is_some_and(|keys| !keys.is_empty())
    }
}

/// A reference's parts with the defaults applied; `None` when it names no table.
fn qualified(reference: &str, default_project: &str, default_dataset: &str) -> Option<Vec<String>> {
    let mut parts = split_reference(reference);
    if parts.is_empty() {
        return None;
    }
    if parts.len() == 1 {
        if default_dataset.is_empty() {
            return None;
        }
        parts.insert(0, default_dataset.to_string());
    }
    if parts.len() == 2 && !default_project.is_empty() {
        parts.insert(0, default_project.to_string());
    }
    if parts.len() > 3 {
        // `region-us.INFORMATION_SCHEMA.X` and other longer names are not tables of a dataset
        parts = parts.split_off(parts.len() - 3);
    }
    Some(parts)
}

// ------------------------------------------------------------------ reading exports

/// Read an `INFORMATION_SCHEMA.COLUMNS` (or `COLUMN_FIELD_PATHS`) export: a JSON array of rows,
/// JSON lines, or CSV with a header (by the `.csv` suffix). See
/// [`parse_information_schema_columns_str`] for the rows. The snapshot's source is the file name.
pub fn read_information_schema_columns(path: impl AsRef<Path>) -> Result<WarehouseSchema> {
    let path = path.as_ref();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let size = std::fs::metadata(path)?.len();
    if size > MAX_EXPORT_BYTES {
        return Err(PipelineError::Invalid(format!(
            "schema export {name} is larger than {MAX_EXPORT_BYTES} bytes"
        )));
    }
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| PipelineError::Invalid(format!("schema export {name} is not UTF-8 text")))?;
    parse_information_schema_columns_str(&text, &name)
}

/// Parse an `INFORMATION_SCHEMA.COLUMNS` export from text: a JSON array of rows, JSON lines, or
/// CSV with a header row. `source` labels errors and the snapshot; a name ending `.csv` means CSV,
/// `.json`/`.jsonl`/`.ndjson` JSON, and otherwise text not starting with `[` or `{` is CSV.
///
/// Each row needs `table_catalog` (project), `table_schema` (dataset), `table_name` and
/// `column_name`; `ordinal_position` orders the columns (the row order when absent) and
/// `data_type` is kept when present. Header names are matched case-insensitively and other
/// fields (`is_nullable`, ...) are ignored. Rows marked `is_system_defined` or `is_hidden` `YES`
/// (pseudo-columns a `SELECT *` does not return) are left out, and so are the nested-field rows of a
/// `COLUMN_FIELD_PATHS` export (a `field_path` other than the column name). Every dataset with a
/// row is covered (see [`WarehouseSchema::cover_dataset`] for empty ones).
///
/// ```
/// use kumosql_pipeline::loader::parse_information_schema_columns_str;
/// let csv = "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\n\
///            proj,raw,orders,amount,2,NUMERIC\n\
///            proj,raw,orders,order_id,1,INT64\n";
/// let snapshot = parse_information_schema_columns_str(csv, "columns.csv").unwrap();
/// let columns: Vec<&String> = snapshot.tables()["proj.raw.orders"].keys().collect();
/// assert_eq!(columns, ["order_id", "amount"]);
/// assert!(snapshot.is_missing("proj.raw.refunds", "", ""));
/// assert!(!snapshot.is_missing("proj.other.refunds", "", ""));
/// ```
pub fn parse_information_schema_columns_str(text: &str, source: &str) -> Result<WarehouseSchema> {
    let where_ = if source.trim().is_empty() {
        "schema export".to_string()
    } else {
        format!("schema export {source}")
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let trimmed = text.trim();
    let lower = source.to_ascii_lowercase();
    let csv = if lower.ends_with(".csv") {
        true
    } else if lower.ends_with(".json") || lower.ends_with(".jsonl") || lower.ends_with(".ndjson") {
        false
    } else {
        !(trimmed.starts_with('[') || trimmed.starts_with('{'))
    };
    let bad = |detail: String| {
        PipelineError::Invalid(format!(
            "{where_} is not an INFORMATION_SCHEMA.COLUMNS export (JSON, JSON lines or CSV): {}",
            detail
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect::<String>()
        ))
    };
    let mut rows: Vec<BTreeMap<String, String>> = Vec::new();
    if csv {
        let mut reader = csv::ReaderBuilder::new()
            .flexible(true)
            .from_reader(text.as_bytes());
        let headers: Vec<String> = reader
            .headers()
            .map_err(|e| bad(e.to_string()))?
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .collect();
        for record in reader.records() {
            let record = record.map_err(|e| bad(e.to_string()))?;
            rows.push(
                headers
                    .iter()
                    .zip(record.iter())
                    .map(|(h, v)| (h.clone(), v.to_string()))
                    .collect(),
            );
        }
    } else {
        let values: Vec<Value> = if trimmed.starts_with('[') {
            serde_json::from_str(trimmed).map_err(|e| bad(e.to_string()))?
        } else {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str::<Value>(l).map_err(|e| bad(e.to_string())))
                .collect::<Result<Vec<_>>>()?
        };
        for value in values {
            let Value::Object(map) = value else {
                return Err(bad("a row is not an object".into()));
            };
            rows.push(
                map.into_iter()
                    .filter_map(|(k, v)| {
                        let text = match v {
                            Value::String(s) => s,
                            Value::Number(n) => n.to_string(),
                            Value::Bool(b) => b.to_string(),
                            _ => return None,
                        };
                        Some((k.trim().to_ascii_lowercase(), text))
                    })
                    .collect(),
            );
        }
    }

    // (project, dataset, table) -> (ordinal, row index, column, type)
    type Table = (String, String, String);
    type Column = (i64, usize, String, String);
    let mut found: BTreeMap<Table, Vec<Column>> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        let field = |name: &str| row.get(name).map(|v| v.trim()).unwrap_or("");
        let required = ["table_catalog", "table_schema", "table_name", "column_name"];
        if let Some(missing) = required.iter().find(|name| field(name).is_empty()) {
            return Err(PipelineError::Invalid(format!(
                "{where_}: row {} has no {missing} (each row needs table_catalog, table_schema, table_name and column_name)",
                index + 1
            )));
        }
        let yes = |name: &str| field(name).eq_ignore_ascii_case("yes");
        if yes("is_system_defined") || yes("is_hidden") {
            continue;
        }
        let column = field("column_name");
        let path = field("field_path");
        if !path.is_empty() && !path.eq_ignore_ascii_case(column) {
            continue;
        }
        let ordinal = field("ordinal_position").parse::<i64>().unwrap_or(i64::MAX);
        found
            .entry((
                field("table_catalog").to_string(),
                field("table_schema").to_string(),
                field("table_name").to_string(),
            ))
            .or_default()
            .push((
                ordinal,
                index,
                column.to_string(),
                field("data_type").to_string(),
            ));
    }
    let mut out = WarehouseSchema::new().with_source(source);
    for ((project, dataset, table), mut columns) in found {
        columns.sort();
        let mut ordered: IndexMap<String, String> = IndexMap::new();
        for (_, _, name, kind) in columns {
            if !ordered.keys().any(|k| k.eq_ignore_ascii_case(&name)) {
                ordered.insert(name, kind);
            }
        }
        out.insert_table(format!("{project}.{dataset}.{table}"), ordered);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> WarehouseSchema {
        let rows = r#"[
            {"table_catalog": "p", "table_schema": "raw", "table_name": "orders", "column_name": "amount", "ordinal_position": 2, "data_type": "NUMERIC"},
            {"table_catalog": "p", "table_schema": "raw", "table_name": "orders", "column_name": "id", "ordinal_position": "1", "data_type": "INT64"},
            {"table_catalog": "p", "table_schema": "raw", "table_name": "orders", "column_name": "_PARTITIONTIME", "ordinal_position": 3, "is_system_defined": "YES"},
            {"table_catalog": "q", "table_schema": "raw", "table_name": "orders", "column_name": "id", "ordinal_position": 1}
        ]"#;
        parse_information_schema_columns_str(rows, "cols.json").unwrap()
    }

    #[test]
    fn rows_are_ordered_and_pseudo_columns_left_out() {
        let s = snapshot();
        let cols: Vec<&String> = s.tables()["p.raw.orders"].keys().collect();
        assert_eq!(cols, ["id", "amount"]);
        assert_eq!(s.tables()["p.raw.orders"]["amount"], "NUMERIC");
        assert_eq!(s.datasets().iter().collect::<Vec<_>>(), ["p.raw", "q.raw"]);
        assert_eq!(s.source(), "cols.json");
    }

    #[test]
    fn partial_names_resolve_only_when_unambiguous() {
        let s = snapshot();
        assert_eq!(s.resolve("`P.RAW.ORDERS`", "", ""), Some("p.raw.orders"));
        assert_eq!(s.resolve("raw.orders", "", ""), None, "two projects");
        assert_eq!(s.resolve("raw.orders", "q", ""), Some("q.raw.orders"));
        assert_eq!(s.resolve("orders", "p", "raw"), Some("p.raw.orders"));
        assert_eq!(s.resolve("orders", "", ""), None);
        assert_eq!(
            s.resolve("p.raw.orders$20260101", "", ""),
            Some("p.raw.orders")
        );
    }

    #[test]
    fn missing_needs_a_covered_dataset() {
        let mut s = snapshot();
        assert!(s.is_missing("p.raw.gone", "", ""));
        assert!(!s.is_missing("p.staging.gone", "", ""), "not covered");
        assert!(!s.is_missing("raw.gone", "", ""), "two projects cover raw");
        assert!(s.is_missing("raw.gone", "p", ""));
        assert!(!s.is_missing("p.raw.events_*", "", ""));
        assert!(!s.is_missing("p.raw.orders", "", ""));
        assert!(!s.is_missing("p.raw.INFORMATION_SCHEMA.TABLES", "", ""));
        s.cover_dataset("p.staging");
        assert!(s.is_missing("p.staging.gone", "", ""));
    }

    #[test]
    fn field_path_exports_keep_top_level_columns() {
        let jsonl = "{\"table_catalog\":\"p\",\"table_schema\":\"d\",\"table_name\":\"t\",\"column_name\":\"s\",\"field_path\":\"s\",\"data_type\":\"STRUCT<a INT64>\"}\n\
                     {\"table_catalog\":\"p\",\"table_schema\":\"d\",\"table_name\":\"t\",\"column_name\":\"s\",\"field_path\":\"s.a\",\"data_type\":\"INT64\"}\n\
                     {\"table_catalog\":\"p\",\"table_schema\":\"d\",\"table_name\":\"t\",\"column_name\":\"x\",\"field_path\":\"x\",\"data_type\":\"STRING\"}\n";
        let s = parse_information_schema_columns_str(jsonl, "paths.jsonl").unwrap();
        let cols: Vec<&String> = s.tables()["p.d.t"].keys().collect();
        assert_eq!(cols, ["s", "x"]);
    }

    #[test]
    fn rows_without_a_table_name_are_rejected() {
        let err = parse_information_schema_columns_str(
            "table_catalog,table_schema,column_name\np,d,x\n",
            "bad.csv",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("table_name") && err.contains("row 1"), "{err}");
        assert!(parse_information_schema_columns_str("[1]", "x.json").is_err());
    }

    #[test]
    fn serde_round_trip_rebuilds_the_index() {
        let s = snapshot().with_captured_at("2026-12-01T00:00:00Z");
        let json = serde_json::to_string(&s).unwrap();
        let back: WarehouseSchema = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.resolve("p.raw.orders", "", ""), Some("p.raw.orders"));
        assert_eq!(back.captured_at(), Some("2026-12-01T00:00:00Z"));
    }
}
