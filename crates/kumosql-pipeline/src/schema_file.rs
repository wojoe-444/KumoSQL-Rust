//! A table schema file with nested records, read offline.
//!
//! Two shapes are read. The nested shape maps each table to its BigQuery-style fields, a `RECORD`
//! (or `STRUCT`) field holding its own `fields`:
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
//! A field may be a bare name (type unknown), `data_type` is accepted for `type`, and a table may
//! map straight to its field list. Anything else is read as a [`kumosql_types::SchemaSnapshot`]
//! (`INFORMATION_SCHEMA.COLUMNS` rows as CSV, JSON lines or a JSON array), one flat field per
//! column. Table lookups take any spelling (`proj.ds.t`, `ds.t`, `t`, backticks allowed),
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
    /// Read a schema file: the nested shape when the text is one JSON object of tables, `CREATE
    /// TABLE` DDL, else an `INFORMATION_SCHEMA.COLUMNS` snapshot.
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
        if trimmed.starts_with('{') {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
                if is_nested(&map) {
                    return nested(&map, source);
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

/// Whether a JSON object reads as `{table: {fields: [...]}}` or `{table: [...]}`.
fn is_nested(map: &serde_json::Map<String, Value>) -> bool {
    !map.is_empty()
        && map.values().all(|v| match v {
            Value::Array(_) => true,
            Value::Object(o) => matches!(o.get("fields"), Some(Value::Array(_))),
            _ => false,
        })
}

fn nested(map: &serde_json::Map<String, Value>, source: &str) -> Result<SchemaFile> {
    let mut tables = BTreeMap::new();
    for (table, value) in map {
        let list = match value {
            Value::Array(a) => a,
            Value::Object(o) => o.get("fields").and_then(Value::as_array).expect("checked"),
            _ => unreachable!("checked"),
        };
        let fields = field_list(list, source, table, 0)?;
        tables.insert(normalize(table), fields);
    }
    Ok(SchemaFile { tables })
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
                let name = o.get("name").and_then(Value::as_str).ok_or_else(|| {
                    PipelineError::Invalid(format!(
                        "{source}: a field of table {table} has no \"name\""
                    ))
                })?;
                let field_type = o
                    .get("type")
                    .or_else(|| o.get("data_type"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mode = o.get("mode").and_then(Value::as_str).map(str::to_string);
                let fields = match o.get("fields") {
                    Some(Value::Array(children)) => field_list(children, source, table, depth + 1)?,
                    _ => Vec::new(),
                };
                Ok(SchemaField {
                    name: name.to_string(),
                    field_type,
                    mode,
                    fields,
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
}
