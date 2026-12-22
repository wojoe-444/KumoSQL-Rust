//! A table schema file with nested records, read offline.
//!
//! Supported shapes (in JSON or YAML):
//!
//! - Nested table map: `{ "ds.orders": { "fields": [...] } }`, where each table object may use
//!   `fields`, `columns`, `schema: { fields: [...] }`, `schema: [...]`, or map straight to its
//!   field list.
//! - Wrapper object `{ "tables": { ... } }` (nested table map) or
//!   `{ "tables": [ { "table"|"table_name"|"name"|"id"|"tableReference": ..., "fields"|"columns"|"schema": [...] } ] }`.
//! - BigQuery `bq show --format=prettyjson` / Tables API metadata: a single object with
//!   `tableReference` (`projectId`, `datasetId`, `tableId`) and `schema.fields`, or an array of
//!   such objects.
//! - Column map: `{ "ds.orders": { "columns": { "order_id": {"type": "STRING", "mode":
//!   "REQUIRED"}, ... } } }`, each column keyed by its name, holding an object (`type`, `mode`,
//!   nested `fields` as a map or a list; other keys such as `description` are ignored) or a type
//!   name. Columns keep the order of the file. Recognized only when no other shape reads the
//!   document; see [`column_map_reason`] for its errors.
//! - Wrapper object `{ "rows": [...] }` or `{ "columns": [...] }` containing flat
//!   `INFORMATION_SCHEMA.COLUMNS` row objects.
//! - `CREATE TABLE` DDL statements.
//! - Flat [`kumosql_types::SchemaSnapshot`] (`INFORMATION_SCHEMA.COLUMNS` rows as CSV, JSON lines,
//!   or a JSON array).
//!
//! ```text
//! {
//!   "ds.orders": {"fields": [
//!     {"name": "order_id", "type": "INT64"},
//!     {"name": "customer", "type": "RECORD", "fields": [
//!       {"name": "id", "type": "INT64"},
//!       {"name": "address", "type": "RECORD", "mode": "NULLABLE", "fields": [{"name": "city", "type": "STRING"}]}
//!     ]},
//!     "note"
//!   ]}
//! }
//! ```
//!
//! A field may be a bare name (type unknown), `column_name` and `column` are accepted for `name`,
//! and `data_type` is accepted for `type`. Table lookups take any spelling (`proj.ds.t`, `ds.t`,
//! `t`, backticks allowed), case-insensitively, and refuse a bare name two tables share. Nothing
//! is fetched or written.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_sql::ast::{ColumnDef, CreateTable, DataType, Statement, StructField, TableConstraint};
use kumosql_sql::printer::data_type_to_sql;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PipelineError, Result};

mod column_map;

pub use column_map::column_map_reason;

/// A schema file larger than this is refused, not read.
pub const MAX_BYTES: u64 = 200_000_000;

/// One field of a table or record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaField {
    pub name: String,
    /// The type as written (`INT64`, `RECORD`, `STRUCT<a INT64>`); `None` when the file gives none.
    #[serde(rename = "type")]
    pub field_type: Option<String>,
    /// `NULLABLE`, `REQUIRED` or `REPEATED`, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The fields of a record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<SchemaField>,
    /// The `DEFAULT` expression of a top-level column as SQL, when the file states one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl SchemaField {
    /// Whether the field is a record (`RECORD`/`STRUCT`, or it has fields of its own).
    pub fn is_record(&self) -> bool {
        !self.fields.is_empty()
            || self.field_type.as_deref().is_some_and(|t| {
                let t = t.trim().to_ascii_uppercase();
                t == "RECORD" || t.starts_with("STRUCT")
            })
    }

    /// Whether the field is `REPEATED` (or an `ARRAY<...>` type).
    pub fn is_repeated(&self) -> bool {
        self.mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("repeated"))
            || self
                .field_type
                .as_deref()
                .is_some_and(|t| t.trim().to_ascii_uppercase().starts_with("ARRAY"))
    }

    /// The child field named `name`, case-insensitively.
    pub fn child(&self, name: &str) -> Option<&SchemaField> {
        find(&self.fields, name)
    }
}

fn find<'f>(fields: &'f [SchemaField], name: &str) -> Option<&'f SchemaField> {
    let name = name.trim_matches('`');
    fields
        .iter()
        .find(|f| kumosql_core::names::same(&f.name, name))
}

/// Where a field path stops when it does not resolve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathMiss {
    /// The part of the path that resolved.
    pub resolved: Vec<String>,
    /// The part that did not.
    pub missing: String,
    /// `no_such_field`, `not_a_record`, or `record_fields_unknown`: the path goes into a field
    /// whose children the file does not list (a `STRUCT<...>` or `ARRAY<STRUCT<...>>` type, a
    /// `RECORD` without `fields`, a bare name of unknown type), which is not a miss.
    pub reason: String,
}

/// Where a table's column list came from.
///
/// Only `snapshot` and `inferred_from_usage` are recorded in a [`SchemaFile`]; a table with no
/// record is `declared` (a table map, table metadata or `CREATE TABLE` DDL a person wrote).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnSource {
    /// Written as the table's schema.
    Declared,
    /// Read from an `INFORMATION_SCHEMA.COLUMNS` export of the warehouse (CSV, JSON array or
    /// JSON lines): complete as of the export.
    Snapshot,
    /// Derived from the columns the project's queries read. Never complete: the table may have
    /// more columns than any query names.
    InferredFromUsage,
}

impl ColumnSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnSource::Declared => "declared",
            ColumnSource::Snapshot => "snapshot",
            ColumnSource::InferredFromUsage => "inferred_from_usage",
        }
    }

    /// Whether a column list of this source lists every column of the table.
    pub fn is_complete(self) -> bool {
        !matches!(self, ColumnSource::InferredFromUsage)
    }

    fn parse(text: &str) -> Option<ColumnSource> {
        match text.trim().to_ascii_lowercase().as_str() {
            "declared" => Some(ColumnSource::Declared),
            "snapshot" => Some(ColumnSource::Snapshot),
            "inferred_from_usage" => Some(ColumnSource::InferredFromUsage),
            _ => None,
        }
    }
}

/// The tables of a schema file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaFile {
    /// Every table by its lower-case name, backticks removed.
    pub tables: BTreeMap<String, Vec<SchemaField>>,
    /// Where each table that is not `declared` got its columns (keyed like `tables`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub column_sources: BTreeMap<String, ColumnSource>,
}

/// Schema and constraints extracted from `CREATE TABLE` DDL statements.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DdlSchema {
    pub schema: SchemaFile,
    /// Table key (lowercase, backticks removed) -> primary/unique key column lists.
    pub unique_keys: BTreeMap<String, Vec<Vec<String>>>,
    /// Table key (lowercase, backticks removed) -> `NOT NULL` column names.
    pub not_null: BTreeMap<String, Vec<String>>,
}

impl SchemaFile {
    /// Read a schema file (JSON, YAML, `CREATE TABLE` DDL, or `INFORMATION_SCHEMA.COLUMNS`
    /// snapshot).
    pub fn load(path: impl AsRef<Path>) -> Result<SchemaFile> {
        let path = path.as_ref();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "schema file".into());
        let meta = kumosql_core::fs_paths::metadata(path)?;
        if meta.len() > MAX_BYTES {
            return Err(PipelineError::Invalid(format!(
                "schema file {name} is {} bytes, over the {MAX_BYTES}-byte limit",
                meta.len()
            )));
        }
        let text = kumosql_core::fs_paths::read_to_string(path)
            .map_err(|_| PipelineError::Invalid(format!("schema file {name}: not UTF-8 text")))?;
        SchemaFile::parse(&text, &name)
    }

    /// Parse `CREATE TABLE` DDL statements into a [`SchemaFile`].
    pub fn parse_ddl(sql: &str) -> Result<SchemaFile> {
        parse_ddl_schema(sql).map(|ddl| ddl.schema)
    }

    /// Convert this schema file into a flat [`kumosql_types::SchemaSnapshot`] for checks that
    /// consume column lists by table name.
    pub fn to_snapshot(&self, source: &str) -> kumosql_types::SchemaSnapshot {
        let mut tables = indexmap::IndexMap::new();
        for (key, fields) in &self.tables {
            let parts: Vec<&str> = key.split('.').collect();
            let (catalog, schema, table) = match parts.as_slice() {
                [c, s, t] => (*c, *s, *t),
                [s, t] => ("", *s, *t),
                [t] => ("", "", *t),
                _ => ("", "", key.as_str()),
            };
            let cols = fields
                .iter()
                .map(|f| kumosql_types::SnapshotColumn {
                    catalog: catalog.to_string(),
                    schema: schema.to_string(),
                    table: table.to_string(),
                    column: f.name.clone(),
                    data_type: f.field_type.clone().unwrap_or_default(),
                    is_nullable: f
                        .mode
                        .as_deref()
                        .map(|m| !m.eq_ignore_ascii_case("REQUIRED")),
                    is_partitioning: None,
                    clustering_position: None,
                    require_partition_filter: None,
                    column_default: f.default.clone(),
                })
                .collect();
            tables.insert(key.to_ascii_lowercase(), cols);
        }
        kumosql_types::SchemaSnapshot::from_tables(source.to_string(), tables)
    }

    /// Parse schema text (see [`SchemaFile::load`]); `source` names it in errors.
    pub fn parse(text: &str, source: &str) -> Result<SchemaFile> {
        let trimmed = text.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            return Err(PipelineError::Invalid(format!(
                "{source}: the file is empty"
            )));
        }
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(schema) = parse_value(&value, source)? {
                    return Ok(schema);
                }
            }
        }
        let looks_ddl = looks_like_create_table(trimmed);
        let ddl_err = if looks_ddl {
            match SchemaFile::parse_ddl(trimmed) {
                Ok(schema) => return Ok(schema),
                Err(err) => Some(err),
            }
        } else {
            None
        };
        match kumosql_types::parse_schema_snapshot(trimmed, None, source, None) {
            Ok(snapshot) => Ok(snapshot_to_schema_file(snapshot)),
            Err(snapshot_err) => {
                if let Some(err) = ddl_err {
                    return Err(err);
                }
                if let Some(schema) = column_map::parse(trimmed, source)? {
                    return Ok(schema);
                }
                match serde_yaml::from_str::<Value>(trimmed) {
                    Ok(value) => {
                        if let Some(schema) = parse_value(&value, source)? {
                            return Ok(schema);
                        }
                        if kumosql_core::paths::has_extension(source, &["yaml", "yml"]) {
                            return Err(PipelineError::Invalid(format!(
                                "{source}: YAML document is not a recognized schema shape"
                            )));
                        }
                    }
                    Err(yaml_err)
                        if kumosql_core::paths::has_extension(source, &["yaml", "yml"]) =>
                    {
                        return Err(PipelineError::Invalid(yaml_error_message(
                            source, &yaml_err,
                        )));
                    }
                    Err(_) => {}
                }
                Err(PipelineError::Invalid(snapshot_err.to_string()))
            }
        }
    }

    /// From tables and fields already in hand.
    pub fn from_tables(tables: impl IntoIterator<Item = (String, Vec<SchemaField>)>) -> Self {
        SchemaFile {
            tables: tables
                .into_iter()
                .map(|(k, v)| (normalize(&k), v))
                .collect(),
            ..SchemaFile::default()
        }
    }

    /// Record where the columns of `table` came from (see [`ColumnSource`]).
    pub fn with_column_source(mut self, table: &str, source: ColumnSource) -> Self {
        let key = normalize(table);
        if source == ColumnSource::Declared {
            self.column_sources.remove(&key);
        } else {
            self.column_sources.insert(key, source);
        }
        self
    }

    /// The top-level columns of every table as a loader source schema (column -> type as
    /// written, empty when unknown), so a project loaded with it can expand `SELECT *` over
    /// declared tables. A record stays one column. A table whose columns were inferred from usage is
    /// left out: its list is partial, and a loader would expand a star to it.
    pub fn to_source_schema(&self) -> crate::types::SourceSchema {
        self.tables
            .iter()
            .filter(|(table, _)| {
                self.column_sources
                    .get(*table)
                    .is_none_or(|source| source.is_complete())
            })
            .map(|(table, fields)| {
                (
                    table.clone(),
                    fields
                        .iter()
                        .map(|f| (f.name.clone(), f.field_type.clone().unwrap_or_default()))
                        .collect(),
                )
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Where the columns of the table spelled `name` came from, `None` when the file lists no
    /// such table.
    pub fn column_source(&self, name: &str) -> Option<ColumnSource> {
        let key = self.resolve(name)?;
        Some(
            self.column_sources
                .get(key)
                .copied()
                .unwrap_or(ColumnSource::Declared),
        )
    }

    /// A copy without the tables whose columns were inferred from usage. Those lists are
    /// partial, so nothing that needs a table's whole column list (a `SELECT *` expansion, the
    /// prover's "exactly its declared columns") may read them.
    pub fn complete(&self) -> SchemaFile {
        let keep = |k: &String| {
            self.column_sources
                .get(k)
                .is_none_or(|source| source.is_complete())
        };
        SchemaFile {
            tables: self
                .tables
                .iter()
                .filter(|(k, _)| keep(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            column_sources: self
                .column_sources
                .iter()
                .filter(|(k, _)| keep(k))
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
        }
    }

    /// Whether any table's columns were inferred from usage.
    pub fn has_inferred(&self) -> bool {
        self.column_sources
            .values()
            .any(|source| !source.is_complete())
    }

    /// The key a spelling finds: the exact name, else the one table whose name ends with it;
    /// `None` when there is none or the spelling is ambiguous.
    pub fn resolve(&self, name: &str) -> Option<&str> {
        kumosql_core::names::resolve_table(
            name,
            |key| self.tables.get_key_value(key).map(|(k, _)| k),
            self.tables.keys(),
        )
    }

    /// The top-level fields of the table spelled `name`.
    pub fn fields(&self, name: &str) -> Option<&[SchemaField]> {
        let key = self.resolve(name)?;
        self.tables.get(key).map(Vec::as_slice)
    }

    /// Follow `path` (`["customer", "address", "city"]`) through the records of a table.
    pub fn field_path(
        &self,
        table: &str,
        path: &[&str],
    ) -> Option<std::result::Result<&SchemaField, PathMiss>> {
        let fields = self.fields(table)?;
        Some(walk(fields, path))
    }
}

/// Follow `path` through `fields` and their records.
pub fn walk<'f>(
    fields: &'f [SchemaField],
    path: &[&str],
) -> std::result::Result<&'f SchemaField, PathMiss> {
    let mut level = fields;
    let mut resolved: Vec<String> = Vec::new();
    let mut current: Option<&SchemaField> = None;
    for part in path {
        if let Some(field) = current {
            if field.fields.is_empty() && children_unlisted(field) {
                return Err(PathMiss {
                    resolved,
                    missing: (*part).to_string(),
                    reason: "record_fields_unknown".into(),
                });
            }
            if !field.is_record() {
                return Err(PathMiss {
                    resolved,
                    missing: (*part).to_string(),
                    reason: "not_a_record".into(),
                });
            }
            level = &field.fields;
        }
        match find(level, part) {
            Some(f) => {
                resolved.push(f.name.clone());
                current = Some(f);
            }
            None => {
                return Err(PathMiss {
                    resolved,
                    missing: (*part).to_string(),
                    reason: "no_such_field".into(),
                })
            }
        }
    }
    current.ok_or(PathMiss {
        resolved: Vec::new(),
        missing: String::new(),
        reason: "no_such_field".into(),
    })
}

/// Whether a field without listed children may still have some: a record type, an array of
/// records, or no type at all.
fn children_unlisted(field: &SchemaField) -> bool {
    let Some(t) = field.field_type.as_deref() else {
        return true;
    };
    let t: String = t
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    field.is_record() || t.starts_with("ARRAY<STRUCT") || t.starts_with("ARRAY<RECORD")
}

fn normalize(name: &str) -> String {
    kumosql_core::names::fold(name.replace('`', "").trim())
}

fn starts_with_create_table(text: &str) -> bool {
    let tokens = kumosql_sql::scripts::lex(text);
    if tokens.first().is_none_or(|t| t.up() != "CREATE") {
        return false;
    }
    for tok in tokens.iter().skip(1) {
        match tok.up().as_str() {
            "OR" | "REPLACE" | "EXTERNAL" | "SNAPSHOT" => {}
            "TABLE" => return true,
            _ => return false,
        }
    }
    false
}

pub(crate) fn looks_like_create_table(text: &str) -> bool {
    kumosql_sql::scripts::split_script(text)
        .iter()
        .any(|stmt| starts_with_create_table(&stmt.text))
}

fn struct_field_to_schema_field(field: &StructField) -> SchemaField {
    let name = field
        .name
        .as_ref()
        .map(|id| id.value.clone())
        .unwrap_or_default();
    build_schema_field(name, &field.data_type, field.not_null)
}

pub(crate) fn column_def_to_schema_field(col: &ColumnDef) -> SchemaField {
    SchemaField {
        default: col
            .default
            .as_ref()
            .map(kumosql_sql::expr_to_sql)
            .and_then(stated_default),
        ..build_schema_field(col.name.value.clone(), &col.data_type, col.not_null)
    }
}

/// A `DEFAULT` expression; `NULL` is what a column without one gets.
fn stated_default(sql: String) -> Option<String> {
    let text = sql.trim();
    (!text.is_empty() && !text.eq_ignore_ascii_case("null")).then(|| text.to_string())
}

fn build_schema_field(name: String, data_type: &DataType, not_null: bool) -> SchemaField {
    let field_type = Some(data_type_to_sql(data_type));
    match data_type {
        DataType::Struct(fields) => SchemaField {
            name,
            field_type,
            mode: not_null.then(|| "REQUIRED".to_string()),
            fields: fields.iter().map(struct_field_to_schema_field).collect(),
            default: None,
        },
        DataType::Array(inner) => {
            let fields = match inner.as_ref() {
                DataType::Struct(fields) => {
                    fields.iter().map(struct_field_to_schema_field).collect()
                }
                _ => Vec::new(),
            };
            SchemaField {
                name,
                field_type,
                mode: Some("REPEATED".to_string()),
                fields,
                default: None,
            }
        }
        _ => SchemaField {
            name,
            field_type,
            mode: not_null.then(|| "REQUIRED".to_string()),
            fields: Vec::new(),
            default: None,
        },
    }
}

pub(crate) fn extract_ddl_constraints(ct: &CreateTable) -> (Vec<Vec<String>>, Vec<String>) {
    let mut unique_keys: Vec<Vec<String>> = Vec::new();
    let mut not_null: Vec<String> = Vec::new();
    for col in &ct.columns {
        if col.not_null
            && !not_null
                .iter()
                .any(|c| kumosql_core::names::same(c, &col.name.value))
        {
            not_null.push(col.name.value.clone());
        }
        if col.primary_key {
            let key = vec![col.name.value.clone()];
            if !unique_keys.contains(&key) {
                unique_keys.push(key);
            }
        }
    }
    for constraint in &ct.constraints {
        if let TableConstraint::PrimaryKey { columns, .. } = constraint {
            let key: Vec<String> = columns.iter().map(|c| c.value.clone()).collect();
            if !key.is_empty() && !unique_keys.contains(&key) {
                unique_keys.push(key);
            }
        }
    }
    (unique_keys, not_null)
}

/// Parse `CREATE TABLE (...)` DDL statements into a [`DdlSchema`] with schema fields,
/// primary keys, and `NOT NULL` column lists. Non-DDL statements and comments are ignored;
/// returns an error only if zero `CREATE TABLE (...)` definitions with columns are found (or if a
/// `CREATE TABLE` statement fails to parse).
pub fn parse_ddl_schema(sql: &str) -> Result<DdlSchema> {
    let mut tables: BTreeMap<String, Vec<SchemaField>> = BTreeMap::new();
    let mut unique_keys: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    let mut not_null: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for stmt in kumosql_sql::scripts::split_script(sql) {
        match kumosql_sql::parse_statement(&stmt.text) {
            Ok(Statement::CreateTable(ct)) if !ct.temporary && !ct.columns.is_empty() => {
                let key = normalize(&ct.name.dotted());
                if key.is_empty() {
                    continue;
                }
                let fields: Vec<SchemaField> =
                    ct.columns.iter().map(column_def_to_schema_field).collect();
                let (keys, nn) = extract_ddl_constraints(&ct);
                tables.insert(key.clone(), fields);
                if keys.is_empty() {
                    unique_keys.remove(&key);
                } else {
                    unique_keys.insert(key.clone(), keys);
                }
                if nn.is_empty() {
                    not_null.remove(&key);
                } else {
                    not_null.insert(key, nn);
                }
            }
            Ok(_) => {}
            Err(err) => {
                if starts_with_create_table(&stmt.text) {
                    return Err(PipelineError::Invalid(format!("DDL parse error: {err}")));
                }
            }
        }
    }

    if tables.is_empty() {
        return Err(PipelineError::Invalid(
            "no CREATE TABLE definitions with columns found in DDL".into(),
        ));
    }

    Ok(DdlSchema {
        schema: SchemaFile {
            tables,
            ..SchemaFile::default()
        },
        unique_keys,
        not_null,
    })
}

fn snapshot_to_schema_file(snapshot: kumosql_types::SchemaSnapshot) -> SchemaFile {
    let mut tables = BTreeMap::new();
    for (key, columns) in snapshot.tables() {
        let fields = columns
            .iter()
            .map(|c| SchemaField {
                name: c.column.clone(),
                field_type: Some(c.data_type.clone()),
                mode: None,
                fields: Vec::new(),
                default: c.column_default.clone(),
            })
            .collect();
        tables.insert(key.clone(), fields);
    }
    let column_sources = tables
        .keys()
        .map(|k| (k.clone(), ColumnSource::Snapshot))
        .collect();
    SchemaFile {
        tables,
        column_sources,
    }
}

fn yaml_error_message(source: &str, err: &serde_yaml::Error) -> String {
    let place = match err.location() {
        Some(loc) => format!(" (line {}, column {})", loc.line(), loc.column()),
        None => String::new(),
    };
    format!("{source}: not valid YAML{place}")
}

/// Interpret a parsed JSON or YAML value if it matches a structured schema shape.
/// Returns `Ok(None)` for shapes that should fall through to `INFORMATION_SCHEMA.COLUMNS` parsing.
fn parse_value(value: &Value, source: &str) -> Result<Option<SchemaFile>> {
    match value {
        Value::Object(map) => parse_object(map, source),
        Value::Array(items) => {
            if !items.is_empty()
                && (items
                    .iter()
                    .all(|v| v.as_object().is_some_and(is_table_entry))
                    || items
                        .iter()
                        .any(|v| v.as_object().is_some_and(has_table_reference)))
            {
                parse_table_array(items, source).map(Some)
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn parse_object(map: &serde_json::Map<String, Value>, source: &str) -> Result<Option<SchemaFile>> {
    if has_table_reference(map) {
        let (key, fields) = parse_table_entry(map, source)?;
        let mut tables = BTreeMap::new();
        tables.insert(key, fields);
        return Ok(Some(SchemaFile {
            tables,
            ..SchemaFile::default()
        }));
    }

    if let Some(tables_val) = map.get("tables") {
        match tables_val {
            Value::Array(items) => {
                let all_entries = !items.is_empty()
                    && items
                        .iter()
                        .all(|v| v.as_object().is_some_and(is_table_entry));
                let any_table_shape = items
                    .iter()
                    .any(|v| v.as_object().is_some_and(looks_like_table_object));
                if items.is_empty() || all_entries || any_table_shape || !is_nested_map(map) {
                    return parse_table_array(items, source).map(Some);
                }
            }
            Value::Object(inner) if !is_nested_map(map) => {
                if inner.is_empty() {
                    return Ok(Some(SchemaFile::default()));
                }
                if is_nested_map(inner) {
                    return nested(inner, source).map(Some);
                }
                return Err(PipelineError::Invalid(format!(
                    "{source}: table entries under \"tables\" must have a \"fields\", \"columns\", or \"schema\" list"
                )));
            }
            _ => {
                if !is_nested_map(map) {
                    return Err(PipelineError::Invalid(format!(
                        "{source}: \"tables\" must be an object or array"
                    )));
                }
            }
        }
    }

    if let Some(Value::Array(items)) = map.get("rows") {
        let row_like = items
            .iter()
            .any(|v| v.as_object().is_some_and(has_snapshot_table_col));
        if items.is_empty() || row_like || !is_nested_map(map) {
            return snapshot_from_rows(items, source).map(Some);
        }
    }

    if let Some(Value::Array(items)) = map.get("columns") {
        let empty_wrapper = map.len() == 1 && items.is_empty();
        let all_rows = !items.is_empty()
            && items
                .iter()
                .all(|v| v.as_object().is_some_and(looks_like_snapshot_row));
        if empty_wrapper || all_rows || !is_nested_map(map) {
            return snapshot_from_rows(items, source).map(Some);
        }
    }

    if is_nested_map(map) {
        return nested(map, source).map(Some);
    }

    Ok(None)
}

fn snapshot_from_rows(items: &[Value], source: &str) -> Result<SchemaFile> {
    if items.is_empty() {
        return Ok(SchemaFile::default());
    }
    let json = serde_json::to_string(items)
        .map_err(|_| PipelineError::Invalid(format!("{source}: cannot read snapshot row list")))?;
    let snapshot = kumosql_types::parse_schema_snapshot(
        &json,
        Some(kumosql_types::SnapshotFormat::Json),
        source,
        None,
    )
    .map_err(|e| PipelineError::Invalid(e.to_string()))?;
    Ok(snapshot_to_schema_file(snapshot))
}

fn has_scalar_alias(map: &serde_json::Map<String, Value>, aliases: &[&str]) -> bool {
    map.iter().any(|(k, v)| {
        let lower = k.trim().to_ascii_lowercase();
        aliases.contains(&lower.as_str()) && !matches!(v, Value::Array(_) | Value::Object(_))
    })
}

fn has_snapshot_table_col(map: &serde_json::Map<String, Value>) -> bool {
    has_scalar_alias(map, &["table_name", "table", "table_id"])
}

fn looks_like_snapshot_row(map: &serde_json::Map<String, Value>) -> bool {
    has_snapshot_table_col(map)
        && has_scalar_alias(map, &["column_name", "column"])
        && has_scalar_alias(map, &["data_type", "type"])
}

fn has_table_reference(map: &serde_json::Map<String, Value>) -> bool {
    map.get("tableReference")
        .and_then(Value::as_object)
        .is_some_and(|tr| {
            !(tr.contains_key("fields") || tr.contains_key("columns") || tr.contains_key("schema"))
                && (tr.contains_key("tableId")
                    || tr.contains_key("datasetId")
                    || tr.contains_key("projectId"))
        })
}

fn is_record_field(map: &serde_json::Map<String, Value>) -> bool {
    map.get("type")
        .or_else(|| map.get("data_type"))
        .and_then(Value::as_str)
        .is_some_and(|t| {
            let t = t.trim().to_ascii_uppercase();
            t == "RECORD" || t.starts_with("STRUCT") || t.starts_with("ARRAY")
        })
}

fn looks_like_table_object(map: &serde_json::Map<String, Value>) -> bool {
    has_table_reference(map)
        || map.contains_key("table")
        || map.contains_key("table_name")
        || matches!(map.get("columns"), Some(Value::Array(_)))
        || matches!(map.get("schema"), Some(Value::Object(_) | Value::Array(_)))
        || (matches!(map.get("fields"), Some(Value::Array(_)))
            && (map.contains_key("name") || map.contains_key("id"))
            && !is_record_field(map))
}

fn is_table_entry(map: &serde_json::Map<String, Value>) -> bool {
    if extract_table_field_list(map).is_none() {
        return false;
    }
    if has_table_reference(map) {
        return table_ref_name(map).is_some();
    }
    let has_explicit_table_key = non_empty_str(map, "table").is_some()
        || non_empty_str(map, "table_name").is_some()
        || matches!(map.get("columns"), Some(Value::Array(_)))
        || matches!(map.get("schema"), Some(Value::Object(_) | Value::Array(_)));
    if !has_explicit_table_key && is_record_field(map) {
        return false;
    }
    table_entry_name(map).is_some()
}

fn non_empty_str<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn table_ref_name(map: &serde_json::Map<String, Value>) -> Option<String> {
    let tr = map.get("tableReference")?.as_object()?;
    let table = non_empty_str(tr, "tableId")?;
    let mut parts = Vec::with_capacity(3);
    if let Some(project) = non_empty_str(tr, "projectId") {
        parts.push(project);
    }
    if let Some(dataset) = non_empty_str(tr, "datasetId") {
        parts.push(dataset);
    }
    parts.push(table);
    Some(parts.join("."))
}

fn table_entry_name(map: &serde_json::Map<String, Value>) -> Option<String> {
    if map.contains_key("tableReference") {
        return table_ref_name(map);
    }
    let (raw, from_id) = if let Some(s) = non_empty_str(map, "table") {
        (s.to_string(), false)
    } else if let Some(s) = non_empty_str(map, "table_name") {
        (s.to_string(), false)
    } else if let Some(s) = non_empty_str(map, "name") {
        (s.to_string(), false)
    } else {
        let s = non_empty_str(map, "id")?;
        // BigQuery Tables API `id` uses `project:dataset.table`.
        (s.replace(':', "."), true)
    };
    if !from_id && !raw.contains('.') {
        let dataset = non_empty_str(map, "table_schema")
            .or_else(|| non_empty_str(map, "dataset"))
            .or_else(|| non_empty_str(map, "dataset_id"))
            .or_else(|| non_empty_str(map, "schema"));
        let project = non_empty_str(map, "table_catalog")
            .or_else(|| non_empty_str(map, "project"))
            .or_else(|| non_empty_str(map, "project_id"));
        let mut parts = Vec::with_capacity(3);
        if let Some(p) = project {
            parts.push(p);
        }
        if let Some(d) = dataset {
            parts.push(d);
        }
        parts.push(&raw);
        return Some(parts.join("."));
    }
    Some(raw)
}

fn parse_table_array(items: &[Value], source: &str) -> Result<SchemaFile> {
    let mut tables = BTreeMap::new();
    let mut column_sources = BTreeMap::new();
    for item in items {
        let map = item.as_object().ok_or_else(|| {
            PipelineError::Invalid(format!(
                "{source}: each entry in \"tables\" must be an object"
            ))
        })?;
        let (key, fields) = parse_table_entry(map, source)?;
        if is_sql_snapshot_key(&key) || is_sql_select_entry(map) {
            continue;
        }
        if let Some(kind) = table_column_source(map, source)? {
            column_sources.insert(key.clone(), kind);
        }
        tables.insert(key, fields);
    }
    Ok(SchemaFile {
        tables,
        column_sources,
    })
}

fn parse_table_entry(
    map: &serde_json::Map<String, Value>,
    source: &str,
) -> Result<(String, Vec<SchemaField>)> {
    let raw_name = if has_table_reference(map) {
        table_ref_name(map).ok_or_else(|| {
            PipelineError::Invalid(format!(
                "{source}: tableReference is missing a non-empty \"tableId\""
            ))
        })?
    } else {
        table_entry_name(map).ok_or_else(|| {
            PipelineError::Invalid(format!("{source}: a table entry is missing a table name"))
        })?
    };
    let key = normalize(&raw_name);
    if key.is_empty() {
        return Err(PipelineError::Invalid(format!(
            "{source}: a table entry has an empty table name"
        )));
    }
    let list = extract_table_field_list(map).ok_or_else(|| {
        PipelineError::Invalid(format!(
            "{source}: table entry has no \"fields\", \"columns\", or \"schema\" list"
        ))
    })?;
    let fields = field_list(list, source, &key, 0)?;
    Ok((key, fields))
}

fn extract_table_field_list(map: &serde_json::Map<String, Value>) -> Option<&[Value]> {
    if let Some(Value::Array(fields)) = map.get("fields") {
        return Some(fields);
    }
    if let Some(Value::Array(cols)) = map.get("columns") {
        return Some(cols);
    }
    match map.get("schema") {
        Some(Value::Array(fields)) => Some(fields),
        Some(Value::Object(schema_obj)) => match schema_obj.get("fields") {
            Some(Value::Array(fields)) => Some(fields),
            _ => match schema_obj.get("columns") {
                Some(Value::Array(cols)) => Some(cols),
                _ => None,
            },
        },
        _ => None,
    }
}

/// Whether an object reads as `{table: {fields|columns|schema: ...}}` or `{table: [...]}`.
fn is_nested_map(map: &serde_json::Map<String, Value>) -> bool {
    !map.is_empty()
        && map.values().all(|v| match v {
            Value::Array(_) => true,
            Value::Object(o) => extract_table_field_list(o).is_some(),
            _ => false,
        })
}

fn nested(map: &serde_json::Map<String, Value>, source: &str) -> Result<SchemaFile> {
    let mut tables = BTreeMap::new();
    let mut column_sources = BTreeMap::new();
    for (table, value) in map {
        if is_sql_snapshot_key(table) {
            continue;
        }
        if let Value::Object(o) = value {
            if is_sql_select_entry(o) {
                continue;
            }
        }
        let list = match value {
            Value::Array(a) => a.as_slice(),
            Value::Object(o) => extract_table_field_list(o).expect("checked"),
            _ => unreachable!("checked"),
        };
        let fields = field_list(list, source, table, 0)?;
        let key = normalize(table);
        if let Value::Object(o) = value {
            if let Some(kind) = table_column_source(o, source)? {
                column_sources.insert(key.clone(), kind);
            }
        }
        tables.insert(key, fields);
    }
    Ok(SchemaFile {
        tables,
        column_sources,
    })
}

/// Whether a schema snapshot key is a Malloy `sql:<hash>` query entry.
pub(crate) fn is_sql_snapshot_key(key: &str) -> bool {
    normalize(key).starts_with("sql:")
}

/// Whether a schema snapshot entry is a Malloy `sql_select` object.
pub(crate) fn is_sql_select_entry(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("sql_select"))
}

/// Map a JSON field definition (including Malloy schema snapshot metadata such as `numberType`,
/// `rawType`, `elementTypeDef`, and nested `fields`) to a BigQuery type string.
///
/// Returns `None` when the object has neither `type` nor `data_type`.
pub(crate) fn resolve_field_type(
    obj: &serde_json::Map<String, Value>,
    depth: usize,
) -> Option<String> {
    let raw = obj
        .get("type")
        .or_else(|| obj.get("data_type"))
        .and_then(Value::as_str)?;
    Some(map_field_type(raw, obj, depth, false))
}

fn map_field_type(
    raw: &str,
    obj: &serde_json::Map<String, Value>,
    depth: usize,
    in_element: bool,
) -> String {
    if depth > 15 {
        return raw.to_string();
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "number" => map_number_type(obj, raw),
        "sql native" | "sql_native" => map_sql_native_type(obj, raw),
        "array" => map_array_type(obj, raw, depth),
        "record" | "struct" | "record_element" if in_element => format_struct_type(obj, depth),
        "string" if in_element => "STRING".to_string(),
        "boolean" | "bool" if in_element => "BOOL".to_string(),
        "date" if in_element => "DATE".to_string(),
        "timestamp" if in_element => "TIMESTAMP".to_string(),
        "datetime" if in_element => "DATETIME".to_string(),
        "time" if in_element => "TIME".to_string(),
        "bytes" if in_element => "BYTES".to_string(),
        "json" if in_element => "JSON".to_string(),
        "geography" if in_element => "GEOGRAPHY".to_string(),
        "numeric" | "decimal" if in_element => "NUMERIC".to_string(),
        "bignumeric" if in_element => "BIGNUMERIC".to_string(),
        "integer" | "int64" | "bigint" if in_element => "INT64".to_string(),
        "float" | "float64" | "double" if in_element => "FLOAT64".to_string(),
        _ => raw.to_string(),
    }
}

fn map_number_type(obj: &serde_json::Map<String, Value>, fallback: &str) -> String {
    match obj
        .get("numberType")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("bigint" | "integer" | "int64") => "INT64".to_string(),
        Some("float" | "float64" | "double") => "FLOAT64".to_string(),
        Some("decimal" | "numeric") => "NUMERIC".to_string(),
        Some("bignumeric") => "BIGNUMERIC".to_string(),
        _ => fallback.to_string(),
    }
}

fn map_sql_native_type(obj: &serde_json::Map<String, Value>, fallback: &str) -> String {
    let Some(raw_type) = obj.get("rawType").and_then(Value::as_str) else {
        return fallback.to_string();
    };
    let base = raw_type
        .split('(')
        .next()
        .unwrap_or(raw_type)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "datetime" => "DATETIME".to_string(),
        "time" => "TIME".to_string(),
        "date" => "DATE".to_string(),
        "timestamp" => "TIMESTAMP".to_string(),
        "bignumeric" => "BIGNUMERIC".to_string(),
        "numeric" | "decimal" => "NUMERIC".to_string(),
        "json" => "JSON".to_string(),
        "bytes" => "BYTES".to_string(),
        "geography" => "GEOGRAPHY".to_string(),
        "int64" | "integer" | "bigint" => "INT64".to_string(),
        "float64" | "float" | "double" => "FLOAT64".to_string(),
        "bool" | "boolean" => "BOOL".to_string(),
        "string" => "STRING".to_string(),
        "interval" => "INTERVAL".to_string(),
        _ => fallback.to_string(),
    }
}

fn map_array_type(obj: &serde_json::Map<String, Value>, raw: &str, depth: usize) -> String {
    if let Some(elem) = obj.get("elementTypeDef").and_then(Value::as_object) {
        let elem_raw = elem
            .get("type")
            .or_else(|| elem.get("data_type"))
            .and_then(Value::as_str);
        if let Some(elem_raw) = elem_raw {
            let lowered = elem_raw.trim().to_ascii_lowercase();
            let elem_type = if matches!(lowered.as_str(), "record" | "struct" | "record_element") {
                let fields_owner = if matches!(elem.get("fields"), Some(Value::Array(_))) {
                    elem
                } else {
                    obj
                };
                format_struct_type(fields_owner, depth + 1)
            } else {
                map_field_type(elem_raw, elem, depth + 1, true)
            };
            return format!("ARRAY<{elem_type}>");
        }
        if matches!(elem.get("fields"), Some(Value::Array(_))) {
            return format!("ARRAY<{}>", format_struct_type(elem, depth + 1));
        }
    }
    if matches!(obj.get("fields"), Some(Value::Array(_))) {
        return format!("ARRAY<{}>", format_struct_type(obj, depth + 1));
    }
    raw.to_string()
}

fn format_struct_type(owner: &serde_json::Map<String, Value>, depth: usize) -> String {
    if depth > 15 {
        return "STRUCT".to_string();
    }
    let Some(Value::Array(children)) = owner.get("fields") else {
        return "STRUCT".to_string();
    };
    let mut parts = Vec::with_capacity(children.len());
    for child in children {
        let Some(child_obj) = child.as_object() else {
            continue;
        };
        let Some(name) = non_empty_str(child_obj, "name")
            .or_else(|| non_empty_str(child_obj, "column_name"))
            .or_else(|| non_empty_str(child_obj, "column"))
        else {
            continue;
        };
        let child_type = child_obj
            .get("type")
            .or_else(|| child_obj.get("data_type"))
            .and_then(Value::as_str)
            .map(|raw| map_field_type(raw, child_obj, depth + 1, true));
        match child_type {
            Some(t) if !t.is_empty() => parts.push(format!("{name} {t}")),
            _ => parts.push(name.to_string()),
        }
    }
    if parts.is_empty() {
        "STRUCT".to_string()
    } else {
        format!("STRUCT<{}>", parts.join(", "))
    }
}

/// The optional `column_source` of a table object (`declared`, `snapshot` or
/// `inferred_from_usage`); `declared` is the default and is not recorded.
fn table_column_source(
    map: &serde_json::Map<String, Value>,
    source: &str,
) -> Result<Option<ColumnSource>> {
    let Some(value) = map.get("column_source") else {
        return Ok(None);
    };
    let kind = value
        .as_str()
        .and_then(ColumnSource::parse)
        .ok_or_else(|| {
            PipelineError::Invalid(format!(
                "{source}: \"column_source\" must be declared, snapshot or inferred_from_usage"
            ))
        })?;
    Ok((kind != ColumnSource::Declared).then_some(kind))
}

fn field_list(list: &[Value], source: &str, table: &str, depth: usize) -> Result<Vec<SchemaField>> {
    if depth > 15 {
        return Err(PipelineError::Invalid(format!(
            "{source}: records of table {table} nest more than 15 levels deep"
        )));
    }
    list.iter()
        .map(|item| match item {
            Value::String(name) => Ok(SchemaField {
                name: name.clone(),
                ..SchemaField::default()
            }),
            Value::Object(o) => {
                let name = non_empty_str(o, "name")
                    .or_else(|| non_empty_str(o, "column_name"))
                    .or_else(|| non_empty_str(o, "column"))
                    .ok_or_else(|| {
                        PipelineError::Invalid(format!(
                            "{source}: a field of table {table} has no \"name\", \"column_name\", or \"column\""
                        ))
                    })?;
                let field_type = resolve_field_type(o, depth);
                let mode = o.get("mode").and_then(Value::as_str).map(str::to_string);
                let fields = match o.get("fields") {
                    Some(Value::Array(children)) => field_list(children, source, table, depth + 1)?,
                    _ => match o
                        .get("elementTypeDef")
                        .and_then(Value::as_object)
                        .and_then(|elem| elem.get("fields"))
                    {
                        Some(Value::Array(children)) => {
                            field_list(children, source, table, depth + 1)?
                        }
                        _ => Vec::new(),
                    },
                };
                let default = [
                    "defaultValueExpression",
                    "default_value_expression",
                    "column_default",
                    "default",
                ]
                .iter()
                .find_map(|key| match o.get(*key)? {
                    Value::String(sql) => stated_default(sql.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                });
                Ok(SchemaField {
                    name: name.to_string(),
                    field_type,
                    mode,
                    fields,
                    default,
                })
            }
            _ => Err(PipelineError::Invalid(format!(
                "{source}: a field of table {table} is neither a name nor an object"
            ))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_records_and_spellings() {
        let text = r#"{"proj.ds.orders": {"fields": [
            {"name": "order_id", "type": "INT64"},
            {"name": "customer", "type": "RECORD", "fields": [
                {"name": "address", "type": "STRUCT", "fields": [{"name": "city", "type": "STRING"}]}
            ]},
            "note"
        ]}}"#;
        let schema = SchemaFile::parse(text, "s.json").unwrap();
        assert_eq!(schema.resolve("`ds.orders`"), Some("proj.ds.orders"));
        let city = schema
            .field_path("orders", &["CUSTOMER", "address", "city"])
            .unwrap()
            .unwrap();
        assert_eq!(city.field_type.as_deref(), Some("STRING"));
        let miss = schema
            .field_path("orders", &["order_id", "x"])
            .unwrap()
            .unwrap_err();
        assert_eq!(miss.reason, "not_a_record");
        let miss = schema
            .field_path("orders", &["customer", "zip"])
            .unwrap()
            .unwrap_err();
        assert_eq!(
            (miss.resolved, miss.reason.as_str()),
            (vec!["customer".to_string()], "no_such_field")
        );
        assert_eq!(schema.fields("orders").unwrap()[2].field_type, None);
    }

    #[test]
    fn column_defaults_are_read_from_every_format() {
        let ddl = "CREATE TABLE ds.t (a INT64 DEFAULT 1 + 1, b STRING DEFAULT NULL, c DATE);";
        let json = r#"{"ds.t": {"fields": [
            {"name": "a", "type": "INTEGER", "defaultValueExpression": "1 + 1"},
            {"name": "b", "type": "STRING", "defaultValueExpression": "NULL"},
            {"name": "c", "type": "DATE"}]}}"#;
        let csv = "table_schema,table_name,column_name,data_type,column_default\n\
                   ds,t,a,INT64,1 + 1\nds,t,b,STRING,NULL\nds,t,c,DATE,\n";
        for (text, name) in [(ddl, "s.sql"), (json, "s.json"), (csv, "s.csv")] {
            let schema = SchemaFile::parse(text, name).unwrap();
            let defaults: Vec<Option<&str>> = schema
                .fields("ds.t")
                .unwrap()
                .iter()
                .map(|f| f.default.as_deref())
                .collect();
            assert_eq!(defaults, [Some("1 + 1"), None, None], "{name}");
        }
    }

    #[test]
    fn information_schema_rows() {
        let text = "table_schema,table_name,column_name,data_type\nds,orders,order_id,INT64\n";
        let schema = SchemaFile::parse(text, "s.csv").unwrap();
        assert_eq!(schema.fields("orders").unwrap()[0].name, "order_id");
    }

    #[test]
    fn bad_field_is_an_error() {
        assert!(SchemaFile::parse(r#"{"t": {"fields": [{"type": "INT64"}]}}"#, "s").is_err());
    }

    #[test]
    fn parses_ddl_with_nested_types_and_constraints() {
        let ddl = r#"
            -- leading comment
            DECLARE x INT64 DEFAULT 1;
            CREATE TABLE `MyProj.Raw.Orders` (
                order_id INT64 NOT NULL PRIMARY KEY NOT ENFORCED,
                customer STRUCT<id INT64 NOT NULL, address STRUCT<city STRING>>,
                items ARRAY<STRUCT<sku STRING, qty INT64>> NOT NULL,
                tags ARRAY<STRING>
            );
            SELECT 1;
        "#;
        let parsed = parse_ddl_schema(ddl).unwrap();
        assert_eq!(
            parsed.unique_keys.get("myproj.raw.orders"),
            Some(&vec![vec!["order_id".to_string()]])
        );
        assert_eq!(
            parsed.not_null.get("myproj.raw.orders"),
            Some(&vec!["order_id".to_string(), "items".to_string()])
        );
        let city = parsed
            .schema
            .field_path("orders", &["customer", "address", "city"])
            .unwrap()
            .unwrap();
        assert_eq!(city.field_type.as_deref(), Some("STRING"));
        let items = &parsed.schema.fields("orders").unwrap()[2];
        assert_eq!(items.mode.as_deref(), Some("REPEATED"));
        assert_eq!(items.fields.len(), 2);
        assert_eq!(items.fields[0].name, "sku");

        let via_parse = SchemaFile::parse(ddl, "schema.sql").unwrap();
        assert_eq!(via_parse, parsed.schema);
    }

    #[test]
    fn tables_map_wrapper_and_field_aliases() {
        let text = r#"{
            "exported_at": "2026-12-01T00:00:00Z",
            "tables": {
                "sales.orders": {
                    "columns": [
                        {"column_name": "order_id", "data_type": "INT64", "mode": "REQUIRED"},
                        {"column": "customer", "type": "RECORD", "fields": [
                            {"name": "id", "type": "INT64"}
                        ]}
                    ]
                },
                "sales.customers": {
                    "schema": {
                        "fields": [
                            {"name": "id", "type": "INT64"}
                        ]
                    }
                },
                "sales.events": {
                    "schema": [
                        {"column_name": "event_id", "data_type": "STRING"}
                    ]
                }
            }
        }"#;
        let schema = SchemaFile::parse(text, "schema_snapshot.json").unwrap();
        assert_eq!(schema.fields("orders").unwrap().len(), 2);
        assert_eq!(schema.fields("orders").unwrap()[0].name, "order_id");
        assert_eq!(
            schema.fields("orders").unwrap()[0].mode.as_deref(),
            Some("REQUIRED")
        );
        let cid = schema
            .field_path("orders", &["customer", "id"])
            .unwrap()
            .unwrap();
        assert_eq!(cid.field_type.as_deref(), Some("INT64"));
        assert_eq!(schema.fields("customers").unwrap()[0].name, "id");
        assert_eq!(schema.fields("events").unwrap()[0].name, "event_id");
    }

    #[test]
    fn tables_array_wrapper_with_multiple_name_and_field_styles() {
        let text = r#"{
            "tables": [
                {
                    "table": "sales.orders",
                    "fields": [{"name": "order_id", "type": "INT64"}]
                },
                {
                    "table_schema": "sales",
                    "table_name": "customers",
                    "columns": [{"column_name": "customer_id", "data_type": "INT64"}]
                },
                {
                    "name": "sales.items",
                    "schema": [{"column": "sku", "type": "STRING"}]
                },
                {
                    "id": "proj:sales.payments",
                    "schema": {"fields": [{"name": "payment_id", "type": "STRING"}]}
                },
                {
                    "tableReference": {"projectId": "proj", "datasetId": "sales", "tableId": "refunds"},
                    "schema": {"fields": [{"name": "refund_id", "type": "STRING"}]}
                }
            ]
        }"#;
        let schema = SchemaFile::parse(text, "snapshot.json").unwrap();
        assert_eq!(schema.resolve("orders"), Some("sales.orders"));
        assert_eq!(schema.resolve("customers"), Some("sales.customers"));
        assert_eq!(schema.resolve("items"), Some("sales.items"));
        assert_eq!(schema.resolve("payments"), Some("proj.sales.payments"));
        assert_eq!(schema.resolve("refunds"), Some("proj.sales.refunds"));
    }

    #[test]
    fn bigquery_table_metadata_single_and_array() {
        let single = r#"{
            "kind": "bigquery#table",
            "etag": "abc",
            "id": "my-proj:sales.orders",
            "tableReference": {
                "projectId": "my-proj",
                "datasetId": "sales",
                "tableId": "orders"
            },
            "schema": {
                "fields": [
                    {"name": "order_id", "type": "INT64", "mode": "REQUIRED"},
                    {"name": "line_items", "type": "RECORD", "mode": "REPEATED", "fields": [
                        {"name": "sku", "type": "STRING"},
                        {"name": "qty", "type": "INT64"}
                    ]}
                ]
            }
        }"#;
        let schema = SchemaFile::parse(single, "orders.json").unwrap();
        assert_eq!(schema.resolve("orders"), Some("my-proj.sales.orders"));
        let qty = schema
            .field_path("orders", &["line_items", "qty"])
            .unwrap()
            .unwrap();
        assert_eq!(qty.field_type.as_deref(), Some("INT64"));
        assert!(schema.fields("orders").unwrap()[1].is_repeated());

        let array = r#"[
            {
                "tableReference": {"projectId": "p", "datasetId": "sales", "tableId": "orders"},
                "schema": {"fields": [{"name": "order_id", "type": "INT64"}]}
            },
            {
                "tableReference": {"projectId": "p", "datasetId": "sales", "tableId": "customers"},
                "schema": {"fields": [{"name": "customer_id", "type": "INT64"}]}
            }
        ]"#;
        let schema = SchemaFile::parse(array, "tables.json").unwrap();
        assert_eq!(schema.resolve("orders"), Some("p.sales.orders"));
        assert_eq!(schema.resolve("customers"), Some("p.sales.customers"));
    }

    #[test]
    fn rows_and_columns_snapshot_wrappers() {
        let rows_json = r#"{
            "exported_at": "2026-12-01T00:00:00Z",
            "rows": [
                {"table_schema": "sales", "table_name": "orders", "column_name": "order_id", "data_type": "INT64"},
                {"table_schema": "sales", "table_name": "orders", "column_name": "status", "data_type": "STRING"}
            ]
        }"#;
        let schema = SchemaFile::parse(rows_json, "rows.json").unwrap();
        assert_eq!(schema.fields("orders").unwrap().len(), 2);

        let cols_json = r#"{
            "columns": [
                {"table_schema": "sales", "table_name": "customers", "column_name": "id", "data_type": "INT64"}
            ]
        }"#;
        let schema = SchemaFile::parse(cols_json, "cols.json").unwrap();
        assert_eq!(schema.fields("customers").unwrap()[0].name, "id");

        // Flat single-line JSONL snapshot still works.
        let jsonl = r#"{"table_schema":"sales","table_name":"orders","column_name":"id","data_type":"INT64"}"#;
        let schema = SchemaFile::parse(jsonl, "snap.jsonl").unwrap();
        assert_eq!(schema.fields("orders").unwrap()[0].name, "id");
    }

    #[test]
    fn yaml_schema_shapes() {
        let tables_map_yaml = r#"
tables:
  sales.orders:
    fields:
      - name: order_id
        type: INT64
      - column_name: shipping
        type: STRUCT
        fields:
          - column: city
            data_type: STRING
"#;
        let schema = SchemaFile::parse(tables_map_yaml, "schema.yaml").unwrap();
        let city = schema
            .field_path("orders", &["shipping", "city"])
            .unwrap()
            .unwrap();
        assert_eq!(city.field_type.as_deref(), Some("STRING"));

        let bq_yaml = r#"
tableReference:
  projectId: proj
  datasetId: sales
  tableId: customers
schema:
  fields:
    - name: customer_id
      type: INT64
"#;
        let schema = SchemaFile::parse(bq_yaml, "customers.yml").unwrap();
        assert_eq!(schema.resolve("customers"), Some("proj.sales.customers"));

        let rows_yaml = r#"
rows:
  - table_schema: sales
    table_name: orders
    column_name: amount
    data_type: NUMERIC
"#;
        let schema = SchemaFile::parse(rows_yaml, "rows.yaml").unwrap();
        assert_eq!(
            schema.fields("orders").unwrap()[0].field_type.as_deref(),
            Some("NUMERIC")
        );

        let tables_array_yaml = r#"
tables:
  - table_name: sales.orders
    columns:
      - column_name: order_id
        data_type: INT64
"#;
        let schema = SchemaFile::parse(tables_array_yaml, "tables.yaml").unwrap();
        assert_eq!(schema.fields("orders").unwrap()[0].name, "order_id");
    }

    #[test]
    fn disambiguates_literal_table_names_and_empty_wrappers() {
        // Table literally named `tables` with a RECORD column.
        let t_rec = r#"{"tables": [{"name": "meta", "type": "RECORD", "fields": [{"name": "k", "type": "STRING"}]}]}"#;
        let schema = SchemaFile::parse(t_rec, "s.json").unwrap();
        assert!(schema.field_path("tables", &["meta", "k"]).unwrap().is_ok());

        // Table literally named `tables` with `fields` object.
        let t_obj = r#"{"tables": {"fields": [{"name": "id", "type": "INT64"}]}}"#;
        let schema = SchemaFile::parse(t_obj, "s.json").unwrap();
        assert_eq!(schema.fields("tables").unwrap()[0].name, "id");

        // Table literally named `columns` with column objects (not flat snapshot rows).
        let c_tbl = r#"{"columns": [{"name": "id", "type": "INT64"}]}"#;
        let schema = SchemaFile::parse(c_tbl, "s.json").unwrap();
        assert_eq!(schema.fields("columns").unwrap()[0].name, "id");

        for empty in [
            r#"{"tables": {}}"#,
            r#"{"tables": []}"#,
            r#"{"rows": []}"#,
            r#"{"columns": []}"#,
        ] {
            let schema = SchemaFile::parse(empty, "empty.json").unwrap();
            assert!(schema.is_empty(), "{empty}");
        }
    }

    #[test]
    fn schema_errors_are_clean_and_do_not_leak_values() {
        let secret = "s3cr3t-schema-999";
        let cases = [
            ("", "empty.json"),
            (
                r#"{"tableReference":{"projectId":"p","datasetId":"d"},"schema":{"fields":[]}}"#,
                "bad.json",
            ),
            (
                r#"{"tableReference":{"projectId":"p","datasetId":"d","tableId":"t"}}"#,
                "bad.json",
            ),
            (r#"{"tables":{"orders":{"bad":1}}}"#, "bad.json"),
            (r#"{"tables":[{"table":"orders"}]}"#, "bad.json"),
            (
                r#"{"tables":[{"table":"orders","fields":[{"type":"INT64"}]}]}"#,
                "bad.json",
            ),
            (
                r#"{"tables":[{"table":"orders","fields":[{"name":"   ","type":"INT64"}]}]}"#,
                "bad.json",
            ),
            (r#"{"tables":"nope"}"#, "bad.json"),
            ("foo: bar\n", "other.yaml"),
        ];
        for (text, source) in cases {
            assert!(SchemaFile::parse(text, source).is_err(), "{source}: {text}");
        }
        let bad_yaml = format!("tables:\n  orders: \"{secret}\" [unclosed");
        let err = SchemaFile::parse(&bad_yaml, "bad.yaml").unwrap_err();
        assert!(!err.to_string().contains(secret), "{err}");
    }

    #[test]
    fn snapshot_formats_are_labeled_snapshot_and_table_maps_declared() {
        let csv = "table_schema,table_name,column_name,data_type\nraw,orders,id,INT64\n";
        let array = r#"[{"table_schema":"raw","table_name":"orders","column_name":"id","data_type":"INT64"}]"#;
        let lines = r#"{"table_schema":"raw","table_name":"orders","column_name":"id","data_type":"INT64"}"#;
        let wrapper = r#"{"rows":[{"table_schema":"raw","table_name":"orders","column_name":"id","data_type":"INT64"}]}"#;
        for (text, source) in [
            (csv, "columns.csv"),
            (array, "columns.json"),
            (lines, "columns.jsonl"),
            (wrapper, "columns.json"),
        ] {
            let schema = SchemaFile::parse(text, source).unwrap();
            assert_eq!(
                schema.column_source("raw.orders"),
                Some(ColumnSource::Snapshot),
                "{source}"
            );
            assert!(
                schema.to_source_schema().contains_key("raw.orders"),
                "{source}"
            );
        }
        let map =
            SchemaFile::parse(r#"{"raw.orders": {"fields": [{"name": "id"}]}}"#, "m.json").unwrap();
        assert_eq!(
            map.column_source("raw.orders"),
            Some(ColumnSource::Declared)
        );
        assert!(
            map.column_sources.is_empty(),
            "declared is the default and is not recorded"
        );
        assert_eq!(map.column_source("raw.missing"), None);
    }

    #[test]
    fn a_table_can_carry_its_column_source() {
        let text = r#"{
          "a.inferred": {"column_source": "inferred_from_usage", "fields": [{"name": "x"}]},
          "a.snap": {"column_source": "snapshot", "fields": [{"name": "y"}]},
          "a.plain": {"column_source": "declared", "fields": [{"name": "z"}]}
        }"#;
        let schema = SchemaFile::parse(text, "s.json").unwrap();
        assert_eq!(
            schema.column_source("a.inferred"),
            Some(ColumnSource::InferredFromUsage)
        );
        assert_eq!(schema.column_source("a.snap"), Some(ColumnSource::Snapshot));
        assert_eq!(
            schema.column_source("a.plain"),
            Some(ColumnSource::Declared)
        );
        assert!(schema.has_inferred());
        // an inferred table is partial: it never reaches a star expansion or the prover's schema
        let source = schema.to_source_schema();
        assert!(!source.contains_key("a.inferred"));
        assert!(source.contains_key("a.snap") && source.contains_key("a.plain"));
        assert!(!schema.complete().tables.contains_key("a.inferred"));
        // the same through the array form
        let array = r#"{"tables":[{"table":"a.t","column_source":"inferred_from_usage","fields":[{"name":"x"}]}]}"#;
        let schema = SchemaFile::parse(array, "s.json").unwrap();
        assert_eq!(
            schema.column_source("a.t"),
            Some(ColumnSource::InferredFromUsage)
        );
    }

    #[test]
    fn a_bad_column_source_and_malformed_snapshots_are_errors_not_panics() {
        for (text, source) in [
            (
                r#"{"t": {"column_source": "guess", "fields": [{"name": "a"}]}}"#,
                "s.json",
            ),
            (
                r#"{"t": {"column_source": 3, "fields": [{"name": "a"}]}}"#,
                "s.json",
            ),
            ("table_name,column_name\n\"unterminated", "c.csv"),
            ("table_name,column_name,data_type\norders\n", "c.csv"),
            (r#"[{"table_name":"t"}]"#, "c.json"),
            ("{\"table_name\":\"t\"\n", "c.jsonl"),
        ] {
            assert!(SchemaFile::parse(text, source).is_err(), "{source}: {text}");
        }
    }

    #[test]
    fn malloy_schema_snapshot_types_and_sql_isolation() {
        let text = r#"{
            "shop.orders": {
                "type": "table",
                "fields": [
                    {"name": "order_id", "type": "number", "numberType": "bigint"},
                    {"name": "line_num", "type": "number", "numberType": "integer"},
                    {"name": "ratio", "type": "number", "numberType": "float"},
                    {"name": "amount", "type": "number", "numberType": "decimal"},
                    {"name": "tax", "type": "number", "numberType": "numeric"},
                    {"name": "raw_num", "type": "number"},
                    {"name": "created_dt", "type": "sql native", "rawType": "DateTime"},
                    {"name": "cutoff_time", "type": "sql native", "rawType": "time"},
                    {"name": "order_date", "type": "sql native", "rawType": "DATE"},
                    {"name": "event_ts", "type": "sql native", "rawType": "timestamp"},
                    {"name": "big_val", "type": "sql native", "rawType": "bignumeric"},
                    {"name": "exact_val", "type": "sql native", "rawType": "numeric(38, 9)"},
                    {"name": "payload", "type": "sql native", "rawType": "json"},
                    {"name": "digest", "type": "sql native", "rawType": "BYTES"},
                    {"name": "location", "type": "sql native", "rawType": "geography"},
                    {"name": "tags", "type": "array", "elementTypeDef": {"type": "string"}},
                    {"name": "scores", "type": "array", "elementTypeDef": {"type": "number", "numberType": "bigint"}},
                    {"name": "weights", "type": "array", "elementTypeDef": {"type": "sql native", "rawType": "numeric(10, 2)"}},
                    {"name": "items", "type": "array", "elementTypeDef": {
                        "type": "record_element",
                        "fields": [
                            {"name": "sku", "type": "string"},
                            {"name": "qty", "type": "number", "numberType": "bigint"}
                        ]
                    }},
                    {"name": "customer", "type": "record", "fields": [
                        {"name": "id", "type": "number", "numberType": "bigint"},
                        {"name": "address", "type": "struct", "fields": [
                            {"name": "city", "type": "STRING"}
                        ]}
                    ]}
                ]
            },
            "sql:deadbeef01234567": {
                "type": "sql_select",
                "fields": [{"name": "x", "type": "string"}]
            },
            "shop.query_cache": {
                "type": "sql_select",
                "fields": [{"name": "y", "type": "string"}]
            }
        }"#;
        let schema = SchemaFile::parse(text, "schema_snapshot.json").unwrap();
        assert_eq!(schema.tables.len(), 1);
        assert_eq!(schema.resolve("shop.orders"), Some("shop.orders"));
        assert_eq!(schema.resolve("sql:deadbeef01234567"), None);
        assert_eq!(schema.resolve("shop.query_cache"), None);

        let by_name = |name: &str| {
            schema
                .fields("shop.orders")
                .unwrap()
                .iter()
                .find(|f| f.name == name)
                .unwrap()
        };
        assert_eq!(by_name("order_id").field_type.as_deref(), Some("INT64"));
        assert_eq!(by_name("line_num").field_type.as_deref(), Some("INT64"));
        assert_eq!(by_name("ratio").field_type.as_deref(), Some("FLOAT64"));
        assert_eq!(by_name("amount").field_type.as_deref(), Some("NUMERIC"));
        assert_eq!(by_name("tax").field_type.as_deref(), Some("NUMERIC"));
        assert_eq!(by_name("raw_num").field_type.as_deref(), Some("number"));
        assert_eq!(
            by_name("created_dt").field_type.as_deref(),
            Some("DATETIME")
        );
        assert_eq!(by_name("cutoff_time").field_type.as_deref(), Some("TIME"));
        assert_eq!(by_name("order_date").field_type.as_deref(), Some("DATE"));
        assert_eq!(by_name("event_ts").field_type.as_deref(), Some("TIMESTAMP"));
        assert_eq!(by_name("big_val").field_type.as_deref(), Some("BIGNUMERIC"));
        assert_eq!(by_name("exact_val").field_type.as_deref(), Some("NUMERIC"));
        assert_eq!(by_name("payload").field_type.as_deref(), Some("JSON"));
        assert_eq!(by_name("digest").field_type.as_deref(), Some("BYTES"));
        assert_eq!(by_name("location").field_type.as_deref(), Some("GEOGRAPHY"));
        assert_eq!(by_name("tags").field_type.as_deref(), Some("ARRAY<STRING>"));
        assert_eq!(
            by_name("scores").field_type.as_deref(),
            Some("ARRAY<INT64>")
        );
        assert_eq!(
            by_name("weights").field_type.as_deref(),
            Some("ARRAY<NUMERIC>")
        );
        assert_eq!(
            by_name("items").field_type.as_deref(),
            Some("ARRAY<STRUCT<sku STRING, qty INT64>>")
        );
        assert!(by_name("items").is_repeated());

        let sku = schema
            .field_path("shop.orders", &["items", "sku"])
            .unwrap()
            .unwrap();
        assert_eq!(sku.name, "sku");
        let city = schema
            .field_path("shop.orders", &["customer", "address", "city"])
            .unwrap()
            .unwrap();
        assert_eq!(city.field_type.as_deref(), Some("STRING"));
        let cid = schema
            .field_path("shop.orders", &["customer", "id"])
            .unwrap()
            .unwrap();
        assert_eq!(cid.field_type.as_deref(), Some("INT64"));
    }
}
