//! Argument parsing for the saved crosswalk (`kumosql equivalence ...`).

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    CliError, EquivalenceAction, EquivalenceEntry, EquivalenceFilter, EquivalenceRequest,
    EquivalenceSuggestArgs, FloatArg, ProjectReport, ProjectReportRequest, Request,
};

use super::{Common, CompiledArg};

/// Where the crosswalk is, and the output flags.
#[derive(Debug, Args)]
pub struct Store {
    /// The folder of the saved crosswalk (default: the KumoSQL data folder).
    #[arg(long = "data-dir", value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

/// What an entry says about its two tables.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Status {
    /// The same values; proofs may assume it.
    Equal,
    /// Different on purpose; a record only.
    Differs,
    /// No counterpart; a record only.
    Missing,
}

impl Status {
    fn name(self) -> String {
        match self {
            Self::Equal => "equal",
            Self::Differs => "differs",
            Self::Missing => "missing",
        }
        .into()
    }
}

#[derive(Debug, Subcommand)]
pub enum Equivalence {
    /// List the saved entries, all or those that name a table or a column.
    List {
        /// Only entries that name this table, by full name or its last parts.
        #[arg(long, value_name = "TABLE")]
        table: Option<String>,
        /// Only entries that name this column (of --table, when given).
        #[arg(long, value_name = "COLUMN")]
        column: Option<String>,
        /// Only entries of this status.
        #[arg(long, value_enum)]
        status: Option<Status>,
        #[command(flatten)]
        store: Store,
    },
    /// Save that two tables, or some of their columns, are equal, differ or have no counterpart.
    ///
    /// An equal entry becomes an assumption of every proof that reads RIGHT, so check it first.
    /// Writes equivalences.json (equal) or crosswalk.json (differs, missing) in the crosswalk
    /// folder. An entry that repeats or contradicts a saved one is refused.
    Add {
        /// The table that stands for both, or - for none (with --status missing).
        #[arg(value_name = "LEFT")]
        left: String,
        /// The table it is compared with, or - for none (with --status missing).
        #[arg(value_name = "RIGHT")]
        right: String,
        /// Column pairs. With --status missing, LEFTCOL= or =RIGHTCOL names a column with no
        /// counterpart.
        #[arg(value_name = "LEFTCOL=RIGHTCOL")]
        columns: Vec<String>,
        /// The tables hold the same rows, and a column that is not listed keeps its name.
        #[arg(long)]
        whole: bool,
        #[arg(long, value_enum, default_value = "equal")]
        status: Status,
        /// Why the two differ (up to 120 characters; with --status differs or missing).
        #[arg(long, value_name = "TEXT")]
        explanation: Option<String>,
        /// Where it was checked (a link or a ticket).
        #[arg(long, value_name = "TEXT")]
        evidence: Option<String>,
        /// The date it was checked, YYYY-MM-DD.
        #[arg(long = "verified-at", value_name = "DATE")]
        verified_at: Option<String>,
        #[command(flatten)]
        store: Store,
    },
    /// Delete the saved entries for a table.
    Remove {
        /// The right table of the entries, or the table that has no counterpart.
        #[arg(value_name = "RIGHT")]
        right: String,
        /// Only entries from this left table.
        #[arg(long, value_name = "TABLE")]
        left: Option<String>,
        /// Only entries of this status (default: every status).
        #[arg(long, value_enum)]
        status: Option<Status>,
        #[command(flatten)]
        store: Store,
    },
    /// Suggest entries between two sets of tables of a project from what their columns mean.
    ///
    /// Columns are matched by their source column, aggregate or expression, not by name. Each
    /// suggestion has the `equivalence add` command that would save it. Nothing is saved.
    Suggest {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// The left tables: a table, a dataset, a project folder, a name prefix or a glob;
        /// repeatable or comma separated.
        #[arg(long, value_name = "TABLES", required = true)]
        left: Vec<String>,
        /// The right tables, written the same way.
        #[arg(long, value_name = "TABLES", required = true)]
        right: Vec<String>,
        /// List at most this many suggestions (0: all).
        #[arg(long, value_name = "N", default_value_t = 20)]
        top: usize,
        /// Count but do not list pairs that score under this (0 to 1).
        #[arg(long = "min-score", value_name = "X", default_value_t = 0.3)]
        min_score: f64,
        /// The folder of the saved crosswalk (default: the KumoSQL data folder).
        #[arg(long = "data-dir", value_name = "DIR")]
        data_dir: Option<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
}

impl Equivalence {
    pub fn common_mut(&mut self) -> Option<&mut Common> {
        match self {
            Self::Suggest { common, .. } => Some(common),
            Self::List { .. } | Self::Add { .. } | Self::Remove { .. } => None,
        }
    }

    pub fn request(self) -> Result<(Request, bool), CliError> {
        let (store, action) = match self {
            Self::List {
                table,
                column,
                status,
                store,
            } => (
                store,
                EquivalenceAction::List(EquivalenceFilter {
                    table,
                    column,
                    status: status.map(Status::name),
                }),
            ),
            Self::Add {
                left,
                right,
                columns,
                whole,
                status,
                explanation,
                evidence,
                verified_at,
                store,
            } => (
                store,
                EquivalenceAction::Add(EquivalenceEntry {
                    left,
                    right,
                    columns,
                    whole,
                    status: Some(status.name()),
                    explanation,
                    evidence,
                    verified_at,
                }),
            ),
            Self::Remove {
                right,
                left,
                status,
                store,
            } => (
                store,
                EquivalenceAction::Remove {
                    right,
                    left,
                    status: status.map(Status::name),
                },
            ),
            Self::Suggest {
                project_dir,
                left,
                right,
                top,
                min_score,
                data_dir,
                compiled,
                common,
            } => {
                return Ok((
                    Request::ProjectReport(ProjectReportRequest {
                        project_dir,
                        compiled: compiled.compiled,
                        schema: common.schema,
                        report: ProjectReport::EquivalenceSuggest(EquivalenceSuggestArgs {
                            left,
                            right,
                            data_dir,
                            top: (top > 0).then_some(top),
                            min_score: FloatArg::from_f64(min_score)?,
                        }),
                    }),
                    common.pretty,
                ))
            }
        };
        Ok((
            Request::Equivalence(EquivalenceRequest {
                data_dir: store.data_dir,
                action,
            }),
            store.pretty,
        ))
    }
}
