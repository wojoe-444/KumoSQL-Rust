//! Argument parsing for the reports over one project folder that wrap a single analysis.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use kumosql_cli::{
    CliError, DefinitionConflictOptions, FloatArg, ProjectReport, ProjectReportRequest, Request,
    SharedLogicArgs,
};

use super::{Common, CompiledArg};

/// The project and the flags every report takes.
#[derive(Debug, Args)]
pub struct Project {
    /// Dataform project folder.
    #[arg(value_name = "PROJECT_DIR")]
    project_dir: PathBuf,
    #[command(flatten)]
    compiled: CompiledArg,
    #[command(flatten)]
    common: Common,
}

#[derive(Debug, Subcommand)]
pub enum ProjectReports {
    /// Find every place in the project that computes an expression, whatever its aliases and layout.
    ///
    /// Copies that differ in a constant or in a CASE branch are listed as variants, with what
    /// differs. CASE expressions that contain, extend or overlap yours are listed as related.
    FindExpression {
        #[command(flatten)]
        project: Project,
        /// The SQL expression to look for (not a statement), or - for stdin.
        #[arg(long, short = 'e', value_name = "SQL")]
        expression: String,
    },
    /// Find business terms defined differently in different models and Malloy sources.
    ///
    /// A term is an output column name. Its definitions are compared by meaning: the source
    /// columns, the aggregate, the row filters and the grain. Keys and housekeeping columns are
    /// left out unless --include-keys is given.
    DefinitionConflicts {
        #[command(flatten)]
        project: Project,
        /// A folder of .malloy files whose dimensions and measures are compared too; repeatable.
        #[arg(long, value_name = "DIR")]
        malloy: Vec<PathBuf>,
        /// Report only this term, even when its definitions agree; repeatable.
        #[arg(long, value_name = "NAME")]
        term: Vec<String>,
        /// Also compare keys and housekeeping columns (id, order_id, created_at).
        #[arg(long)]
        include_keys: bool,
        /// Treat names that differ in a unit or total affix as one term (revenue, revenue_usd).
        #[arg(long)]
        variants: bool,
        /// List at most this many conflicts (the counts cover all of them).
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// A folder with a saved crosswalk (equivalences.json, crosswalk.json): conflicts it
        /// already records are marked acknowledged.
        #[arg(long = "data-dir", value_name = "DIR")]
        data_dir: Option<PathBuf>,
    },
    /// List the BigQuery policy tags the project declares on its columns and nested fields.
    PolicyTags {
        #[command(flatten)]
        project: Project,
        /// Only this table; repeatable.
        #[arg(long, value_name = "TABLE")]
        table: Vec<String>,
    },
    /// Report who builds the project's sources and who reads its tables outside the repository.
    ///
    /// The boundary file (YAML or JSON) names the outside producers and consumers and the local
    /// files with their SQL, Malloy or LookML. Nothing it names is contacted.
    Boundary {
        #[command(flatten)]
        project: Project,
        /// The boundary file.
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
        /// Also list the outside readers of this table.
        #[arg(long, value_name = "TABLE")]
        table: Option<String>,
        /// With --table: only the readers of this column.
        #[arg(long, value_name = "COLUMN", requires = "table")]
        column: Option<String>,
    },
    /// Propose shared models for SELECTs repeated, exactly or nearly, across models.
    ///
    /// Each proposal has the shared SQL, the copies to replace, everything that reads them and
    /// the proof of each edited model. shared-models covers repeated WITH tables and writes
    /// patches; this looks at every SELECT.
    SharedLogic {
        #[command(flatten)]
        project: Project,
        /// Job history export (JSON, JSON lines or CSV) whose reads count as consumers;
        /// repeatable.
        #[arg(long, value_name = "FILE")]
        jobs: Vec<PathBuf>,
        /// The smallest SELECT compared, in syntax nodes.
        #[arg(long, value_name = "N", default_value_t = 12)]
        min_nodes: usize,
        /// How similar two SELECTs must be to count as near copies (0 to 1).
        #[arg(long, value_name = "X", default_value_t = 0.7)]
        threshold: f64,
        /// Do not prove the edited models equal to the originals.
        #[arg(long)]
        no_verify: bool,
        /// Prove at most this many proposals, largest first.
        #[arg(
            long,
            value_name = "N",
            default_value_t = 200,
            conflicts_with = "no_verify"
        )]
        verify_limit: usize,
    },
    /// Find filters that every reader of a model applies, so the model could apply them once.
    ///
    /// Proposals are advice: a reader that is not in the project or the job history would lose
    /// rows. Models whose readers cannot all be read are refused with a reason.
    FilterPushdown {
        #[command(flatten)]
        project: Project,
        /// Job history export (JSON, JSON lines or CSV) whose reads count as consumers;
        /// repeatable.
        #[arg(long, value_name = "FILE")]
        jobs: Vec<PathBuf>,
    },
    /// Map the columns of a SQL report onto the fields of a Malloy model and draft the query.
    ///
    /// Each column gets ranked fields with the evidence for them, a label (proven, likely or
    /// no_measure_yet), and Malloy to add when the model lacks the field. The draft is compiled
    /// and compared with the report, and one read-only query compares their rows (with --schema).
    /// Nothing is run or written.
    ReportMap {
        #[command(flatten)]
        project: Project,
        /// The report: a model of the project, by key or name.
        #[arg(long, value_name = "MODEL")]
        report: String,
        /// The folder of .malloy files (default: semantic.models of kumosql.yaml).
        #[arg(long, value_name = "DIR")]
        models: Option<PathBuf>,
        /// Fields ranked per column.
        #[arg(long, value_name = "N", default_value_t = 3)]
        top: usize,
    },
}

impl ProjectReports {
    fn project_mut(&mut self) -> &mut Project {
        match self {
            Self::FindExpression { project, .. }
            | Self::DefinitionConflicts { project, .. }
            | Self::PolicyTags { project, .. }
            | Self::Boundary { project, .. }
            | Self::SharedLogic { project, .. }
            | Self::FilterPushdown { project, .. }
            | Self::ReportMap { project, .. } => project,
        }
    }

    pub fn common_mut(&mut self) -> &mut Common {
        &mut self.project_mut().common
    }

    /// Whether another input than `--schema` reads stdin.
    pub fn stdin_in_use(&self) -> bool {
        matches!(self, Self::FindExpression { expression, .. } if expression == "-")
    }

    pub fn request(self) -> Result<(Request, bool), CliError> {
        let (project, report) = match self {
            Self::FindExpression {
                project,
                expression,
            } => (
                project,
                ProjectReport::FindExpression {
                    expression: super::parity_core_args::read_sql(expression)?,
                },
            ),
            Self::DefinitionConflicts {
                project,
                malloy,
                term,
                include_keys,
                variants,
                limit,
                data_dir,
            } => (
                project,
                ProjectReport::DefinitionConflicts(DefinitionConflictOptions {
                    malloy,
                    terms: term,
                    include_keys,
                    variants,
                    limit,
                    data_dir,
                }),
            ),
            Self::PolicyTags { project, table } => {
                (project, ProjectReport::PolicyTags { models: table })
            }
            Self::Boundary {
                project,
                file,
                table,
                column,
            } => (
                project,
                ProjectReport::Boundary {
                    boundary: file,
                    table,
                    column,
                },
            ),
            Self::SharedLogic {
                project,
                jobs,
                min_nodes,
                threshold,
                no_verify,
                verify_limit,
            } => (
                project,
                ProjectReport::SharedLogic(SharedLogicArgs {
                    jobs,
                    min_nodes,
                    threshold: FloatArg::from_f64(threshold)?,
                    verify: !no_verify,
                    verify_limit,
                }),
            ),
            Self::FilterPushdown { project, jobs } => {
                (project, ProjectReport::FilterPushdown { jobs })
            }
            Self::ReportMap {
                project,
                report,
                models,
                top,
            } => (
                project,
                ProjectReport::ReportMap {
                    report,
                    models,
                    top,
                },
            ),
        };
        Ok((
            Request::ProjectReport(ProjectReportRequest {
                project_dir: project.project_dir,
                compiled: project.compiled.compiled,
                schema: project.common.schema,
                report,
            }),
            project.common.pretty,
        ))
    }
}
