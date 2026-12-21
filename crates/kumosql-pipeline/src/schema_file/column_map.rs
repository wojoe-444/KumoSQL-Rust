//! The column-map shape of a schema file, as catalog and profiling tools write it: each table
//! name maps to an object whose `columns` object is keyed by column name.
//!
//! ```text
//! {
//!   "proj.ds.orders": {
//!     "columns": {
//!       "order_id": {"type": "STRING", "mode": "REQUIRED", "description": "..."},
//!       "items": {"type": "RECORD", "mode": "REPEATED", "fields": {"sku": {"type": "STRING"}}},
//!       "note": "STRING"
//!     }
//!   }
//! }
//! ```
//!
//! The document is rewritten to the nested field-list shape and read by the same code, so a
//! column map means exactly what the equivalent field list means. Columns keep the order of the
//! file (a `SELECT *` over the table expands in that order). A column is an object (`type`,
//! `mode`, `fields` as a map or a list; `description` and other keys are ignored) or a type name.
//! The legacy BigQuery names `INTEGER`, `FLOAT` and `BOOLEAN` become `INT64`, `FLOAT64` and
//! `BOOL`; `RECORD` is kept, as in BigQuery table metadata.
//!
//! The shape is tried only when no other shape reads the document, so every schema file that
//! loaded before loads the same way.

use std::collections::HashSet;
use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use super::SchemaFile;
use super::{extract_table_field_list, is_sql_select_entry, is_sql_snapshot_key, nested};
use crate::error::{PipelineError, Result};

const MAX_DEPTH: usize = 15;

const NOT_A_TABLE: &str = "every table needs a \"columns\" map or a field list";
const BAD_COLUMN: &str = "each column must be an object or a type name";
const EMPTY_NAME: &str = "a column has an empty name";
const DUPLICATE: &str = "a column is listed twice";
const BAD_TYPE: &str = "a column's \"type\" must be a string";
const BAD_MODE: &str = "a column's \"mode\" must be NULLABLE, REQUIRED or REPEATED";
const BAD_FIELDS: &str = "a column's \"fields\" must be a map or a list";
const TOO_DEEP: &str = "records nest more than 15 levels deep";

const REASONS: [&str; 8] = [
    NOT_A_TABLE,
    BAD_COLUMN,
    EMPTY_NAME,
    DUPLICATE,
    BAD_TYPE,
    BAD_MODE,
    BAD_FIELDS,
    TOO_DEEP,
];

const MARK: &str = "column map: ";

/// Why a column-map schema document was refused, as a fixed sentence that names no table,
/// column or value (safe to show where names are withheld); `None` for any other error.
pub fn column_map_reason(err: &PipelineError) -> Option<&'static str> {
    let PipelineError::Invalid(message) = err else {
        return None;
    };
    REASONS
        .into_iter()
        .find(|reason| message.contains(&format!("{MARK}{reason} (")))
}

fn invalid(source: &str, reason: &str, table: &str, column: Option<&str>) -> PipelineError {
    let column = column.map(|c| format!(", column {c}")).unwrap_or_default();
    PipelineError::Invalid(format!("{source}: {MARK}{reason} (table {table}{column})"))
}

/// Read `text` (JSON or YAML) as a column map; `Ok(None)` when it is not one.
pub(super) fn parse(text: &str, source: &str) -> Result<Option<SchemaFile>> {
    let doc = match serde_json::from_str::<Ordered>(text) {
        Ok(doc) => doc,
        Err(_) => match serde_yaml::from_str::<Ordered>(text) {
            Ok(doc) => doc,
            Err(_) => return Ok(None),
        },
    };
    let Ordered::Object(tables) = doc else {
        return Ok(None);
    };
    if !tables.iter().any(|(_, table)| columns_map(table).is_some()) {
        return Ok(None);
    }
    let mut map = Map::new();
    for (name, table) in tables {
        let value = table_value(&name, table, source)?;
        map.insert(name, value);
    }
    nested(&map, source).map(Some)
}

/// The `columns` object of a table object, when it is a map.
fn columns_map(table: &Ordered) -> Option<&[(String, Ordered)]> {
    let Ordered::Object(entries) = table else {
        return None;
    };
    entries.iter().find_map(|(k, v)| match v {
        Ordered::Object(columns) if k == "columns" => Some(columns.as_slice()),
        _ => None,
    })
}

/// One table rewritten to the field-list shape; tables already in that shape pass through.
fn table_value(name: &str, table: Ordered, source: &str) -> Result<Value> {
    let Ordered::Object(entries) = table else {
        return match table.into_value() {
            list @ Value::Array(_) => Ok(list),
            _ => Err(invalid(source, NOT_A_TABLE, name, None)),
        };
    };
    let mut out = Map::new();
    let mut columns = None;
    for (key, value) in entries {
        match value {
            Ordered::Object(map) if key == "columns" => columns = Some(map),
            other => {
                out.insert(key, other.into_value());
            }
        }
    }
    let listed = extract_table_field_list(&out).is_some();
    match columns {
        // A `fields` or `schema` list wins over a `columns` map, as it does in a document
        // without column maps; the map is left as written.
        Some(columns) if listed => {
            out.insert("columns".into(), Ordered::Object(columns).into_value());
        }
        Some(columns) => {
            let list = column_list(columns, source, name, "", 0)?;
            out.insert("columns".into(), Value::Array(list));
        }
        None => {
            let skipped = is_sql_snapshot_key(name) || is_sql_select_entry(&out);
            if !skipped && !listed {
                return Err(invalid(source, NOT_A_TABLE, name, None));
            }
        }
    }
    Ok(Value::Object(out))
}

fn column_list(
    columns: Vec<(String, Ordered)>,
    source: &str,
    table: &str,
    parent: &str,
    depth: usize,
) -> Result<Vec<Value>> {
    let at = |path: &str| (!path.is_empty()).then(|| path.to_string());
    if depth > MAX_DEPTH {
        return Err(invalid(source, TOO_DEEP, table, at(parent).as_deref()));
    }
    let mut seen = HashSet::new();
    let mut list = Vec::with_capacity(columns.len());
    for (name, column) in columns {
        if name.trim().is_empty() {
            return Err(invalid(source, EMPTY_NAME, table, at(parent).as_deref()));
        }
        let path = if parent.is_empty() {
            name.clone()
        } else {
            format!("{parent}.{name}")
        };
        if !seen.insert(name.clone()) {
            return Err(invalid(source, DUPLICATE, table, Some(&path)));
        }
        let mut field = Map::new();
        match column {
            Ordered::Scalar(Value::String(t)) => {
                field.insert("type".into(), Value::String(canonical_type(&t)));
            }
            Ordered::Object(entries) => {
                for (key, value) in entries {
                    match (key.as_str(), value) {
                        ("name", _)
                        | ("type" | "mode" | "fields", Ordered::Scalar(Value::Null)) => {}
                        ("type", Ordered::Scalar(Value::String(t))) => {
                            field.insert("type".into(), Value::String(canonical_type(&t)));
                        }
                        ("type", _) => return Err(invalid(source, BAD_TYPE, table, Some(&path))),
                        ("mode", Ordered::Scalar(Value::String(m))) => {
                            let mode = m.trim().to_ascii_uppercase();
                            if !matches!(mode.as_str(), "NULLABLE" | "REQUIRED" | "REPEATED") {
                                return Err(invalid(source, BAD_MODE, table, Some(&path)));
                            }
                            field.insert("mode".into(), Value::String(mode));
                        }
                        ("mode", _) => return Err(invalid(source, BAD_MODE, table, Some(&path))),
                        ("fields", Ordered::Object(children)) => {
                            let children = column_list(children, source, table, &path, depth + 1)?;
                            field.insert("fields".into(), Value::Array(children));
                        }
                        ("fields", Ordered::Array(items)) => {
                            field.insert("fields".into(), Ordered::Array(items).into_value());
                        }
                        ("fields", _) => {
                            return Err(invalid(source, BAD_FIELDS, table, Some(&path)))
                        }
                        (other_key, other) => {
                            field.insert(other_key.to_string(), other.into_value());
                        }
                    }
                }
            }
            _ => return Err(invalid(source, BAD_COLUMN, table, Some(&path))),
        }
        field.insert("name".into(), Value::String(name));
        list.push(Value::Object(field));
    }
    Ok(list)
}

/// The standard name of a legacy BigQuery type name; any other type as written.
fn canonical_type(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "INTEGER" => "INT64".into(),
        "FLOAT" => "FLOAT64".into(),
        "BOOLEAN" => "BOOL".into(),
        _ => raw.trim().to_string(),
    }
}

/// A JSON or YAML value whose objects keep the order of the file.
enum Ordered {
    Scalar(Value),
    Array(Vec<Ordered>),
    Object(Vec<(String, Ordered)>),
}

impl Ordered {
    fn into_value(self) -> Value {
        match self {
            Ordered::Scalar(value) => value,
            Ordered::Array(items) => {
                Value::Array(items.into_iter().map(Self::into_value).collect())
            }
            Ordered::Object(entries) => Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, v.into_value()))
                    .collect(),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(OrderedVisitor)
    }
}

struct OrderedVisitor;

impl<'de> Visitor<'de> for OrderedVisitor {
    type Value = Ordered;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON or YAML value")
    }

    fn visit_bool<E>(self, v: bool) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::Bool(v)))
    }

    fn visit_i64<E>(self, v: i64) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(v)))
    }

    fn visit_u64<E>(self, v: u64) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(v)))
    }

    fn visit_f64<E>(self, v: f64) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(
            serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number),
        ))
    }

    fn visit_str<E>(self, v: &str) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::String(v.to_string())))
    }

    fn visit_string<E>(self, v: String) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::String(v)))
    }

    fn visit_none<E>(self) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::Null))
    }

    fn visit_unit<E>(self) -> std::result::Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::Null))
    }

    fn visit_some<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Ordered, D::Error> {
        Ordered::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Ordered, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Ordered::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Ordered, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry::<String, Ordered>()? {
            entries.push(entry);
        }
        Ok(Ordered::Object(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(schema: &SchemaFile, table: &str) -> Vec<String> {
        schema
            .fields(table)
            .unwrap()
            .iter()
            .map(|f| f.name.clone())
            .collect()
    }

    #[test]
    fn flat_columns_keep_file_order_and_ignore_unknown_keys() {
        let text = r#"{
          "proj.ds.orders": {
            "description": "Orders, one row each.",
            "row_count": 12,
            "columns": {
              "zeta": {"type": "STRING", "description": "Last letter", "tags": ["pii"], "stats": {"nulls": 0}},
              "amount": {"type": "NUMERIC", "mode": "nullable"},
              "count": {"type": "INTEGER"},
              "ratio": {"type": "FLOAT"},
              "flag": {"type": "BOOLEAN", "mode": "REQUIRED"},
              "note": "STRING",
              "unknown": {}
            }
          }
        }"#;
        let schema = SchemaFile::parse(text, "s.json").unwrap();
        assert_eq!(
            names(&schema, "orders"),
            ["zeta", "amount", "count", "ratio", "flag", "note", "unknown"]
        );
        let fields = schema.fields("orders").unwrap();
        let types: Vec<Option<&str>> = fields.iter().map(|f| f.field_type.as_deref()).collect();
        assert_eq!(
            types,
            [
                Some("STRING"),
                Some("NUMERIC"),
                Some("INT64"),
                Some("FLOAT64"),
                Some("BOOL"),
                Some("STRING"),
                None
            ]
        );
        assert_eq!(fields[1].mode.as_deref(), Some("NULLABLE"));
        assert_eq!(fields[4].mode.as_deref(), Some("REQUIRED"));
        assert_eq!(
            schema.column_source("orders"),
            Some(crate::schema_file::ColumnSource::Declared)
        );
        let snapshot = schema.to_snapshot("s");
        let flag = &snapshot.columns_of("proj.ds.orders").unwrap()[4];
        assert_eq!(flag.is_nullable, Some(false));
        let source = schema.to_source_schema();
        let order: Vec<&String> = source["proj.ds.orders"].keys().collect();
        assert_eq!(order[..3], ["zeta", "amount", "count"]);
    }

    #[test]
    fn nested_and_repeated_records() {
        let text = r#"{
          "proj.ds.orders": {"columns": {
            "order_id": {"type": "STRING", "mode": "REQUIRED"},
            "items": {"type": "RECORD", "mode": "REPEATED", "fields": {
              "sku": {"type": "STRING"},
              "price": {"type": "RECORD", "fields": {"value": {"type": "NUMERIC"}, "currency": "STRING"}}
            }},
            "customer": {"type": "STRUCT", "fields": [{"name": "id", "type": "INT64"}]},
            "tags": {"type": "STRING", "mode": "REPEATED"}
          }}
        }"#;
        let schema = SchemaFile::parse(text, "s.json").unwrap();
        let items = schema.field_path("orders", &["items"]).unwrap().unwrap();
        assert!(items.is_record() && items.is_repeated());
        let children: Vec<&str> = items.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(children, ["sku", "price"]);
        let currency = schema
            .field_path("orders", &["items", "price", "currency"])
            .unwrap()
            .unwrap();
        assert_eq!(currency.field_type.as_deref(), Some("STRING"));
        let id = schema
            .field_path("orders", &["customer", "id"])
            .unwrap()
            .unwrap();
        assert_eq!(id.field_type.as_deref(), Some("INT64"));
        let tags = schema.field_path("orders", &["tags"]).unwrap().unwrap();
        assert!(tags.is_repeated() && !tags.is_record());
        let miss = schema
            .field_path("orders", &["items", "qty"])
            .unwrap()
            .unwrap_err();
        assert_eq!(miss.reason, "no_such_field");
    }

    #[test]
    fn yaml_and_mixed_tables() {
        let yaml = "proj.ds.orders:\n  columns:\n    b: {type: INT64}\n    a:\n      type: STRING\n      description: x\nproj.ds.regions:\n  fields:\n    - {name: id, type: INT64}\n";
        let schema = SchemaFile::parse(yaml, "s.yaml").unwrap();
        assert_eq!(names(&schema, "orders"), ["b", "a"]);
        assert_eq!(names(&schema, "regions"), ["id"]);
        let marked = r#"{"t": {"column_source": "snapshot", "columns": {"c": "DATE"}}}"#;
        let schema = SchemaFile::parse(marked, "s.json").unwrap();
        assert_eq!(
            schema.column_source("t"),
            Some(crate::schema_file::ColumnSource::Snapshot)
        );
    }

    #[test]
    fn existing_shapes_are_not_column_maps() {
        // A `columns` list (field list or snapshot rows) still reads as before.
        let list = r#"{"t": {"columns": [{"name": "c", "type": "INT64"}]}}"#;
        assert_eq!(
            SchemaFile::parse(list, "s.json")
                .unwrap()
                .fields("t")
                .unwrap()[0]
                .name,
            "c"
        );
        let rows =
            r#"{"columns": [{"table_name": "t", "column_name": "c", "data_type": "INT64"}]}"#;
        assert_eq!(
            SchemaFile::parse(rows, "s.json")
                .unwrap()
                .fields("t")
                .unwrap()[0]
                .name,
            "c"
        );
        // A field list beside a `columns` map wins, with or without other column-map tables.
        for text in [
            r#"{"t": {"columns": {"c": "INT64"}, "fields": [{"name": "d"}]}}"#,
            r#"{"t": {"columns": {"c": "INT64"}, "fields": [{"name": "d"}]}, "u": {"columns": {"e": "DATE"}}}"#,
        ] {
            assert_eq!(
                names(&SchemaFile::parse(text, "s.json").unwrap(), "t"),
                ["d"]
            );
        }
        // No table has a `columns` map: the old error, not a column-map one.
        let err = SchemaFile::parse(r#"{"t": {"description": "x"}}"#, "s.json").unwrap_err();
        assert_eq!(column_map_reason(&err), None);
    }

    #[test]
    fn malformed_column_maps_name_the_problem_without_values() {
        let cases = [
            (r#"{"t": {"columns": {"c": 5}}}"#, BAD_COLUMN),
            (r#"{"t": {"columns": {"c": ["secret_value"]}}}"#, BAD_COLUMN),
            (r#"{"t": {"columns": {"c": {"type": 3}}}}"#, BAD_TYPE),
            (
                r#"{"t": {"columns": {"c": {"type": "INT64", "mode": "secret_value"}}}}"#,
                BAD_MODE,
            ),
            (
                r#"{"t": {"columns": {"c": {"type": "RECORD", "fields": "secret_value"}}}}"#,
                BAD_FIELDS,
            ),
            (r#"{"t": {"columns": {" ": "INT64"}}}"#, EMPTY_NAME),
            (
                r#"{"t": {"columns": {"c": "INT64", "c": "STRING"}}}"#,
                DUPLICATE,
            ),
            (
                r#"{"t": {"columns": {"c": "INT64"}}, "u": "secret_value"}"#,
                NOT_A_TABLE,
            ),
        ];
        for (text, reason) in cases {
            let err = SchemaFile::parse(text, "s.json").unwrap_err();
            assert_eq!(column_map_reason(&err), Some(reason), "{text}");
            assert!(!err.to_string().contains("secret_value"), "{err}");
        }
        let err = SchemaFile::parse(
            r#"{"t": {"columns": {"r": {"fields": {"s": {"mode": "x"}}}}}}"#,
            "s.json",
        )
        .unwrap_err();
        assert!(err.to_string().contains("table t, column r.s"), "{err}");

        let mut deep = String::from(r#"{"type": "STRING"}"#);
        for _ in 0..20 {
            deep = format!(r#"{{"type": "RECORD", "fields": {{"x": {deep}}}}}"#);
        }
        let err = SchemaFile::parse(&format!(r#"{{"t": {{"columns": {{"x": {deep}}}}}}}"#), "s")
            .unwrap_err();
        assert_eq!(column_map_reason(&err), Some(TOO_DEEP));
    }
}
