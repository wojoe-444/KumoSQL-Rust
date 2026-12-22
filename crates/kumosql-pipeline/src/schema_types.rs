//! What a schema file says beyond column names: the GoogleSQL type and nullability of every column,
//! as a [`TypeCatalog`], and how its tables are partitioned.

use std::collections::BTreeMap;

use kumosql_sql::ast::{Expr, Literal, Statement};
use kumosql_sql::printer::expr_to_sql;
use kumosql_types::partition_pruning::{
    catalog_partitioning, partitioning_from_expression, snapshot_partitioning, Partitioning,
};
use kumosql_types::{CatalogColumn, GType, TypeCatalog};
use serde_json::Value;

use crate::schema_file::{looks_like_create_table, parse_ddl_schema, SchemaField, SchemaFile};

/// Where the partitioning of [`schema_partitioning`] was read.
const SOURCE: &str = "schema file";

impl SchemaField {
    /// The GoogleSQL type: a record is a struct and a repeated field an array. `None` when any
    /// part of it is not written.
    pub fn gtype(&self) -> Option<GType> {
        GType::parse(&self.type_text()?)
    }

    fn type_text(&self) -> Option<String> {
        let written = self.field_type.as_deref()?.trim();
        let upper = written.to_ascii_uppercase();
        let base = if !self.fields.is_empty() && (upper == "RECORD" || upper == "STRUCT") {
            let members = self
                .fields
                .iter()
                .map(|f| Some(format!("`{}` {}", f.name, f.type_text()?)))
                .collect::<Option<Vec<_>>>()?;
            format!("STRUCT<{}>", members.join(", "))
        } else {
            written.to_owned()
        };
        let repeated = self
            .mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("repeated"));
        Some(if repeated && !upper.starts_with("ARRAY") {
            format!("ARRAY<{base}>")
        } else {
            base
        })
    }

    /// The field with a type written as text taken apart: `ARRAY<STRUCT<a INT64>>` becomes a
    /// repeated record with the field `a`. A type that cannot be read stays as written.
    pub fn expanded(&self) -> SchemaField {
        let mut field = self.clone();
        if !self.fields.is_empty() {
            field.field_type = Some("STRUCT".into());
            field.fields = self.fields.iter().map(SchemaField::expanded).collect();
            if self.is_repeated() {
                field.mode = Some("REPEATED".into());
            }
        } else if let Some(ty @ (GType::Array(_) | GType::Struct(_))) = self.gtype() {
            let read = field_of_type(&self.name, Some(&ty));
            field.field_type = read.field_type;
            field.fields = read.fields;
            field.mode = read.mode.or(field.mode);
        }
        field
    }

    /// Whether the column may hold NULL; `None` when the file does not say.
    pub fn nullable(&self) -> Option<bool> {
        match self.mode.as_deref()?.to_ascii_uppercase().as_str() {
            "REQUIRED" => Some(false),
            "NULLABLE" => Some(true),
            _ => None,
        }
    }
}

fn field_of_type(name: &str, ty: Option<&GType>) -> SchemaField {
    let mut field = match ty {
        Some(GType::Array(element)) => SchemaField {
            mode: Some("REPEATED".into()),
            ..field_of_type(name, element.as_deref())
        },
        Some(GType::Struct(members)) => SchemaField {
            field_type: Some("STRUCT".into()),
            fields: members
                .iter()
                .filter_map(|m| Some(field_of_type(m.name.as_deref()?, m.ty.as_ref())))
                .collect(),
            ..SchemaField::default()
        },
        Some(ty) if ty.is_complete() => SchemaField {
            field_type: Some(ty.to_string()),
            ..SchemaField::default()
        },
        _ => SchemaField::default(),
    };
    field.name = name.to_string();
    field
}

impl SchemaFile {
    /// The tables with the type and nullability of every column.
    pub fn type_catalog(&self) -> TypeCatalog {
        let mut catalog = TypeCatalog::new();
        for (name, fields) in &self.tables {
            catalog.add_table_columns(
                name,
                fields
                    .iter()
                    .map(|f| CatalogColumn {
                        name: f.name.clone(),
                        ty: f.gtype(),
                        nullable: f.nullable(),
                    })
                    .collect(),
            );
        }
        catalog
    }

    /// Fill in the mode of every column that `text`, the text this file was read from, states
    /// outside of it: the `is_nullable` of an `INFORMATION_SCHEMA.COLUMNS` export, and DDL, where a
    /// column without `NOT NULL` may be NULL. A DDL primary key column stays as it is.
    pub fn with_nullability_of(mut self, text: &str) -> SchemaFile {
        let text = text.trim_start_matches('\u{feff}').trim();
        if !text.starts_with(['{', '[']) && looks_like_create_table(text) {
            let Ok(ddl) = parse_ddl_schema(text) else {
                return self;
            };
            for (table, fields) in &mut self.tables {
                let keys = ddl.unique_keys.get(table);
                for field in fields.iter_mut().filter(|f| f.mode.is_none()) {
                    let in_key = keys.is_some_and(|keys| {
                        keys.iter()
                            .flatten()
                            .any(|c| kumosql_core::names::same(c, &field.name))
                    });
                    if ddl.schema.tables.contains_key(table) && !in_key {
                        field.mode = Some("NULLABLE".into());
                    }
                }
            }
        } else if let Ok(snapshot) = kumosql_types::parse_schema_snapshot(text, None, SOURCE, None)
        {
            for (table, fields) in &mut self.tables {
                for field in fields.iter_mut().filter(|f| f.mode.is_none()) {
                    field.mode = snapshot
                        .column_is_nullable(table, &field.name)
                        .map(|yes| if yes { "NULLABLE" } else { "REQUIRED" }.into());
                }
            }
        }
        self
    }
}

/// How the tables of schema text are partitioned, by lower-case table name: the marks of an
/// `INFORMATION_SCHEMA.COLUMNS` export, the `PARTITION BY` of `CREATE TABLE` DDL, or the
/// partitioning of `tables.get` answers. A table that is not listed is not known to be partitioned.
pub fn schema_partitioning(text: &str) -> BTreeMap<String, Partitioning> {
    let text = text.trim_start_matches('\u{feff}').trim();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let mut out = BTreeMap::new();
        table_answers(&value, &mut out);
        if !out.is_empty() {
            return out;
        }
    }
    if let Ok(snapshot) = kumosql_types::parse_schema_snapshot(text, None, SOURCE, None) {
        return snapshot
            .tables()
            .iter()
            .filter_map(|(table, columns)| {
                let rows: Vec<_> = columns
                    .iter()
                    .map(|c| {
                        (
                            c.column.clone(),
                            c.data_type.clone(),
                            c.is_partitioning,
                            c.require_partition_filter,
                        )
                    })
                    .collect();
                Some((table.clone(), from_file(snapshot_partitioning(&rows).0?)))
            })
            .collect();
    }
    ddl_partitioning(text)
}

fn from_file(partitioning: Partitioning) -> Partitioning {
    Partitioning {
        source: SOURCE.into(),
        ..partitioning
    }
}

/// Every `tables.get` answer in `value`: one, a list of them, or a list under `tables`.
fn table_answers(value: &Value, out: &mut BTreeMap<String, Partitioning>) {
    if let Value::Array(items) = value {
        for item in items {
            table_answers(item, out);
        }
        return;
    }
    let part = |key: &str| {
        value["tableReference"][key]
            .as_str()
            .filter(|s| !s.is_empty())
    };
    if let Some(table) = part("tableId") {
        let name: Vec<&str> = [part("projectId"), part("datasetId"), Some(table)]
            .into_iter()
            .flatten()
            .collect();
        let layout = kumosql_bq::catalog::partitioning_of(value);
        if let Some(found) = catalog_partitioning(layout.as_ref()) {
            out.insert(name.join(".").to_lowercase(), from_file(found));
        }
    } else if let Some(tables @ Value::Array(_)) = value.get("tables") {
        table_answers(tables, out);
    }
}

fn ddl_partitioning(text: &str) -> BTreeMap<String, Partitioning> {
    let mut out = BTreeMap::new();
    for statement in kumosql_sql::scripts::split_script(text) {
        let Ok(Statement::CreateTable(table)) = kumosql_sql::parse_statement(&statement.text)
        else {
            continue;
        };
        let name = table.name.dotted().replace('`', "").to_lowercase();
        // The last definition of a table wins, as for its columns.
        out.remove(&name);
        let Some(expression) = &table.partition_by else {
            continue;
        };
        let column_type = |column: &str| {
            table
                .columns
                .iter()
                .find(|c| c.name.value.eq_ignore_ascii_case(column))
                .and_then(|c| GType::from_data_type(&c.data_type))
                .map(|t| t.to_string())
        };
        let Some(mut found) =
            partitioning_from_expression(&expr_to_sql(expression), &column_type).map(from_file)
        else {
            continue;
        };
        found.require_filter = table.options.iter().find_map(|option| match &option.value {
            Expr::Literal(Literal::Bool(required))
                if option
                    .name
                    .value
                    .eq_ignore_ascii_case("require_partition_filter") =>
            {
                Some(*required)
            }
            _ => None,
        });
        out.insert(name, found);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_keep_their_types_and_nullability() {
        let schema = SchemaFile::parse(
            r#"{"d.t": [
                {"name": "id", "type": "INT64", "mode": "REQUIRED"},
                {"name": "tags", "type": "STRING", "mode": "REPEATED"},
                {"name": "place", "type": "RECORD", "fields": [{"name": "city", "type": "STRING"}]},
                {"name": "mystery"}
            ]}"#,
            "schema",
        )
        .unwrap();
        let catalog = schema.type_catalog();
        let columns = catalog.lookup("t").unwrap();
        let types: Vec<Option<String>> = columns
            .iter()
            .map(|c| c.ty.as_ref().map(ToString::to_string))
            .collect();
        assert_eq!(types[0].as_deref(), Some("INT64"));
        assert_eq!(types[1].as_deref(), Some("ARRAY<STRING>"));
        assert!(types[2].as_deref().unwrap().starts_with("STRUCT<"));
        assert_eq!(types[3], None);
        assert_eq!(catalog.column_nullable("d.t", "id"), Some(false));
        assert_eq!(catalog.column_nullable("d.t", "mystery"), None);
    }

    #[test]
    fn a_type_written_as_text_is_taken_apart() {
        let field = |ty: &str, mode: Option<&str>| {
            SchemaField {
                name: "f".into(),
                field_type: Some(ty.into()),
                mode: mode.map(String::from),
                ..SchemaField::default()
            }
            .expanded()
        };
        let events = field("ARRAY<STRUCT<at TIMESTAMP, tags ARRAY<STRING>>>", None);
        assert!(events.is_repeated());
        assert_eq!(events.field_type.as_deref(), Some("STRUCT"));
        assert_eq!(events.fields[0].field_type.as_deref(), Some("TIMESTAMP"));
        assert!(events.fields[1].is_repeated());
        assert_eq!(events.fields[1].field_type.as_deref(), Some("STRING"));
        let place = field("STRUCT<city STRING>", Some("REQUIRED"));
        assert_eq!(place.mode.as_deref(), Some("REQUIRED"));
        assert_eq!(place.fields[0].name, "city");
        for kept in ["NUMERIC(10, 2)", "RECORD", "FOO"] {
            assert_eq!(field(kept, None).field_type.as_deref(), Some(kept));
        }
        let ids = field("INT64", Some("REPEATED"));
        assert!(ids.is_repeated());
        assert_eq!(ids.field_type.as_deref(), Some("INT64"));
    }

    #[test]
    fn ddl_and_exports_say_which_columns_may_be_null() {
        let nullable = |text: &str, column: &str| {
            SchemaFile::parse(text, "schema")
                .unwrap()
                .with_nullability_of(text)
                .type_catalog()
                .column_nullable("d.t", column)
        };
        let ddl =
            "CREATE TABLE d.t (id INT64 NOT NULL, k INT64, v STRING, PRIMARY KEY (k) NOT ENFORCED)";
        assert_eq!(nullable(ddl, "id"), Some(false));
        assert_eq!(nullable(ddl, "v"), Some(true));
        assert_eq!(nullable(ddl, "k"), None);
        let export = "table_schema,table_name,column_name,data_type,is_nullable\n\
                      d,t,id,INT64,NO\nd,t,v,STRING,YES\nd,t,w,STRING,\n";
        assert_eq!(nullable(export, "id"), Some(false));
        assert_eq!(nullable(export, "v"), Some(true));
        assert_eq!(nullable(export, "w"), None);
        assert_eq!(
            nullable(r#"{"d.t": [{"name": "v", "type": "INT64"}]}"#, "v"),
            None
        );
    }

    #[test]
    fn partitioning_is_read_from_every_format_that_has_it() {
        let ddl = schema_partitioning(
            "CREATE TABLE `p.d.Events` (ts TIMESTAMP, id INT64) PARTITION BY DATE(ts)
             OPTIONS (require_partition_filter = TRUE);
             CREATE TABLE d.plain (id INT64);",
        );
        assert_eq!(ddl.keys().collect::<Vec<_>>(), ["p.d.events"]);
        assert_eq!(ddl["p.d.events"].column, "ts");
        assert_eq!(ddl["p.d.events"].column_type.as_deref(), Some("TIMESTAMP"));
        assert_eq!(ddl["p.d.events"].require_filter, Some(true));

        let export = schema_partitioning(
            "table_schema,table_name,column_name,data_type,is_partitioning_column\n\
             d,events,day,DATE,YES\nd,events,id,INT64,NO\nd,plain,id,INT64,NO\n",
        );
        assert_eq!(export.keys().collect::<Vec<_>>(), ["d.events"]);
        assert_eq!(export["d.events"].column, "day");
        assert_eq!(export["d.events"].source, SOURCE);

        let answers = schema_partitioning(
            r#"{"tables": [{"tableReference": {"projectId": "p", "datasetId": "d", "tableId": "T"},
                "schema": {"fields": [{"name": "day", "type": "DATE"}]},
                "timePartitioning": {"type": "DAY", "field": "day"},
                "requirePartitionFilter": true}]}"#,
        );
        assert_eq!(answers["p.d.t"].column, "day");
        assert_eq!(answers["p.d.t"].require_filter, Some(true));
        assert!(schema_partitioning("not a schema").is_empty());
    }
}
