//! The flags that name a project's existing aggregate models for `cube-plan`.

use std::path::PathBuf;

use clap::Args;
use kumosql_cli::ExistingCubeOptions;

/// Which models of a project are existing cubes. The plan starts from them and reports itself
/// as a delta: outputs that reuse an existing cube, cubes that should be extended, and new
/// cubes. The project is read from local files only.
#[derive(Args, Debug, Clone, Default)]
pub struct ExistingArgs {
    /// The Dataform project folder whose aggregate models are existing cubes (default: the
    /// `project_dir` of kumosql.yaml when it sets `existing_cubes`). Needs one of the
    /// --existing-* flags.
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// A schema (dataset) glob selecting existing cubes (`*` and `?`, case-insensitive).
    /// Repeatable (default: `existing_cubes.schemas` of kumosql.yaml).
    #[arg(long = "existing-schema", value_name = "GLOB")]
    pub existing_schema: Vec<String>,
    /// A model or table name glob selecting existing cubes. Repeatable (default:
    /// `existing_cubes.names`).
    #[arg(long = "existing-name", value_name = "GLOB")]
    pub existing_name: Vec<String>,
    /// A tag selecting existing cubes. Repeatable (default: `existing_cubes.tags`).
    #[arg(long = "existing-tag", value_name = "TAG")]
    pub existing_tag: Vec<String>,
}

impl ExistingArgs {
    pub fn options(self) -> ExistingCubeOptions {
        ExistingCubeOptions {
            project: self.project,
            schemas: self.existing_schema,
            names: self.existing_name,
            tags: self.existing_tag,
        }
    }
}
