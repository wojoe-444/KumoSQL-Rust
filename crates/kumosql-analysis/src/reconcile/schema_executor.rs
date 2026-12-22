//! A [`ReconcileExecutor`] that answers from a [`SchemaFile`] alone, for writing the comparison
//! query without a warehouse.

use std::collections::BTreeMap;

use kumosql_pipeline::{Pipeline, SchemaField, SchemaFile};
use serde_json::Value;

use super::{Column, ReconcileError, ReconcileExecutor};
use crate::data_profile::{Executor, Node, ProfileError};

fn schema_field_to_node(field: &SchemaField) -> Node {
    let field = &field.expanded();
    let children = if field.fields.is_empty() {
        None
    } else {
        Some(field.fields.iter().map(schema_field_to_node).collect())
    };
    Node {
        name: field.name.clone(),
        r#type: field.field_type.clone().unwrap_or_default(),
        repeated: field.is_repeated(),
        children,
    }
}

fn schema_field_to_column(field: &SchemaField) -> Column {
    Column {
        name: field.name.clone(),
        r#type: field.field_type.clone().unwrap_or_default(),
        repeated: field.is_repeated(),
        fields: field.fields.iter().map(schema_field_to_column).collect(),
    }
}

/// Offline [`ReconcileExecutor`] backed purely by a [`SchemaFile`]. Never executes SQL.
pub struct SchemaExecutor<'a> {
    schema: &'a SchemaFile,
}

impl<'a> SchemaExecutor<'a> {
    pub fn new(schema: &'a SchemaFile) -> Self {
        Self { schema }
    }

    fn resolve_table_columns(&self, name: &str) -> Result<Vec<Column>, ProfileError> {
        let fields = self
            .schema
            .fields(name)
            .ok_or_else(|| ProfileError::Invalid("table not found in schema".into()))?;
        Ok(fields.iter().map(schema_field_to_column).collect())
    }

    pub(crate) fn query_columns(&self, sql: &str) -> Result<Vec<Column>, ProfileError> {
        let pipeline = Pipeline::from_sql_with_schema(sql, Some(self.schema));
        let key = if pipeline.models.contains_key("query") {
            "query".to_string()
        } else if let Some(last) = pipeline
            .topological_order()
            .iter()
            .rev()
            .find(|k| pipeline.models.contains_key(*k))
        {
            last.clone()
        } else {
            return Err(ProfileError::Invalid(
                "could not derive output columns for query".into(),
            ));
        };
        let names = pipeline.output_columns(&key);
        if names.is_empty() || names.iter().any(|c| c.is_empty() || c == "*") {
            return Err(ProfileError::Invalid(
                "could not determine explicit output columns for query".into(),
            ));
        }
        let mut type_hints: BTreeMap<String, Column> = BTreeMap::new();
        if let Ok(parsed) = kumosql_sql::parse_query(sql) {
            for dep in parsed.referenced_tables() {
                if let Some(fields) = self.schema.fields(&dep.dotted()) {
                    for f in fields {
                        type_hints
                            .entry(f.name.to_ascii_lowercase())
                            .or_insert_with(|| schema_field_to_column(f));
                    }
                }
            }
        }
        let mut cols = Vec::with_capacity(names.len());
        for name in names {
            if let Some(hint) = type_hints.get(&name.to_ascii_lowercase()) {
                let mut col = hint.clone();
                col.name = name;
                cols.push(col);
            } else {
                cols.push(Column::new(&name, ""));
            }
        }
        Ok(cols)
    }
}

impl Executor for SchemaExecutor<'_> {
    fn dialect(&self) -> &str {
        "bigquery"
    }

    fn table_sql(&self, table: &str) -> Result<String, ProfileError> {
        let resolved = self
            .schema
            .resolve(table)
            .ok_or_else(|| ProfileError::Invalid("table not found in schema".into()))?;
        // BigQuery table names are case-sensitive and a schema file folds them: the parts the
        // caller wrote keep their spelling.
        let written = table.replace('`', "");
        let folded = resolved.len().saturating_sub(written.trim().len());
        let spelled = match resolved.get(folded..) {
            Some(end) if end.eq_ignore_ascii_case(written.trim()) => {
                format!("{}{}", &resolved[..folded], written.trim())
            }
            _ => resolved.to_string(),
        };
        Ok(format!("`{spelled}`"))
    }

    fn fields(&self, table: &str) -> Result<Vec<Node>, ProfileError> {
        let fields = self
            .schema
            .fields(table)
            .ok_or_else(|| ProfileError::Invalid("table not found in schema".into()))?;
        Ok(fields.iter().map(schema_field_to_node).collect())
    }

    fn run(&mut self, _sql: &str) -> Result<Vec<BTreeMap<String, Value>>, ProfileError> {
        Err(ProfileError::Invalid(
            "offline schema executor does not run queries".into(),
        ))
    }
}

impl ReconcileExecutor for SchemaExecutor<'_> {
    fn as_executor(&self) -> &dyn Executor {
        self
    }

    fn columns(&mut self, source: &str) -> Result<Vec<Column>, ReconcileError> {
        let trimmed = source.trim();
        let inner = trimmed
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .map(str::trim);
        if let Some(sql) = inner {
            self.query_columns(sql)
                .map_err(|e| ReconcileError::Invalid(e.to_string()))
        } else {
            let table = trimmed.trim_matches('`');
            self.resolve_table_columns(table)
                .map_err(|e| ReconcileError::Invalid(e.to_string()))
        }
    }
}
