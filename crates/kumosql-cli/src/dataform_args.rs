//! Argument parsing for `sqlx-config show`, `sqlx-config edit` and `schedules`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    DataformFilesRequest, Request, ScheduleArgs, ScheduleFiles, ScheduleGate, SqlxConfigEditArgs,
};

/// Read or change the config blocks of a Dataform project's .sqlx files.
#[derive(Debug, Subcommand)]
pub enum SqlxConfigCmd {
    /// Values of the config blocks: by default type, name, tags and labels.
    Show {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// What to show and for which files: 'labels.team, tags where type in (table, view)'.
        #[arg(value_name = "PATHS where CONDITION")]
        selection: Option<String>,
        /// Only files whose path matches, such as 'definitions/staging/**'; repeatable.
        #[arg(long = "files", value_name = "GLOB")]
        files: Vec<String>,
        /// Read local files only (the only mode).
        #[arg(long)]
        offline: bool,
        /// Indent the JSON.
        #[arg(long)]
        pretty: bool,
    },
    /// Change many config blocks with one command. Only shows the diffs without --apply.
    ///
    /// Edits are PATH = VALUE, PATH += VALUE, PATH -= VALUE and delete PATH, joined by ';', and may
    /// end with where CONDITION: 'labels.team = "finance" where type in (table, view)'. Everything
    /// an edit does not touch stays as it is, byte for byte. Assertion files are left alone unless
    /// the condition names their type. A file whose edit would touch a computed value is refused,
    /// and the exit status is then 3.
    Edit {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// The edits and which files get them.
        #[arg(value_name = "EDIT where CONDITION", required_unless_present = "plan")]
        command: Option<String>,
        /// Only files whose path matches, such as 'definitions/staging/**'; repeatable.
        #[arg(long = "files", value_name = "GLOB")]
        files: Vec<String>,
        /// Write the files. Each must still be as it was when planned.
        #[arg(long)]
        apply: bool,
        /// Save the plan to this new file. An existing file is never replaced.
        #[arg(long, short = 'o', value_name = "FILE", conflicts_with = "plan")]
        output: Option<PathBuf>,
        /// Apply a plan saved with --output.
        #[arg(long, value_name = "FILE", requires = "apply", conflicts_with_all = ["command", "files"])]
        plan: Option<PathBuf>,
        /// Lines around each change in the diffs.
        #[arg(long, value_name = "N", default_value_t = 3)]
        context: usize,
        /// Read local files only (the only mode).
        #[arg(long)]
        offline: bool,
        /// Indent the JSON.
        #[arg(long)]
        pretty: bool,
    },
}

impl SqlxConfigCmd {
    pub fn request(self) -> (Request, bool) {
        let (request, pretty) = match self {
            Self::Show {
                project_dir,
                selection,
                files,
                offline: _,
                pretty,
            } => (
                DataformFilesRequest::ConfigShow {
                    project_dir,
                    selection,
                    files,
                },
                pretty,
            ),
            Self::Edit {
                project_dir,
                command,
                files,
                apply,
                output,
                plan,
                context,
                offline: _,
                pretty,
            } => (
                DataformFilesRequest::ConfigEdit(SqlxConfigEditArgs {
                    project_dir,
                    command,
                    files,
                    context,
                    plan,
                    save_plan: output,
                    apply,
                }),
                pretty,
            ),
        };
        (Request::DataformFiles(request), pretty)
    }
}

/// The production schedules of a Dataform project, for a report that asks which tables run
/// together.
#[derive(Debug, Args)]
pub struct WorkflowFlags {
    /// The workflow configurations as the Dataform API lists them (JSON), or the same in YAML (as
    /// `schedules` takes them). Whether the readers of a table are refreshed together is part of
    /// the advice to store it.
    #[arg(long, value_name = "FILE")]
    workflows: Option<PathBuf>,
    /// The release configurations of --workflows. Without them a release is read as one without
    /// overrides.
    #[arg(long, value_name = "FILE", requires = "workflows")]
    releases: Option<PathBuf>,
    /// The release that builds production.
    #[arg(
        long,
        value_name = "NAME",
        default_value = "production",
        requires = "workflows"
    )]
    production_release: String,
    /// The Dataform repository of this project. Schedules of other repositories select nothing.
    #[arg(long, value_name = "NAME", requires = "workflows")]
    repository: Option<String>,
}

impl WorkflowFlags {
    pub fn files(self) -> Option<ScheduleFiles> {
        self.workflows.map(|workflows| ScheduleFiles {
            workflows,
            releases: self.releases,
            production_release: self.production_release,
            repository: self.repository,
        })
    }
}

/// The gates of `schedules --fail-on`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FailOn {
    /// A production schedule has no single release, or names a table it cannot select.
    Unresolved,
    /// A model is run by no schedule.
    Unscheduled,
}

/// `kumosql schedules`.
#[derive(Debug, Args)]
pub struct Schedules {
    /// The Dataform project folder.
    #[arg(value_name = "PROJECT_DIR")]
    project_dir: PathBuf,
    /// The workflow configurations as the Dataform API lists them (JSON), or the same in YAML.
    #[arg(long, value_name = "FILE")]
    workflows: PathBuf,
    /// The release configurations. Without them a release is read as one without overrides.
    #[arg(long, value_name = "FILE")]
    releases: Option<PathBuf>,
    /// The release that builds production.
    #[arg(long, value_name = "NAME", default_value = "production")]
    production_release: String,
    /// The Dataform repository of this project. Schedules of other repositories select nothing.
    #[arg(long, value_name = "NAME")]
    repository: Option<String>,
    /// The JSON printed by dataform compile --json, read in place of the raw SQLX files.
    #[arg(long, value_name = "FILE")]
    compiled: Option<PathBuf>,
    /// Exit with status 3 on this; repeatable.
    #[arg(long = "fail-on", value_enum, value_name = "GATE")]
    fail_on: Vec<FailOn>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

impl Schedules {
    pub fn request(self) -> (Request, bool) {
        let request = DataformFilesRequest::Schedules(ScheduleArgs {
            project_dir: self.project_dir,
            compiled: self.compiled,
            workflows: self.workflows,
            releases: self.releases,
            production_release: self.production_release,
            repository: self.repository,
            fail_on: self
                .fail_on
                .into_iter()
                .map(|gate| match gate {
                    FailOn::Unresolved => ScheduleGate::Unresolved,
                    FailOn::Unscheduled => ScheduleGate::Unscheduled,
                })
                .collect(),
        });
        (Request::DataformFiles(request), self.pretty)
    }
}
