//! Column types of the project's tables, computed once.
//!
//! A source takes the schema snapshot's types, else those of its `--source-schema` declaration. A
//! model takes the snapshot's types when the snapshot lists its table (the deployed table is what
//! a query runs against), and otherwise the types inference derives from the model's own query,
//! reading the types of the tables above it, in dependency order. A column whose type cannot be
//! worked out has no type: it is never guessed.

use std::collections::BTreeMap;

use kumosql_refactor::pipeline_equivalence::{listed_tables, source_table_key};
use kumosql_types::{infer_ast, GType, TypeCatalog};

use crate::project::Project;

/// Columns with their type and whether they are never NULL (`Some(false)`).
pub type TypedColumns = Vec<(String, Option<GType>, Option<bool>)>;

/// The typed project.
#[derive(Debug, Clone, Default)]
pub struct ColumnTypes {
    pub catalog: TypeCatalog,
    /// Table key -> its columns with their types, in output order.
    pub columns: BTreeMap<String, TypedColumns>,
    /// Table key -> `snapshot`, `declared` or `derived`.
    pub origin: BTreeMap<String, &'static str>,
    /// Models whose query could not be typed, with the reason.
    pub untyped: BTreeMap<String, String>,
}

impl ColumnTypes {
    pub fn build(project: &Project) -> Self {
        let pipeline = &project.pipeline;
        let mut out = ColumnTypes::default();
        let add = |out: &mut ColumnTypes, key: &str, cols: TypedColumns, origin: &'static str| {
            out.catalog.add_table_with_nullability(key, cols.clone());
            let physical = project.physical_name(key);
            if physical != key {
                out.catalog
                    .add_table_with_nullability(&physical, cols.clone());
            }
            out.columns.insert(key.to_string(), cols);
            out.origin.insert(key.to_string(), origin);
        };
        for key in pipeline.sources.keys() {
            if let Some(rows) = project.snapshot_columns(key) {
                let cols = rows
                    .iter()
                    .map(|r| (r.column.clone(), r.gtype(), r.is_nullable))
                    .collect();
                add(&mut out, key, cols, "snapshot");
            } else if let Some(declared) = pipeline.source_schema.get(key) {
                let cols = declared
                    .iter()
                    .map(|(c, t)| (c.clone(), GType::parse(t), None))
                    .collect();
                add(&mut out, key, cols, "declared");
            }
        }
        // declared columns of tables the project reads but neither builds nor declares,
        // under the name the project reads the table by, where the schema leaves out its project
        let listed = listed_tables(pipeline);
        for (name, declared) in &pipeline.source_schema {
            let key = &source_table_key(pipeline, name, &listed);
            if !out.columns.contains_key(key) && !pipeline.models.contains_key(key) {
                let cols = declared
                    .iter()
                    .map(|(c, t)| (c.clone(), GType::parse(t), None))
                    .collect();
                add(&mut out, key, cols, "declared");
            }
        }
        let mut order: Vec<String> = pipeline
            .topological_order()
            .iter()
            .filter(|k| pipeline.models.contains_key(*k))
            .cloned()
            .collect();
        for key in pipeline.models.keys() {
            if !order.contains(key) {
                order.push(key.clone());
            }
        }
        for key in order {
            if let Some(rows) = project.snapshot_columns(&key) {
                let cols = rows
                    .iter()
                    .map(|r| (r.column.clone(), r.gtype(), r.is_nullable))
                    .collect();
                add(&mut out, &key, cols, "snapshot");
                continue;
            }
            let outputs = pipeline.output_columns(&key);
            let Some(query) = pipeline.model_query(&key) else {
                out.untyped
                    .insert(key.clone(), "the model's SQL could not be read".into());
                if !outputs.is_empty() {
                    add(
                        &mut out,
                        &key,
                        outputs.into_iter().map(|c| (c, None, None)).collect(),
                        "derived",
                    );
                }
                continue;
            };
            let typed = infer_ast(query, &out.catalog);
            match typed.columns {
                Some(columns) => {
                    let mut cols: TypedColumns = Vec::new();
                    for (i, c) in columns.into_iter().enumerate() {
                        let name = c
                            .name
                            .or_else(|| outputs.get(i).cloned())
                            .unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        let nullable = c.required.map(|r| !r);
                        cols.push((name, c.ty, nullable.filter(|n| !n)));
                    }
                    add(&mut out, &key, cols, "derived");
                }
                None => {
                    out.untyped.insert(
                        key.clone(),
                        typed
                            .error
                            .unwrap_or_else(|| "the query could not be typed".into()),
                    );
                    if !outputs.is_empty() {
                        add(
                            &mut out,
                            &key,
                            outputs.into_iter().map(|c| (c, None, None)).collect(),
                            "derived",
                        );
                    }
                }
            }
        }
        out
    }

    /// The type of `key.column`, when known.
    pub fn type_of(&self, key: &str, column: &str) -> Option<&GType> {
        self.columns
            .get(key)?
            .iter()
            .find(|(c, _, _)| c.eq_ignore_ascii_case(column))
            .and_then(|(_, t, _)| t.as_ref())
    }

    /// Why the type of `key.column` is unknown, in words.
    pub fn reason(&self, key: &str, column: &str, is_model: bool) -> String {
        if let Some(why) = self.untyped.get(key) {
            return format!("the model's query could not be typed ({why})");
        }
        match self.origin.get(key) {
            None if is_model => "the model's query could not be typed".into(),
            None => "the source declares no column types; a schema snapshot (--schema-snapshot) or --source-schema gives them".into(),
            Some(_) if self.type_of(key, column).is_none() && is_model => {
                "the model's query does not fix it (it reads a column of unknown type); a schema snapshot gives the deployed type".into()
            }
            Some(_) => "the declared type is not one KumoSQL reads".into(),
        }
    }

    /// A catalog of just these tables, for a draft that reads them.
    pub fn catalog_of<'a>(
        &self,
        keys: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> TypeCatalog {
        let mut catalog = TypeCatalog::new();
        for (spelled, key) in keys {
            if let Some(cols) = self.columns.get(key) {
                catalog.add_table_with_nullability(key, cols.clone());
                if !spelled.eq_ignore_ascii_case(key) {
                    catalog.add_table_with_nullability(spelled, cols.clone());
                }
            }
        }
        catalog
    }
}
