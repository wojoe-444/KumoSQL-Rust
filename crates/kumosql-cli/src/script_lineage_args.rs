//! Argument parsing for `script-lineage`.

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use kumosql_cli::{CliError, Request, ScriptLineageArgs, ScriptSource};

/// The gates of `script-lineage --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    /// A record the scripts need is missing, so there is no lineage.
    Incomplete,
}

/// `kumosql script-lineage`.
#[derive(Debug, Args)]
pub struct ScriptLineage {
    /// The scripts, run one after another: .sql files, folders of them (in path order), or - for
    /// stdin. Without one, the script of --job-id is read from --jobs.
    #[arg(value_name = "SCRIPT")]
    scripts: Vec<PathBuf>,
    /// The columns of the tables that exist before the scripts run (JSON, YAML, CREATE TABLE
    /// statements or an INFORMATION_SCHEMA.COLUMNS export).
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// The views and routines that exist before the scripts run: .sql files or folders with their
    /// CREATE statements, or INFORMATION_SCHEMA VIEWS or ROUTINES exports; repeatable.
    #[arg(long, value_name = "PATH")]
    definitions: Vec<PathBuf>,
    /// The columns of files that LOAD DATA reads without a schema, as JSON:
    /// {"gs://bucket/x*.csv": ["a", {"name": "b", "type": "INT64"}]}.
    #[arg(long, value_name = "FILE")]
    file_columns: Option<PathBuf>,
    /// A job history (JSON, JSON lines or CSV) with query text and parent_job_id. Its child jobs
    /// say what EXECUTE IMMEDIATE ran when the SQL depends on table data. Repeatable.
    #[arg(long, value_name = "FILE")]
    jobs: Vec<PathBuf>,
    /// The job that ran the script.
    #[arg(long, value_name = "ID", requires = "jobs")]
    job_id: Option<String>,
    /// The project of names written without one.
    #[arg(long, value_name = "NAME")]
    project: Option<String>,
    /// The dataset of names written without one.
    #[arg(long, value_name = "NAME")]
    dataset: Option<String>,
    /// Report only this table.
    #[arg(long, value_name = "NAME")]
    table: Option<String>,
    /// Report only this column of --table.
    #[arg(long, value_name = "NAME", requires = "table")]
    column: Option<String>,
    /// Exit with status 3 on this.
    #[arg(long = "fail-on", value_enum, value_name = "GATE")]
    fail_on: Vec<FailOn>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

impl ScriptLineage {
    pub fn request(self) -> Result<(Request, bool), CliError> {
        let mut scripts = Vec::new();
        for script in self.scripts {
            scripts.push(if script.as_os_str() == "-" {
                ScriptSource::Text(crate::parity_core_args::read_sql("-".into())?)
            } else {
                ScriptSource::Path(script)
            });
        }
        let request = Request::ScriptLineage(ScriptLineageArgs {
            scripts,
            schema: self.schema,
            definitions: self.definitions,
            file_columns: self.file_columns,
            jobs: self.jobs,
            job_id: self.job_id,
            project: self.project,
            dataset: self.dataset,
            table: self.table,
            column: self.column,
            fail_on_incomplete: self.fail_on.contains(&FailOn::Incomplete),
        });
        Ok((request, self.pretty))
    }
}
