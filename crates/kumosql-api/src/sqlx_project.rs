//! `kumosql to-sqlx --project DIR`: the conversion made to follow a project.
//!
//! This module reads the files (the project, the convention file and the documentation pages);
//! the analysis is [`kumosql_refactor::sqlx_project`]. Nothing is written and no network call is
//! made.

use std::path::PathBuf;

use kumosql_pipeline::to_sqlx::Conversion;
use kumosql_refactor::sqlx_project::{convert_for_project, Documentation};

use crate::assertions::read_documents_with;
use crate::parity_analysis::load_conventions;
use crate::{load_project_with, CliError, ErrorKind};

/// The project a conversion is made for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqlxProjectInput {
    /// The Dataform project folder: the tables it declares become `ref()` calls, its models are
    /// searched for one that already returns the query.
    pub project_dir: PathBuf,
    /// Compiled Dataform graph (`dataform compile --json`) of the project.
    pub compiled: Option<PathBuf>,
    /// A YAML convention file ([`kumosql_pipeline::conventions`]): required tags and description,
    /// naming rules. Default: the `conventions` key of `kumosql.yaml`.
    pub conventions: Option<PathBuf>,
    /// Documentation pages or folders with documented keys and descriptions
    /// ([`kumosql_analysis::assertion_audit`]). Default: the `documented_keys` key of
    /// `kumosql.yaml`.
    pub documented_keys: Vec<PathBuf>,
}

/// Convert `text` for the project. The error message never quotes the SQL.
pub(crate) fn convert_in_project(
    text: &str,
    what: &str,
    project: &SqlxProjectInput,
) -> Result<Conversion, CliError> {
    let pipeline = load_project_with(&project.project_dir, None, project.compiled.as_deref())?;
    let conventions = project
        .conventions
        .as_deref()
        .map(load_conventions)
        .transpose()?;
    let (docs, keys, descriptions) = read_documents_with(&project.documented_keys, true)?;
    let mut conversion = convert_for_project(
        text,
        &pipeline,
        conventions.as_ref(),
        Documentation {
            keys: &keys,
            descriptions: &descriptions,
        },
    )
    .map_err(|reason| {
        CliError::new(
            ErrorKind::BadInput,
            format!("{what} could not be converted to SQLX: {reason}"),
        )
    })?;
    conversion.warnings.extend(
        docs.problems
            .iter()
            .map(|p| format!("Documentation page {} was not used: {}.", p.doc, p.problem)),
    );
    Ok(conversion)
}
