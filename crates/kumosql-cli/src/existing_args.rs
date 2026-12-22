//! The flags that name a project's existing aggregate models for `cube-plan`.

use std::path::PathBuf;

use clap::Args;
use kumosql_cli::{ExistingCubeOptions, SqlxEmitOptions};

use super::shared_args::CubeProjectGraphArg;

/// Which models of a project are existing cubes. The plan starts from them and reports itself
/// as a delta: outputs that reuse an existing cube, cubes that should be extended, and new
/// cubes. The project is read from local files only.
#[derive(Args, Debug, Clone, Default)]
pub struct ExistingArgs {
    /// The Dataform project folder whose aggregate models are existing cubes (default: the
    /// `project_dir` of kumosql.yaml when it sets `existing_cubes`). Needs one of the
    /// --existing-* flags, --emit-sqlx or --from-models.
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) compiled: CubeProjectGraphArg,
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
    /// Plan for the aggregate models of --project: every model that builds a table from one
    /// aggregate query is an output, except the existing cubes. Takes the place of REQUEST and
    /// --outputs. The plan holds the request it made, to save and edit (`derived`).
    #[arg(
        long = "from-models",
        requires = "project",
        conflicts_with_all = ["request", "outputs", "model"]
    )]
    pub from_models: bool,
    /// Write the plan as SQLX for --project: a patch (new files and a unified diff) that adds
    /// each cube as a table model in the project's conventions and moves the models that read
    /// the base tables onto the cubes, but only where the rewrite is proved. Every other model
    /// is left as it is and listed with a reason. Nothing is written to disk or run.
    #[arg(long = "emit-sqlx", requires = "project")]
    pub emit_sqlx: bool,
    /// With --emit-sqlx: a YAML convention file (tags, naming, schemas, partition_by,
    /// cluster_by). Default: `conventions` of kumosql.yaml.
    #[arg(long, value_name = "FILE", requires = "emit_sqlx")]
    pub conventions: Option<PathBuf>,
    /// A table schema snapshot (column types of the source tables). With --outputs it tells
    /// nested STRUCT.field paths from Malloy join aliases; with --emit-sqlx it picks the
    /// partition and cluster columns. Needs neither flag. Default: `schema` of kumosql.yaml.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// With --emit-sqlx: Markdown or YAML documentation pages (or folders) with documented keys
    /// and descriptions. Repeatable. Default: `documented_keys` of kumosql.yaml.
    #[arg(long = "documented-keys", value_name = "PATH", requires = "emit_sqlx")]
    pub documented_keys: Vec<PathBuf>,
    /// With --emit-sqlx: when a tag runs, as TAG=HH:MM or TAG="M H * * *" (daily). Repeatable.
    /// Cubes are built before their earliest consumer. Default: `schedules` of kumosql.yaml.
    #[arg(long = "schedule", value_name = "TAG=WHEN", requires = "emit_sqlx")]
    pub schedule: Vec<String>,
}

impl ExistingArgs {
    pub fn options(self) -> ExistingCubeOptions {
        let emit_sqlx = self.emit_sqlx.then(|| SqlxEmitOptions {
            conventions: self.conventions,
            documented_keys: self.documented_keys,
            schema: self.schema.clone(),
            schedules: self
                .schedule
                .iter()
                .map(|entry| {
                    // an entry without = keeps its text as the tag, so the report names it
                    let (tag, when) = entry.split_once('=').unwrap_or((entry, ""));
                    (tag.trim().to_string(), when.trim().to_string())
                })
                .collect(),
        });
        ExistingCubeOptions {
            project: self.project,
            schemas: self.existing_schema,
            names: self.existing_name,
            tags: self.existing_tag,
            emit_sqlx,
            schema: self.schema,
            compiled: self.compiled.compiled,
            from_models: self.from_models,
        }
    }
}
