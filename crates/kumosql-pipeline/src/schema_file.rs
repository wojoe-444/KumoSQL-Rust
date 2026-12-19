//! A table schema file with nested records, read offline.
//!
//! Three kinds of text are read. The first is a JSON **schema tree**: each table maps to its
//! BigQuery-style fields, a `RECORD` (or `STRUCT`) field holding its own `fields`:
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
//! A table may also map straight to its field list, to `{"columns": [...]}`, or to a BigQuery
//! table resource whose fields are under `{"schema": {"fields": [...]}}` (as `bq show --schema`
//! and the REST API write them). The tables may be wrapped once in `{"tables": {...}}` or
//! `{"schemas": {...}}`, or by connection in `{"connections": {"<name>": {...}}}` (each connection
//! a map of tables or a wrapper of its own), and `tables`/`schemas` may instead hold a list of
//! table resources named by `tableReference` (`projectId`, `datasetId`, `tableId`) or `tablePath`;
//! such a list may also be the whole file. Keys beside a wrapper that are not tables (a version,
//! an `errors` map) are ignored; a table beside a wrapper is refused.
//!
//! A field is a bare name (type unknown) or an object with `name` (or `column_name`), `type` (or
//! `data_type`), `mode` (`NULLABLE`, `REQUIRED` or `REPEATED`, any case, kept upper case) and, for
//! a record, `fields` (or `columns`); other keys (a description, policy tags) are ignored. The
//! legacy names `INTEGER`, `FLOAT` and `BOOLEAN` are read as `INT64`, `FLOAT64` and `BOOL`; every
//! other type is kept as written. The tree is read strictly: a field without a name, a type or
//! mode that is not text, an unknown mode, a list that is not a list, a field or table given
//! twice, a table without a field list or two field lists for one table is an error naming the
//! file and the table, never a value of the file, and nothing is skipped.
//!
//! Text that is not a schema tree is read as `CREATE TABLE` DDL, else as a
//! [`kumosql_types::SchemaSnapshot`] (`INFORMATION_SCHEMA.COLUMNS` rows as CSV, JSON lines or a
//! JSON array), one flat field per column; a JSON object whose values are all scalars is such a
//! row. Table lookups take any spelling (`proj.ds.t`, `ds.t`, `t`, backticks allowed),
//! case-insensitively, and refuse a bare name two tables share. Nothing is fetched or written.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_sql::ast::{ColumnDef, CreateTable, DataType, Statement, StructField, TableConstraint};
use kumosql_sql::printer::data_type_to_sql;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PipelineError, Result};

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
    fields.iter().find(|f| f.name.eq_ignore_ascii_case(name))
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

/// The tables of a schema file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaFile {
    /// Every table by its lower-case name, backticks removed.
    pub tables: BTreeMap<String, Vec<SchemaField>>,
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
    /// Read a schema file: a JSON schema tree (see the module documentation), `CREATE TABLE`
    /// DDL, else an `INFORMATION_SCHEMA.COLUMNS` snapshot. Errors name the file by its base name.
    pub fn load(path: impl AsRef<Path>) -> Result<SchemaFile> {
        let path = path.as_ref();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "schema file".into());
        let meta = std::fs::metadata(path)?;
        if meta.len() > MAX_BYTES {
            return Err(PipelineError::Invalid(format!(
                "schema file {name} is {} bytes, over the {MAX_BYTES}-byte limit",
                meta.len()
            )));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|_| PipelineError::Invalid(format!("schema file {name}: not UTF-8 text")))?;
        SchemaFile::parse(&text, &name)
    }

    /// Parse `CREATE TABLE` DDL statements into a [`SchemaFile`].
    pub fn parse_ddl(sql: &str) -> Result<SchemaFile> {
        parse_ddl_schema(sql).map(|ddl| ddl.schema)
    }

    /// Parse schema text (see [`SchemaFile::load`]); `source` names it in errors.
    pub fn parse(text: &str, source: &str) -> Result<SchemaFile> {
        let trimmed = text.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(tree) = schema_tree(&value, source) {
                    return tree;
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
            Ok(snapshot) => {
                let mut tables = BTreeMap::new();
                for (key, columns) in snapshot.tables() {
                    let fields = columns
                        .iter()
                        .map(|c| SchemaField {
                            name: c.column.clone(),
                            field_type: Some(c.data_type.clone()),
                            mode: None,
                            fields: Vec::new(),
                        })
                        .collect();
                    tables.insert(key.clone(), fields);
                }
                Ok(SchemaFile { tables })
            }
            Err(snapshot_err) => {
                if let Some(err) = ddl_err {
                    Err(err)
                } else {
                    Err(PipelineError::Invalid(snapshot_err.to_string()))
                }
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
        }
    }

    /// The top-level columns of every table as a loader source schema (column -> type as
    /// written, empty when unknown), so a project loaded with it can expand `SELECT *` over
    /// declared tables. A record stays one column.
    pub fn to_source_schema(&self) -> crate::types::SourceSchema {
        self.tables
            .iter()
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

    /// The key a spelling finds: the exact name, else the one table whose name ends with it;
    /// `None` when there is none or the spelling is ambiguous.
    pub fn resolve(&self, name: &str) -> Option<&str> {
        let key = normalize(name);
        if let Some((k, _)) = self.tables.get_key_value(&key) {
            return Some(k);
        }
        let suffix = format!(".{key}");
        let mut owners = self.tables.keys().filter(|k| k.ends_with(&suffix));
        match (owners.next(), owners.next()) {
            (Some(k), None) => Some(k),
            _ => None,
        }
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
    name.replace('`', "").trim().to_lowercase()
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

fn looks_like_create_table(text: &str) -> bool {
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
    build_schema_field(col.name.value.clone(), &col.data_type, col.not_null)
}

fn build_schema_field(name: String, data_type: &DataType, not_null: bool) -> SchemaField {
    let field_type = Some(data_type_to_sql(data_type));
    match data_type {
        DataType::Struct(fields) => SchemaField {
            name,
            field_type,
            mode: not_null.then(|| "REQUIRED".to_string()),
            fields: fields.iter().map(struct_field_to_schema_field).collect(),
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
            }
        }
        _ => SchemaField {
            name,
            field_type,
            mode: not_null.then(|| "REQUIRED".to_string()),
            fields: Vec::new(),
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
                .any(|c| c.eq_ignore_ascii_case(&col.name.value))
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
        schema: SchemaFile { tables },
        unique_keys,
        not_null,
    })
}

// ---------------------------------------------------------------------------- schema trees

/// Keys that wrap the tables of a schema tree.
const WRAPPERS: [&str; 3] = ["tables", "schemas", "connections"];
/// Most wrappers around one table (`connections` around `schemas`, and so on).
const MAX_WRAPPING: usize = 4;
/// Most levels of records in one table.
const MAX_RECORD_DEPTH: usize = 15;

type Tables = BTreeMap<String, Vec<SchemaField>>;

fn invalid(message: String) -> PipelineError {
    PipelineError::Invalid(message)
}

/// The tables of a JSON schema tree, or `None` when the value is not one (it is then read as a
/// snapshot): an object with a wrapper or whose values are all objects or lists, or a non-empty
/// list of table resources.
fn schema_tree(value: &Value, source: &str) -> Option<Result<SchemaFile>> {
    let mut tables = Tables::new();
    let read = match value {
        Value::Object(map) if is_tree(map) => container(map, source, 0, &mut tables),
        Value::Array(items) if is_table_list(items) => table_list(items, source, &mut tables),
        _ => return None,
    };
    Some(read.map(|()| SchemaFile { tables }))
}

fn is_tree(map: &serde_json::Map<String, Value>) -> bool {
    !map.is_empty()
        && (map.iter().any(|(k, v)| wraps(k, v))
            || map.values().all(|v| v.is_object() || v.is_array()))
}

/// Whether `key: value` wraps tables rather than being a table named like a wrapper.
fn wraps(key: &str, value: &Value) -> bool {
    WRAPPERS.contains(&key)
        && match value {
            Value::Object(_) => !looks_like_table(value),
            Value::Array(items) => key != "connections" && is_table_list(items),
            _ => false,
        }
}

/// Whether a value is meant as one table: a field list, or an object with `fields`, `columns`
/// or `schema.fields`.
fn looks_like_table(value: &Value) -> bool {
    match value {
        Value::Array(_) => true,
        Value::Object(o) => {
            o.contains_key("fields")
                || o.contains_key("columns")
                || matches!(o.get("schema"), Some(Value::Object(s)) if s.contains_key("fields"))
        }
        _ => false,
    }
}

/// Whether a list holds table resources, each named by `tableReference` or `tablePath` (a
/// field never has either).
fn is_table_list(items: &[Value]) -> bool {
    !items.is_empty()
        && items.iter().all(|item| {
            item.as_object().is_some_and(|o| {
                matches!(o.get("tableReference"), Some(Value::Object(_)))
                    || matches!(o.get("tablePath"), Some(Value::String(_)))
            })
        })
}

/// Reads an object of tables or a wrapper around one.
fn container(
    map: &serde_json::Map<String, Value>,
    source: &str,
    depth: usize,
    out: &mut Tables,
) -> Result<()> {
    if depth > MAX_WRAPPING {
        return Err(invalid(format!(
            "{source}: tables are wrapped more than {MAX_WRAPPING} levels deep"
        )));
    }
    let wrappers: Vec<&str> = map
        .iter()
        .filter(|(k, v)| wraps(k, v))
        .map(|(k, _)| k.as_str())
        .collect();
    let key = match wrappers.as_slice() {
        [] => return table_map(map, source, out),
        [key] => *key,
        _ => {
            return Err(invalid(format!(
            "{source}: more than one of \"tables\", \"schemas\" and \"connections\" holds tables"
        )))
        }
    };
    if let Some((other, _)) = map
        .iter()
        .find(|(k, v)| k.as_str() != key && looks_like_table(v))
    {
        return Err(invalid(format!(
            "{source}: table {other} is listed beside \"{key}\""
        )));
    }
    match (key, &map[key]) {
        ("connections", Value::Object(connections)) => {
            if connections.is_empty() {
                return Err(invalid(format!("{source}: lists no tables")));
            }
            for (name, tables) in connections {
                let Value::Object(tables) = tables else {
                    return Err(invalid(format!(
                        "{source}: connection {name} is not an object of tables"
                    )));
                };
                container(tables, source, depth + 1, out)?;
            }
            Ok(())
        }
        (_, Value::Object(tables)) => table_map(tables, source, out),
        (_, Value::Array(items)) => table_list(items, source, out),
        _ => unreachable!("checked by wraps"),
    }
}

/// Reads `{table: fields}` where every value must be a table.
fn table_map(map: &serde_json::Map<String, Value>, source: &str, out: &mut Tables) -> Result<()> {
    if map.is_empty() {
        return Err(invalid(format!("{source}: lists no tables")));
    }
    for (table, value) in map {
        let fields = table_fields(value, source, table)?.ok_or_else(|| {
            invalid(format!(
                "{source}: table {table} has no \"fields\", \"columns\" or \"schema.fields\" list"
            ))
        })?;
        insert(out, table, fields, source)?;
    }
    Ok(())
}

/// Reads a list of table resources named by `tableReference` or `tablePath`.
fn table_list(items: &[Value], source: &str, out: &mut Tables) -> Result<()> {
    for (i, item) in items.iter().enumerate() {
        let Some(o) = item.as_object() else {
            return Err(invalid(format!(
                "{source}: table {i} of the list is not an object"
            )));
        };
        let name = table_name(o).ok_or_else(|| {
            invalid(format!(
                "{source}: table {i} of the list has no tableReference.tableId or tablePath text"
            ))
        })?;
        let fields = table_fields(item, source, &name)?.ok_or_else(|| {
            invalid(format!(
                "{source}: table {name} has no \"fields\", \"columns\" or \"schema.fields\" list"
            ))
        })?;
        insert(out, &name, fields, source)?;
    }
    Ok(())
}

/// `projectId.datasetId.tableId` of a `tableReference` (the parts given), else `tablePath`.
fn table_name(o: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(reference) = o.get("tableReference") {
        let reference = reference.as_object()?;
        let mut parts = Vec::new();
        for key in ["projectId", "datasetId"] {
            match reference.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::String(part)) if !part.is_empty() => parts.push(part.as_str()),
                Some(_) => return None,
            }
        }
        match reference.get("tableId") {
            Some(Value::String(table)) if !table.is_empty() => parts.push(table),
            _ => return None,
        }
        return Some(parts.join("."));
    }
    o.get("tablePath")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
        .map(str::to_string)
}

/// The fields of a value meant as a table; `None` when it gives no field list.
fn table_fields(value: &Value, source: &str, table: &str) -> Result<Option<Vec<SchemaField>>> {
    let o = match value {
        Value::Array(list) => return field_list(list, source, table, 0).map(Some),
        Value::Object(o) => o,
        _ => return Ok(None),
    };
    let mut lists: Vec<(&str, &Value)> = Vec::new();
    for key in ["fields", "columns"] {
        if let Some(list) = o.get(key) {
            lists.push((key, list));
        }
    }
    if let Some(Value::Object(schema)) = o.get("schema") {
        if let Some(list) = schema.get("fields") {
            lists.push(("schema.fields", list));
        }
    }
    match lists.as_slice() {
        [] => Ok(None),
        [(_, Value::Array(list))] => field_list(list, source, table, 0).map(Some),
        [(key, _)] => Err(invalid(format!(
            "{source}: \"{key}\" of table {table} is not a list"
        ))),
        _ => Err(invalid(format!(
            "{source}: table {table} gives its fields more than once (\"fields\", \"columns\", \"schema.fields\")"
        ))),
    }
}

fn insert(out: &mut Tables, table: &str, fields: Vec<SchemaField>, source: &str) -> Result<()> {
    let key = normalize(table);
    if key.is_empty() {
        return Err(invalid(format!("{source}: a table has an empty name")));
    }
    if out.contains_key(&key) {
        return Err(invalid(format!("{source}: table {key} is listed twice")));
    }
    out.insert(key, fields);
    Ok(())
}

/// The type a schema tree writes, with the legacy names of the BigQuery API read as their
/// GoogleSQL names.
fn canonical_type(written: &str) -> String {
    match written.trim().to_ascii_uppercase().as_str() {
        "INTEGER" => "INT64".into(),
        "FLOAT" => "FLOAT64".into(),
        "BOOLEAN" => "BOOL".into(),
        _ => written.to_string(),
    }
}

/// The text of the first of `keys` that is present and not null; `None` when there is none,
/// `Err` when it is not text.
fn optional_text<'v>(
    o: &'v serde_json::Map<String, Value>,
    keys: &[&str],
) -> std::result::Result<Option<&'v str>, ()> {
    for key in keys {
        match o.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => return Ok(Some(text)),
            Some(_) => return Err(()),
        }
    }
    Ok(None)
}

fn field_list(list: &[Value], source: &str, table: &str, depth: usize) -> Result<Vec<SchemaField>> {
    if depth > MAX_RECORD_DEPTH {
        return Err(invalid(format!(
            "{source}: records of table {table} nest more than {MAX_RECORD_DEPTH} levels deep"
        )));
    }
    let mut fields: Vec<SchemaField> = Vec::with_capacity(list.len());
    for item in list {
        let field = match item {
            Value::String(name) => SchemaField {
                name: name.clone(),
                ..SchemaField::default()
            },
            Value::Object(o) => field(o, source, table, depth)?,
            _ => {
                return Err(invalid(format!(
                    "{source}: a field of table {table} is neither a name nor an object"
                )))
            }
        };
        if field.name.trim().is_empty() {
            return Err(invalid(format!(
                "{source}: a field of table {table} has an empty name"
            )));
        }
        if find(&fields, &field.name).is_some() {
            return Err(invalid(format!(
                "{source}: table {table} lists field {} twice",
                field.name
            )));
        }
        fields.push(field);
    }
    Ok(fields)
}

fn field(
    o: &serde_json::Map<String, Value>,
    source: &str,
    table: &str,
    depth: usize,
) -> Result<SchemaField> {
    let name = match optional_text(o, &["name", "column_name"]) {
        Ok(Some(name)) => name,
        _ => {
            return Err(invalid(format!(
                "{source}: a field of table {table} has no \"name\""
            )))
        }
    };
    let field_type = optional_text(o, &["type", "data_type"])
        .map_err(|()| {
            invalid(format!(
                "{source}: the type of field {name} in table {table} is not text"
            ))
        })?
        .map(canonical_type);
    let mode = match optional_text(o, &["mode"]) {
        Ok(None) => None,
        Ok(Some(mode)) => {
            let mode = mode.trim().to_ascii_uppercase();
            if !matches!(mode.as_str(), "NULLABLE" | "REQUIRED" | "REPEATED") {
                return Err(invalid(format!(
                    "{source}: the mode of field {name} in table {table} is not NULLABLE, REQUIRED or REPEATED"
                )));
            }
            Some(mode)
        }
        Err(()) => {
            return Err(invalid(format!(
                "{source}: the mode of field {name} in table {table} is not text"
            )))
        }
    };
    let children: Vec<(&str, &Value)> = ["fields", "columns"]
        .into_iter()
        .filter_map(|key| match o.get(key) {
            None | Some(Value::Null) => None,
            Some(list) => Some((key, list)),
        })
        .collect();
    let fields = match children.as_slice() {
        [] => Vec::new(),
        [(_, Value::Array(list))] => field_list(list, source, table, depth + 1)?,
        [(key, _)] => {
            return Err(invalid(format!(
                "{source}: \"{key}\" of field {name} in table {table} is not a list"
            )))
        }
        _ => {
            return Err(invalid(format!(
                "{source}: field {name} in table {table} gives both \"fields\" and \"columns\""
            )))
        }
    };
    Ok(SchemaField {
        name: name.to_string(),
        field_type,
        mode,
        fields,
    })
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

    fn tree(text: &str) -> SchemaFile {
        SchemaFile::parse(text, "snapshot.json").unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn refused(text: &str) -> String {
        match SchemaFile::parse(text, "snapshot.json") {
            Ok(schema) => panic!("{text} was read: {schema:?}"),
            Err(e) => e.to_string(),
        }
    }

    /// One table with a nested record and a repeated record, in BigQuery REST spelling.
    const REST_FIELDS: &str = r#"[
        {"name": "order_id", "type": "INTEGER", "mode": "REQUIRED", "description": "key"},
        {"name": "amount", "type": "FLOAT"},
        {"name": "paid", "type": "BOOLEAN", "mode": "nullable"},
        {"name": "customer", "type": "RECORD", "fields": [
            {"name": "id", "type": "INTEGER"},
            {"name": "address", "type": "STRUCT", "fields": [{"name": "city", "type": "STRING"}]}
        ]},
        {"name": "items", "type": "RECORD", "mode": "REPEATED", "fields": [
            {"name": "sku", "type": "STRING"},
            {"name": "qty", "type": "INT64", "policyTags": {"names": []}}
        ]}
    ]"#;

    fn assert_rest_table(schema: &SchemaFile, key: &str) {
        assert_eq!(schema.tables.len(), 1, "{schema:?}");
        let fields = schema
            .tables
            .get(key)
            .unwrap_or_else(|| panic!("{schema:?}"));
        let types: Vec<_> = fields.iter().map(|f| f.field_type.as_deref()).collect();
        assert_eq!(
            types,
            [
                Some("INT64"),
                Some("FLOAT64"),
                Some("BOOL"),
                Some("RECORD"),
                Some("RECORD")
            ]
        );
        assert_eq!(fields[0].mode.as_deref(), Some("REQUIRED"));
        assert_eq!(
            fields[2].mode.as_deref(),
            Some("NULLABLE"),
            "modes kept upper case"
        );
        let city = schema
            .field_path("orders", &["customer", "address", "city"])
            .unwrap()
            .unwrap();
        assert_eq!(city.field_type.as_deref(), Some("STRING"));
        let id = schema
            .field_path("ds.orders", &["customer", "id"])
            .unwrap()
            .unwrap();
        assert_eq!(id.field_type.as_deref(), Some("INT64"));
        let items = &fields[4];
        assert!(items.is_record() && items.is_repeated());
        let qty = schema
            .field_path("orders", &["items", "qty"])
            .unwrap()
            .unwrap();
        assert_eq!(qty.field_type.as_deref(), Some("INT64"));
    }

    #[test]
    fn every_table_layout_reads_the_same_tables() {
        let f = REST_FIELDS;
        let layouts = [
            format!(r#"{{"proj.ds.orders": {{"fields": {f}}}}}"#),
            format!(r#"{{"proj.ds.orders": {f}}}"#),
            format!(r#"{{"proj.ds.orders": {{"columns": {f}}}}}"#),
            format!(
                r#"{{"proj.ds.orders": {{"kind": "bigquery#table", "schema": {{"fields": {f}}}}}}}"#
            ),
            format!(r#"{{"`proj.ds.orders`": {{"fields": {f}}}}}"#),
            format!(r#"{{"PROJ.DS.Orders": {{"fields": {f}}}}}"#),
            format!(r#"{{"tables": {{"proj.ds.orders": {{"fields": {f}}}}}}}"#),
            format!(
                r#"{{"schemas": {{"proj.ds.orders": {{"type": "table", "fields": {f}}}}}, "errors": {{}}}}"#
            ),
            format!(
                r#"{{"version": 1, "tables": {{"proj.ds.orders": {{"schema": {{"fields": {f}}}}}}}}}"#
            ),
            format!(
                r#"{{"connections": {{"bigquery": {{"proj.ds.orders": {{"fields": {f}}}}}}}}}"#
            ),
            format!(
                r#"{{"connections": {{"bigquery": {{"schemas": {{"proj.ds.orders": {{"fields": {f}}}}}}}}}}}"#
            ),
            format!(
                r#"{{"tables": [{{"tableReference": {{"projectId": "proj", "datasetId": "ds", "tableId": "orders"}}, "schema": {{"fields": {f}}}}}]}}"#
            ),
            format!(r#"{{"schemas": [{{"tablePath": "proj.ds.orders", "fields": {f}}}]}}"#),
            format!(
                r#"[{{"tableReference": {{"projectId": "proj", "datasetId": "ds", "tableId": "orders"}}, "schema": {{"fields": {f}}}}}]"#
            ),
            format!("\u{feff}\n  {{\"proj.ds.orders\": {{\"fields\": {f}}}}}\n"),
        ];
        let first = tree(&layouts[0]);
        assert_rest_table(&first, "proj.ds.orders");
        for text in &layouts[1..] {
            assert_eq!(tree(text), first, "{text}");
        }
    }

    #[test]
    fn tables_named_like_wrappers_stay_tables() {
        let schema = tree(r#"{"tables": {"fields": ["a"]}, "schemas": [{"name": "b"}]}"#);
        assert_eq!(
            schema.tables.keys().collect::<Vec<_>>(),
            ["schemas", "tables"]
        );
        assert_eq!(schema.fields("schemas").unwrap()[0].name, "b");
        let schema = tree(r#"{"connections": {"columns": ["c"]}}"#);
        assert_eq!(schema.fields("connections").unwrap()[0].name, "c");
    }

    #[test]
    fn several_connections_and_datasets_merge_with_deterministic_lookup() {
        let text = r#"{"connections": {
            "warehouse": {"proj.sales.orders": ["id"], "proj.sales.items": ["id"]},
            "archive": {"tables": {"old.sales.orders": ["id"]}}
        }}"#;
        let schema = tree(text);
        assert_eq!(
            schema.tables.keys().collect::<Vec<_>>(),
            ["old.sales.orders", "proj.sales.items", "proj.sales.orders"]
        );
        assert_eq!(schema.resolve("items"), Some("proj.sales.items"));
        assert_eq!(
            schema.resolve("orders"),
            None,
            "a bare name two tables share"
        );
        assert_eq!(
            schema.resolve("`proj.sales.orders`"),
            Some("proj.sales.orders")
        );
        assert_eq!(tree(text), schema, "reading is deterministic");
    }

    #[test]
    fn column_names_and_null_keys_are_read() {
        let schema = tree(
            r#"{"ds.t": {"columns": [
                {"column_name": "a", "data_type": "integer"},
                {"name": "b", "type": null, "mode": null, "fields": null},
                {"name": "c", "type": "ARRAY<STRUCT<x INT64>>"},
                {"name": "d", "type": "STRUCT<x INTEGER>"}
            ]}}"#,
        );
        let fields = schema.fields("t").unwrap();
        assert_eq!(fields[0].field_type.as_deref(), Some("INT64"));
        assert_eq!(
            fields[1],
            SchemaField {
                name: "b".into(),
                ..SchemaField::default()
            }
        );
        assert!(fields[2].is_repeated());
        assert_eq!(
            fields[3].field_type.as_deref(),
            Some("STRUCT<x INTEGER>"),
            "kept as written"
        );
        let miss = schema.field_path("t", &["c", "x"]).unwrap().unwrap_err();
        assert_eq!(miss.reason, "record_fields_unknown");
    }

    #[test]
    fn malformed_trees_are_refused_without_skipping() {
        let cases: &[(&str, &str)] = &[
            (r#"{"t": {"fields": "a"}}"#, "is not a list"),
            (r#"{"t": {"columns": {"a": 1}}}"#, "is not a list"),
            (r#"{"t": {"schema": {"fields": 3}}}"#, "is not a list"),
            (
                r#"{"t": {"fields": ["a"], "columns": ["a"]}}"#,
                "more than once",
            ),
            (
                r#"{"t": {"fields": ["a"], "schema": {"fields": ["a"]}}}"#,
                "more than once",
            ),
            (
                r#"{"t": {"fields": ["a"]}, "u": {"description": "x"}}"#,
                "table u has no",
            ),
            (
                r#"{"t": {"fields": [{"type": "INT64"}]}}"#,
                "has no \"name\"",
            ),
            (r#"{"t": {"fields": [{"name": 3}]}}"#, "has no \"name\""),
            (r#"{"t": {"fields": [""]}}"#, "empty name"),
            (r#"{"t": {"fields": [1]}}"#, "neither a name nor an object"),
            (
                r#"{"t": {"fields": [{"name": "a", "type": 5}]}}"#,
                "type of field a",
            ),
            (
                r#"{"t": {"fields": [{"name": "a", "mode": "OPTIONAL"}]}}"#,
                "mode of field a",
            ),
            (
                r#"{"t": {"fields": [{"name": "a", "mode": true}]}}"#,
                "mode of field a",
            ),
            (
                r#"{"t": {"fields": [{"name": "a", "fields": "x"}]}}"#,
                "is not a list",
            ),
            (
                r#"{"t": {"fields": [{"name": "a", "fields": [], "columns": []}]}}"#,
                "both",
            ),
            (r#"{"t": {"fields": ["a", "A"]}}"#, "lists field A twice"),
            (
                r#"{"t": {"fields": [{"name": "r", "fields": ["x", "x"]}]}}"#,
                "lists field x twice",
            ),
            (r#"{"`ds.t`": ["a"], "DS.T": ["a"]}"#, "listed twice"),
            (
                r#"{"connections": {"a": {"ds.t": ["x"]}, "b": {"ds.t": ["x"]}}}"#,
                "listed twice",
            ),
            (
                r#"{"connections": {"a": ["x"]}}"#,
                "is not an object of tables",
            ),
            (r#"{"connections": {}}"#, "lists no tables"),
            (r#"{"tables": {}}"#, "lists no tables"),
            (r#"{"tables": {"ds.t": "x"}}"#, "table ds.t has no"),
            (
                r#"{"tables": {"ds.t": ["a"]}, "ds.u": ["b"]}"#,
                "listed beside",
            ),
            (
                r#"{"tables": {"ds.t": ["a"]}, "schemas": {"ds.u": ["b"]}}"#,
                "more than one",
            ),
            (
                r#"{"tables": [{"tableReference": {"datasetId": "ds"}, "fields": ["a"]}]}"#,
                "has no tableReference",
            ),
            (
                r#"{"tables": [{"tableReference": {"tableId": "t"}}]}"#,
                "table t has no",
            ),
            (r#"{"": ["a"]}"#, "empty name"),
            (
                r#"{"connections": {"a": {"connections": {"b": {"connections": {"c": {"connections": {"d": {"connections": {"e": {"t": ["x"]}}}}}}}}}}}"#,
                "wrapped more than",
            ),
        ];
        for (text, needle) in cases {
            let e = refused(text);
            assert!(e.contains(needle), "{text}: {e}");
            assert!(e.contains("snapshot.json"), "{text}: {e}");
        }
        let mut deep = String::from(r#"{"t": ["#);
        for _ in 0..=MAX_RECORD_DEPTH + 1 {
            deep.push_str(r#"{"name": "r", "fields": ["#);
        }
        for _ in 0..=MAX_RECORD_DEPTH + 1 {
            deep.push_str("]}");
        }
        deep.push_str("]}");
        assert!(refused(&deep).contains("levels deep"));
    }

    #[test]
    fn errors_name_the_file_and_tables_but_never_a_value() {
        let secret = "s3cr3t-value";
        for text in [
            format!(
                r#"{{"t": {{"fields": [{{"name": "a", "type": "INT64", "mode": "{secret}"}}]}}}}"#
            ),
            format!(r#"{{"t": {{"fields": [{{"name": "a", "type": ["{secret}"]}}]}}}}"#),
            format!(r#"{{"t": {{"fields": [{{"name": 7, "type": "{secret}"}}]}}}}"#),
            format!(r#"{{"t": {{"fields": "{secret}"}}}}"#),
            format!(r#"{{"tables": {{"ds.t": "{secret}"}}}}"#),
        ] {
            let e = refused(&text);
            assert!(!e.contains(secret), "{text}: {e}");
        }
        let path =
            std::env::temp_dir().join(format!("kumosql-schema-file-test-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let file = path.join("bad.json");
        std::fs::write(&file, r#"{"t": {"fields": [{"name": "a", "mode": "x"}]}}"#).unwrap();
        let e = SchemaFile::load(&file).unwrap_err().to_string();
        std::fs::remove_dir_all(&path).unwrap();
        assert!(
            e.starts_with("bad.json: ") || e.contains(" bad.json: "),
            "{e}"
        );
        assert!(
            !e.contains(&path.display().to_string()),
            "base name only: {e}"
        );
    }

    #[test]
    fn scalar_objects_and_row_lists_are_still_snapshots() {
        // one JSON line of INFORMATION_SCHEMA.COLUMNS
        let schema = tree(
            r#"{"table_schema": "ds", "table_name": "orders", "column_name": "id", "data_type": "INT64"}"#,
        );
        assert_eq!(schema.fields("orders").unwrap()[0].name, "id");
        // a JSON array of rows
        let schema = tree(
            r#"[{"table_schema": "ds", "table_name": "orders", "column_name": "id", "data_type": "INTEGER"},
                {"table_schema": "ds", "table_name": "orders", "column_name": "note", "data_type": "STRING"}]"#,
        );
        let fields = schema.fields("ds.orders").unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(
            fields[0].field_type.as_deref(),
            Some("INTEGER"),
            "rows keep their type text"
        );
        // JSON lines
        let schema = tree(
            "{\"table_name\": \"a\", \"column_name\": \"x\", \"data_type\": \"INT64\"}\n{\"table_name\": \"b\", \"column_name\": \"y\", \"data_type\": \"STRING\"}\n",
        );
        assert_eq!(schema.tables.len(), 2);
    }
}
