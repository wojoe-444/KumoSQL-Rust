//! Argument parsing for `asset-index`, `rename-asset` and `report-dependencies`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    AssetAskArgs, AssetQuestion, AssetSources, CliError, ErrorKind, RenameAction, RenameAssetArgs,
    ReportDependenciesArgs, Request, SavedAssetsRequest, ShownPrincipals,
};

use crate::workbook_args::{Printed, TextFormat};

/// The index file and how the report is printed.
#[derive(Debug, Args)]
pub struct IndexFile {
    /// The asset index (default: asset-index/assets.json in the KumoSQL data folder).
    #[arg(long, value_name = "FILE")]
    index: Option<PathBuf>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

/// How job-history identities are shown.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Principals {
    /// As the job history has them.
    Show,
    /// People as pseudonyms with their domain, service accounts in full.
    Redact,
    /// Counts by project only.
    Hide,
}

/// How much of an answer is shown.
#[derive(Debug, Args)]
pub struct Answered {
    #[command(flatten)]
    file: IndexFile,
    /// Skip this many items of the main list.
    #[arg(long, value_name = "N", default_value_t = 0)]
    offset: usize,
    /// The size of the answer (1000 to 20000). Longer lists are cut and say so.
    #[arg(long, value_name = "N", default_value_t = 4000)]
    max_bytes: usize,
    /// How the identities of job history are shown.
    #[arg(long, value_enum, default_value = "redact")]
    principals: Principals,
    /// Refuse to answer from job history that ends more than two days ago.
    #[arg(long)]
    strict_freshness: bool,
}

/// Build and question a saved index of who reads, writes and names each table.
#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum AssetIndexCmd {
    /// Read sources into the index file, which is made when missing. A source that is in it
    /// already is replaced. Writes nothing else.
    Add {
        /// A Dataform project folder, or a compiled graph (dataform compile --json); repeatable.
        #[arg(long, value_name = "DIR|FILE")]
        dataform: Vec<PathBuf>,
        /// A table schema snapshot (column types of the projects' source tables).
        #[arg(long, value_name = "FILE", requires = "dataform")]
        schema: Option<PathBuf>,
        /// A folder of scheduled-query SQL files; repeatable.
        #[arg(long, value_name = "DIR")]
        sql_jobs: Vec<PathBuf>,
        /// The jobs' destinations, schedules and owners (YAML or JSON; default: a manifest in the
        /// --sql-jobs folder).
        #[arg(long, value_name = "FILE", requires = "sql_jobs")]
        manifest: Option<PathBuf>,
        /// An export of INFORMATION_SCHEMA.JOBS rows or job resources (JSON, JSON lines or CSV);
        /// repeatable. Query text is hashed, never stored.
        #[arg(long, value_name = "FILE")]
        job_history: Vec<PathBuf>,
        /// A project whose jobs the --job-history files hold completely; repeatable.
        #[arg(long, value_name = "PROJECT", requires = "job_history")]
        covers: Vec<String>,
        /// A project whose job history could not be exported, and why; repeatable. Answers name
        /// it as unknown.
        #[arg(long, value_name = "PROJECT=REASON")]
        unavailable: Vec<String>,
        /// A Tableau workbook, or a folder of them; repeatable.
        #[arg(long, value_name = "PATH")]
        workbooks: Vec<PathBuf>,
        /// A Jupyter notebook, or a folder of them; repeatable.
        #[arg(long, value_name = "PATH")]
        notebooks: Vec<PathBuf>,
        /// A boundary file: producers and consumers outside the code; repeatable.
        #[arg(long, value_name = "FILE")]
        boundary: Vec<PathBuf>,
        /// A folder of documentation to search for table names; repeatable.
        #[arg(long, value_name = "DIR")]
        docs: Vec<PathBuf>,
        /// A report dependency file; repeatable.
        #[arg(long, value_name = "FILE")]
        reports: Vec<PathBuf>,
        /// The project of table names without one, in SQL jobs, job history and notebooks.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// The dataset of table names without one, in SQL jobs and notebooks.
        #[arg(long, value_name = "DATASET")]
        dataset: Option<String>,
        /// Another folder to search for the names of the projects' and jobs' tables; repeatable.
        #[arg(long, value_name = "DIR")]
        scan: Vec<PathBuf>,
        /// Do not ask git when each file last changed and by whom.
        #[arg(long)]
        no_git: bool,
        /// Store the identities of job history as salted hashes. Only for a new index.
        #[arg(long)]
        hash_principals: bool,
        #[command(flatten)]
        file: IndexFile,
    },
    /// Read every source of the index again. A source that is gone keeps what it said before.
    Refresh {
        #[command(flatten)]
        file: IndexFile,
    },
    /// The sources of the index and what could not be read in them.
    Show {
        /// Also list the tables whose name holds TEXT (without TEXT: every table).
        #[arg(long, value_name = "TEXT", num_args = 0..=1, default_missing_value = "")]
        tables: Option<String>,
        #[command(flatten)]
        file: IndexFile,
    },
    /// Ask who writes, reads, owns or names a table, how fresh it is, or where a column is defined.
    Ask {
        #[command(subcommand)]
        question: Question,
    },
}

/// One question about the index. The answer lists what the index cannot see as `unknown`.
#[derive(Debug, Subcommand)]
pub enum Question {
    /// What writes a table: models, jobs and job-history principals, and the files that define it.
    Writers {
        /// The table: table, dataset.table or project.dataset.table.
        table: String,
        #[command(flatten)]
        answered: Answered,
    },
    /// Who reads a table, in job history and in code, workbooks and notebooks.
    Readers {
        /// The table: table, dataset.table or project.dataset.table.
        table: String,
        /// Only reads since then: 90d, 12w, 6m, 24h, or a date such as 2026-09-01.
        #[arg(long, value_name = "WHEN")]
        since: Option<String>,
        /// Only readers that run outside the table's own project.
        #[arg(long)]
        outside_project: bool,
        /// Leave out readers in code, workbooks and notebooks.
        #[arg(long)]
        job_history_only: bool,
        #[command(flatten)]
        answered: Answered,
    },
    /// When a table was last loaded according to job history, and whether it is late.
    Freshness {
        /// The table: table, dataset.table or project.dataset.table.
        table: String,
        #[command(flatten)]
        answered: Answered,
    },
    /// Who owns a table: declared owners first, then who writes it and who changed its file.
    Owner {
        /// The table: table, dataset.table or project.dataset.table.
        table: String,
        #[command(flatten)]
        answered: Answered,
    },
    /// Which tables compute a column, declare it or pass it through.
    WhereDefined {
        /// A column name, or table.column.
        column: String,
        /// Only in this table.
        #[arg(long, value_name = "TABLE")]
        table: Option<String>,
        #[command(flatten)]
        answered: Answered,
    },
    /// Every place a table is named in code, configs, docs and workbooks.
    References {
        /// The table: table, dataset.table or project.dataset.table.
        table: String,
        /// Only references of this kind (framework_ref, qualified_name, partial_name, yaml_name,
        /// markdown_link, file_name, workbook_relation, ...).
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Leave out generated files.
        #[arg(long)]
        no_generated: bool,
        /// Add each reference's character offsets, name parts and file hash.
        #[arg(long)]
        exact: bool,
        #[command(flatten)]
        answered: Answered,
    },
}

fn ask(question: AssetQuestion, answered: Answered) -> (SavedAssetsRequest, bool) {
    let request = SavedAssetsRequest::Ask(AssetAskArgs {
        index: answered.file.index,
        question,
        offset: answered.offset,
        max_bytes: answered.max_bytes,
        principals: match answered.principals {
            Principals::Show => ShownPrincipals::Show,
            Principals::Redact => ShownPrincipals::Redact,
            Principals::Hide => ShownPrincipals::Hide,
        },
        strict_freshness: answered.strict_freshness,
    });
    (request, answered.file.pretty)
}

impl AssetIndexCmd {
    pub fn request(self) -> (Request, bool) {
        let (request, pretty) = match self {
            Self::Add {
                dataform,
                schema,
                sql_jobs,
                manifest,
                job_history,
                covers,
                unavailable,
                workbooks,
                notebooks,
                boundary,
                docs,
                reports,
                project,
                dataset,
                scan,
                no_git,
                hash_principals,
                file,
            } => (
                SavedAssetsRequest::Add(Box::new(AssetSources {
                    index: file.index,
                    dataform,
                    schema,
                    sql_jobs,
                    manifest,
                    job_history,
                    covers,
                    unavailable,
                    workbooks,
                    notebooks,
                    boundary,
                    docs,
                    reports,
                    project,
                    dataset,
                    scan,
                    git: !no_git,
                    hash_principals,
                })),
                file.pretty,
            ),
            Self::Refresh { file } => (
                SavedAssetsRequest::Refresh { index: file.index },
                file.pretty,
            ),
            Self::Show { tables, file } => (
                SavedAssetsRequest::Show {
                    index: file.index,
                    tables,
                },
                file.pretty,
            ),
            Self::Ask { question } => question.request(),
        };
        (Request::SavedAssets(request), pretty)
    }
}

impl Question {
    fn request(self) -> (SavedAssetsRequest, bool) {
        match self {
            Self::Writers { table, answered } => ask(AssetQuestion::Writers { table }, answered),
            Self::Readers {
                table,
                since,
                outside_project,
                job_history_only,
                answered,
            } => ask(
                AssetQuestion::Readers {
                    table,
                    since,
                    outside_project,
                    job_history_only,
                },
                answered,
            ),
            Self::Freshness { table, answered } => {
                ask(AssetQuestion::Freshness { table }, answered)
            }
            Self::Owner { table, answered } => ask(AssetQuestion::Owner { table }, answered),
            Self::WhereDefined {
                column,
                table,
                answered,
            } => ask(AssetQuestion::WhereDefined { column, table }, answered),
            Self::References {
                table,
                kind,
                no_generated,
                exact,
                answered,
            } => ask(
                AssetQuestion::References {
                    table,
                    kind,
                    no_generated,
                    exact,
                },
                answered,
            ),
        }
    }
}

/// `kumosql report-dependencies`.
#[derive(Debug, Args)]
pub struct ReportDependencies {
    /// A JSON file with the saved responses of the OpenMetadata API: {"dashboards": [..],
    /// "data_models": [..], "pipelines": [..], "lineage": [..]}. Each list is optional.
    #[arg(value_name = "FILE")]
    records: PathBuf,
    /// The day the responses were saved.
    #[arg(long, value_name = "YYYY-MM-DD")]
    captured_on: String,
    /// A JSON object from the catalog's table names (service.database.schema.table) to
    /// project.dataset.table names. Run without it first: `unmapped` lists the names to fill in.
    #[arg(long, value_name = "FILE")]
    tables: Option<PathBuf>,
    /// Write the report dependency file here. An existing file is never replaced, and nothing is
    /// written when a table has no BigQuery name.
    #[arg(long, short = 'o', value_name = "FILE")]
    output: Option<PathBuf>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

impl ReportDependencies {
    pub fn request(self) -> (Request, bool) {
        let request = SavedAssetsRequest::ReportDependencies(ReportDependenciesArgs {
            records: self.records,
            tables: self.tables,
            captured_on: self.captured_on,
            output: self.output,
        });
        (Request::SavedAssets(request), self.pretty)
    }
}

/// `kumosql rename-asset`.
#[derive(Debug, Args)]
pub struct RenameAsset {
    /// The tables and their new names: OLD NEW [OLD NEW ...].
    #[arg(value_name = "OLD NEW")]
    names: Vec<String>,
    /// More pairs from a file: OLD NEW lines, or YAML or JSON {old: new}.
    #[arg(long, value_name = "FILE")]
    pairs: Option<PathBuf>,
    /// The asset index (default: asset-index/assets.json in the KumoSQL data folder).
    #[arg(long, value_name = "FILE")]
    index: Option<PathBuf>,
    /// Use a plan saved with --output, for --apply or --check.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["names", "pairs", "index"])]
    plan: Option<PathBuf>,
    /// Write the edits: all of them, or none when a file changed since the plan was made. Then
    /// search again for the old names.
    #[arg(long, conflicts_with = "check")]
    apply: bool,
    /// Only search for the old names, and exit with status 3 when one is left.
    #[arg(long)]
    check: bool,
    /// Search this folder in place of the folders of the plan or the index; repeatable.
    #[arg(long = "root", value_name = "DIR", requires = "check")]
    roots: Vec<PathBuf>,
    /// Save the plan to this new file. An existing file is never replaced.
    #[arg(long, short = 'o', value_name = "FILE", conflicts_with_all = ["plan", "check"])]
    output: Option<PathBuf>,
    /// Edit generated files too, instead of listing them to regenerate.
    #[arg(long, conflicts_with_all = ["plan", "check"])]
    edit_generated: bool,
    /// Also edit references that may name another table of the same name.
    #[arg(long, conflicts_with_all = ["plan", "check"])]
    include_ambiguous: bool,
    /// Also change workbook data sources that read an old table, with the verified workbook patch.
    #[arg(long, conflicts_with_all = ["plan", "check"])]
    edit_workbooks: bool,
    /// Old names left in generated files do not fail the check.
    #[arg(long)]
    ignore_generated: bool,
    /// Workbooks that still read an old table do not fail the check.
    #[arg(long)]
    ignore_workbooks: bool,
    /// The most references listed per group in the text form (default 40).
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    #[command(flatten)]
    printed: Printed,
}

impl RenameAsset {
    pub fn request(self) -> Result<(Request, bool), CliError> {
        let text = self.printed.format == TextFormat::Text;
        if self.limit.is_some() && !text {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--limit is for --format text: the JSON lists every reference",
            ));
        }
        let action = if self.check {
            RenameAction::Check { roots: self.roots }
        } else if self.apply {
            RenameAction::Apply
        } else {
            RenameAction::Plan
        };
        let request = SavedAssetsRequest::Rename {
            args: Box::new(RenameAssetArgs {
                names: self.names,
                pairs: self.pairs,
                plan: self.plan,
                index: self.index,
                edit_generated: self.edit_generated,
                include_ambiguous: self.include_ambiguous,
                edit_workbooks: self.edit_workbooks,
                action,
                save_plan: self.output,
                ignore_generated: self.ignore_generated,
                ignore_workbooks: self.ignore_workbooks,
            }),
            text: text.then_some(self.limit.unwrap_or(40)),
        };
        Ok((Request::SavedAssets(request), self.printed.pretty))
    }
}
