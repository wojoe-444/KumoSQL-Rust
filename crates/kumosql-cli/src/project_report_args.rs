//! Argument parsing for the reports over one project folder that wrap a single analysis.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    CliError, CoverageMinimum, DefinitionConflictOptions, FdContractsArgs, FloatArg, JsonInput,
    MeasuredSavingsArgs, ModelCostsArgs, ProjectReport, ProjectReportRequest, Request,
    SemanticCoverageArgs, SharedLogicArgs, StandInsArgs, UnusedColumnsArgs, WorkloadArgs,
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
    /// Report how the readers in a job history use each table: joins, keys, groups, aggregates.
    ///
    /// A reader is a person, a label or a destination table, and counts once however often it
    /// runs. Records whose query cannot be examined are counted by reason.
    TableUsage {
        #[command(flatten)]
        project: Project,
        /// The job history (JSON, JSON lines or CSV), with query text; repeatable. A job in two
        /// files counts once.
        #[arg(long, value_name = "FILE", required = true)]
        jobs: Vec<PathBuf>,
        #[command(flatten)]
        window: crate::cost_args::JobWindow,
        /// Only this table; repeatable.
        #[arg(long, value_name = "TABLE")]
        table: Vec<String>,
    },
    /// Report what a job history runs against the project: builds and reads per table and day,
    /// and the most expensive queries.
    ///
    /// Reads with the same query text are one entry. The text is not printed. Jobs without a
    /// measurement, cache hits, dry runs and failed jobs are left out and counted.
    Workload {
        #[command(flatten)]
        project: Project,
        /// The job history (JSON, JSON lines or CSV), with bytes and slot time; repeatable. A job
        /// in two files counts once.
        #[arg(long, value_name = "FILE", required = true)]
        jobs: Vec<PathBuf>,
        #[command(flatten)]
        window: crate::cost_args::JobWindow,
        /// The days the history covers (default: from its first to its last job).
        #[arg(long, value_name = "N")]
        days: Option<f64>,
        /// Only this table and the queries that read it; repeatable.
        #[arg(long, value_name = "TABLE")]
        table: Vec<String>,
        /// List at most this many queries (templates_total counts all of them).
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
    },
    /// Report what each table cost, from job history, in bytes, slot time or money.
    ///
    /// The whole cost of a job goes to one place: the table it wrote, else the table one of its
    /// labels names, else (when it wrote no table) the one model it read. What fits none of these
    /// is `unattributed`, with the reason, so the parts always add up to `total`.
    ModelCosts {
        #[command(flatten)]
        project: Project,
        /// The job history (JSON, JSON lines or CSV), with bytes and slot time; repeatable. A job
        /// in two files counts once.
        #[arg(long, value_name = "FILE", required = true)]
        jobs: Vec<PathBuf>,
        #[command(flatten)]
        window: crate::cost_args::JobWindow,
        /// A job label whose value names the table a job is for; repeatable, the first one a job
        /// has wins (default: target, then action_target).
        #[arg(long = "label", value_name = "KEY")]
        labels: Vec<String>,
        /// How many of the jobs that no table is charged for to list, the most expensive first.
        #[arg(long, value_name = "N", default_value_t = 20)]
        unattributed_jobs: usize,
        #[command(flatten)]
        pricing: crate::cost_args::PricingFlags,
    },
    /// Measure what deployed changes saved, from job history before and after each one.
    ///
    /// The cost per day of the jobs that write or read a change's tables is compared in equal
    /// windows. A window ends early at the next change to the same tables or at a revert. When
    /// the change log has predictions, the report says how good they were.
    MeasuredSavings {
        #[command(flatten)]
        project: Project,
        /// The job history (JSON, JSON lines or CSV), with bytes and slot time; repeatable. A job
        /// in two files counts once.
        #[arg(long, value_name = "FILE", required = true)]
        jobs: Vec<PathBuf>,
        #[command(flatten)]
        window: crate::cost_args::JobWindow,
        /// The changes (JSON or JSON lines): id, deployed_at, nodes (table names), and optionally
        /// title, kind, reverted_at and predicted_saving (per day, in --unit).
        #[arg(long, value_name = "FILE")]
        changes: PathBuf,
        /// Days compared before and after each change.
        #[arg(long, value_name = "N", default_value_t = 14.0)]
        window_days: f64,
        /// What to add up.
        #[arg(long, value_enum, value_name = "UNIT", default_value = "bytes_billed")]
        unit: SavingUnit,
        /// Check this many of the largest predictions against the largest measured savings.
        #[arg(long, value_name = "N", default_value_t = 5)]
        top: usize,
        /// Exit with status 3 on this.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<SavingsGate>,
    },
    /// List the columns that nothing known reads: no model of the project and, with --jobs, no
    /// query of a job history.
    ///
    /// A column is listed only when every known reader of its table could be read; other tables
    /// are in not_checked with the reason. A table that no model reads is checked only when the
    /// history has queries of it. Readers outside both are not known.
    UnusedColumns {
        #[command(flatten)]
        project: Project,
        /// Only this table; repeatable.
        #[arg(long, value_name = "TABLE")]
        table: Vec<String>,
        /// Job history export (JSON, JSON lines or CSV), job manifest, or folder containing a
        /// manifest: its queries are readers too; repeatable.
        #[arg(long, value_name = "PATH")]
        jobs: Vec<PathBuf>,
        /// The stored procedures that the jobs call and do not define: .sql files or folders with
        /// their CREATE PROCEDURE statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON
        /// lines or CSV); repeatable.
        #[arg(long, requires = "jobs", value_name = "PATH")]
        procedures: Vec<PathBuf>,
    },
    /// Check functional dependency contracts against the project: tables, tie-breakers, readers.
    ///
    /// For each contract: whether the project has its tables, whether a pick contract always
    /// picks the same row, which models read the columns it covers, and a read-only query that
    /// returns the rows that break it. The query is printed, not run.
    FdContracts {
        #[command(flatten)]
        project: Project,
        /// A contract file, or a folder of them; repeatable (default: semantic.contracts of
        /// kumosql.yaml). Documents of other kinds are skipped and counted.
        #[arg(long, value_name = "PATH")]
        contracts: Vec<PathBuf>,
        /// A file or folder of logical table names; repeatable (default:
        /// semantic.logical_tables of kumosql.yaml).
        #[arg(long, value_name = "PATH")]
        logical_tables: Vec<PathBuf>,
        /// JSON file mapping table names to {unique_keys, not_null, not_nan, functional_dependencies} (the
        /// format of `ties --facts`), next to the keys the project declares.
        #[arg(long, value_name = "FILE")]
        facts: Option<PathBuf>,
        /// Exit with status 3 on this; repeatable.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<FdContractsGate>,
    },
    /// List the readers of stand-in tables, and whether they could read the canonical table.
    ///
    /// A reader is compliant when the contract covers every column it reads. `reduce` and
    /// `plan-refactor` rewrite such readers.
    StandIns {
        #[command(flatten)]
        project: Project,
        /// A stand-in contract file, or a folder of them; repeatable (default: stand_ins and
        /// semantic.contracts of kumosql.yaml). Documents of other kinds are skipped and counted.
        #[arg(long = "contracts", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        /// A file or folder of logical table names; repeatable (default:
        /// semantic.logical_tables of kumosql.yaml).
        #[arg(long, value_name = "PATH")]
        logical_tables: Vec<PathBuf>,
        /// Exit with status 3 on this; repeatable.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<StandInsGate>,
    },
    /// Report how much of the project its Malloy models, output specs and catalog cover.
    ///
    /// Lists the models without a Malloy source, the measures no output spec or catalog names,
    /// and catalog entries that name something that does not exist.
    SemanticCoverage {
        #[command(flatten)]
        project: Project,
        /// A .malloy file or a folder of them (default: semantic.models of kumosql.yaml).
        #[arg(long, value_name = "PATH")]
        models: Option<PathBuf>,
        /// An output spec, or a folder of them; repeatable (default: semantic.output_specs).
        #[arg(long, value_name = "PATH")]
        output_specs: Vec<PathBuf>,
        /// A kumosql/catalog/v1 file or folder (default: semantic.catalog).
        #[arg(long, value_name = "PATH")]
        catalog: Option<PathBuf>,
        /// A JSON or YAML list of dashboards, each {name, tables, metrics}.
        #[arg(long, value_name = "FILE")]
        dashboards: Option<PathBuf>,
        /// A JSON object with measured table_counts and metrics, copied into the report.
        #[arg(long, value_name = "FILE")]
        profile: Option<PathBuf>,
        /// Exit with status 3 when a layer covers less than this share; repeatable. The report
        /// names the layers.
        #[arg(long = "min-coverage", value_name = "LAYER=RATIO", value_parser = minimum)]
        min_coverage: Vec<CoverageMinimum>,
        /// Exit with status 3 on this.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<CoverageGate>,
    },
}

/// The job figure `measured-savings` adds up.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum SavingUnit {
    BytesBilled,
    BytesProcessed,
    SlotMs,
}

/// The gates of `measured-savings --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SavingsGate {
    /// A change costs more per day after than before.
    Regression,
}

/// The gates of `fd-contracts --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FdContractsGate {
    /// A document is not a valid contract.
    Invalid,
    /// A contract names a table the project does not have.
    Unresolved,
    /// A pick contract is not shown to pick one row.
    Ties,
}

/// The gates of `stand-ins --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StandInsGate {
    /// A contract is not valid.
    Invalid,
    /// A contract names a table the project does not have.
    Unresolved,
    /// A model reads more than the canonical table has.
    NonCompliant,
    /// A model that reads a stand-in could not be judged.
    Unknown,
}

/// The gates of `semantic-coverage --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CoverageGate {
    /// The catalog names a table or metric that does not exist.
    Catalog,
}

fn minimum(text: &str) -> Result<CoverageMinimum, String> {
    let wrong = || "give LAYER=RATIO, such as sqlx_to_malloy=0.8".to_string();
    let (layer, ratio) = text.split_once('=').ok_or_else(wrong)?;
    let ratio = ratio.trim().parse::<f64>().map_err(|_| wrong())?;
    Ok(CoverageMinimum {
        layer: layer.trim().into(),
        ratio: FloatArg::from_f64(ratio).map_err(|_| wrong())?,
    })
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
            | Self::ReportMap { project, .. }
            | Self::TableUsage { project, .. }
            | Self::Workload { project, .. }
            | Self::ModelCosts { project, .. }
            | Self::MeasuredSavings { project, .. }
            | Self::FdContracts { project, .. }
            | Self::StandIns { project, .. }
            | Self::UnusedColumns { project, .. }
            | Self::SemanticCoverage { project, .. } => project,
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
            Self::TableUsage {
                project,
                jobs,
                window,
                table,
            } => (
                project,
                ProjectReport::TableUsage {
                    jobs: window.history(jobs),
                    tables: table,
                },
            ),
            Self::UnusedColumns {
                project,
                table,
                jobs,
                procedures,
            } => (
                project,
                ProjectReport::UnusedColumns(UnusedColumnsArgs {
                    tables: table,
                    jobs,
                    procedures,
                }),
            ),
            Self::Workload {
                project,
                jobs,
                window,
                days,
                table,
                limit,
            } => (
                project,
                ProjectReport::Workload(WorkloadArgs {
                    jobs: window.history(jobs),
                    days: days.map(FloatArg::from_f64).transpose()?,
                    tables: table,
                    limit,
                }),
            ),
            Self::ModelCosts {
                project,
                jobs,
                window,
                labels,
                unattributed_jobs,
                pricing,
            } => (
                project,
                ProjectReport::ModelCosts(ModelCostsArgs {
                    jobs: window.history(jobs),
                    pricing: pricing.args(None),
                    labels,
                    list_unattributed: unattributed_jobs,
                }),
            ),
            Self::MeasuredSavings {
                project,
                jobs,
                window,
                changes,
                window_days,
                unit,
                top,
                fail_on,
            } => (
                project,
                ProjectReport::MeasuredSavings(MeasuredSavingsArgs {
                    jobs: window.history(jobs),
                    changes,
                    window_days: FloatArg::from_f64(window_days)?,
                    unit: match unit {
                        SavingUnit::BytesBilled => "bytes_billed",
                        SavingUnit::BytesProcessed => "bytes_processed",
                        SavingUnit::SlotMs => "slot_ms",
                    }
                    .into(),
                    top,
                    fail_on_regression: fail_on.contains(&SavingsGate::Regression),
                }),
            ),
            Self::FdContracts {
                project,
                contracts,
                logical_tables,
                facts,
                fail_on,
            } => (
                project,
                ProjectReport::FdContracts(FdContractsArgs {
                    contracts,
                    logical_tables,
                    facts: facts.map(JsonInput::File),
                    fail_on_invalid: fail_on.contains(&FdContractsGate::Invalid),
                    fail_on_unresolved: fail_on.contains(&FdContractsGate::Unresolved),
                    fail_on_ties: fail_on.contains(&FdContractsGate::Ties),
                }),
            ),
            Self::StandIns {
                project,
                stand_ins,
                logical_tables,
                fail_on,
            } => (
                project,
                ProjectReport::StandIns(StandInsArgs {
                    contracts: stand_ins,
                    logical_tables,
                    fail_on_invalid: fail_on.contains(&StandInsGate::Invalid),
                    fail_on_unresolved: fail_on.contains(&StandInsGate::Unresolved),
                    fail_on_non_compliant: fail_on.contains(&StandInsGate::NonCompliant),
                    fail_on_unknown: fail_on.contains(&StandInsGate::Unknown),
                }),
            ),
            Self::SemanticCoverage {
                project,
                models,
                output_specs,
                catalog,
                dashboards,
                profile,
                min_coverage,
                fail_on,
            } => (
                project,
                ProjectReport::SemanticCoverage(SemanticCoverageArgs {
                    models,
                    output_specs,
                    catalog,
                    dashboards,
                    profile,
                    minimums: min_coverage,
                    fail_on_catalog: fail_on.contains(&CoverageGate::Catalog),
                }),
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
