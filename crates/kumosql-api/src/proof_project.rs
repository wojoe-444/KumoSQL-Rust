//! `--project` of the commands that prove something about queries: the columns, types, unique keys
//! and `NOT NULL` columns that a Dataform project declares, so the caller does not write them again
//! in `--schema` and `--facts`.
//!
//! The project goes into the run's options ([`crate::RunOptions::proof_project`]), as the views
//! and functions of a project do. What it says about the data (its uniqueness and non-null
//! assertions) is the project's word, like `--facts`: nothing here checks that it holds.

use std::path::PathBuf;

use kumosql_pipeline::SchemaFile;
use kumosql_prover::ProverSchema;

use crate::project_scan::{configured_proof_project, load_project_and_views};
use crate::CliError;

/// The project whose declarations a proof may use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProofProject {
    /// The Dataform project folder.
    pub dir: PathBuf,
    /// Its compiled graph (`dataform compile --json`).
    pub compiled: Option<PathBuf>,
}

/// Whether this run has one.
pub(crate) fn given() -> bool {
    configured_proof_project().is_some()
}

/// Add what the project of this run declares to `tables`. `schema` is the caller's own schema
/// file: it types the sources of the project, and what the caller declares about a table counts
/// for the project's table of that name.
pub(crate) fn add_tables(
    tables: &mut ProverSchema,
    schema: Option<&SchemaFile>,
) -> Result<(), CliError> {
    let Some(project) = configured_proof_project() else {
        return Ok(());
    };
    let pipeline = load_project_and_views(&project.dir, schema, project.compiled.as_deref())?;
    let mut declared = kumosql_refactor::pipeline_equivalence::prover_schema(&pipeline);
    // the assertions in files of their own, over sources and models alike
    kumosql_refactor::assumed_facts::add_active_assertions(
        &pipeline,
        &mut declared,
        &Default::default(),
    );
    let project = kumosql_mcp::Project::for_query(pipeline, Vec::new());
    for (name, table) in &mut declared.tables {
        for column in &table.columns {
            if let Some(ty) = project.column_types().type_of(name, column) {
                let ty = ty.to_string();
                table.types.entry(column.clone()).or_insert(ty);
            }
        }
    }
    for (name, table) in std::mem::take(&mut tables.tables) {
        // the caller may leave out the project or dataset of a table, or write it in another
        // case: the name means the only table of the project that fits it
        let mut fitting = declared
            .tables
            .keys()
            .filter(|key| ends_in(key, &name))
            .cloned();
        let key = match (fitting.next(), fitting.next()) {
            (Some(key), None) => key,
            _ => name,
        };
        declared.add_table(&key, table);
    }
    *tables = declared;
    Ok(())
}

/// Whether `name` is `key`, or its last parts, in any case.
fn ends_in(key: &str, name: &str) -> bool {
    let (key, name) = (key.to_lowercase(), name.to_lowercase());
    key == name || key.ends_with(&format!(".{name}"))
}

#[cfg(test)]
mod tests {
    use super::ends_in;

    #[test]
    fn a_shorter_name_is_the_same_table() {
        assert!(ends_in("p.d.Orders", "d.orders"));
        assert!(ends_in("p.d.orders", "p.d.Orders"));
        assert!(!ends_in("p.d.orders", "p.e.orders"));
        assert!(!ends_in("p.d.reorders", "orders"));
        assert!(!ends_in("orders", "p.d.orders"));
    }
}
