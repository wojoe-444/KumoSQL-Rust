//! Argument parsing for offline parity batch A commands.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use kumosql_cli::{
    read_bounded_json, AdmitPolicy, CliError, ColumnDocsInputs, CoverageEvidence, ErrorKind,
    ImpactKind, ImpactSampleArgs, ImpactView, JsonInput, ParityCoreRequest, RecordFormat,
    RepresentativeKind, Request, WarehouseChains, WarehouseFiles, WarehouseFormat,
    WarehouseOutputOptions, WarehouseRowView,
};

use super::shared_args::{
    CompiledArg, ContractEvidenceArgs, OptionalProjectGraphArg, ProjectKnowledgeArgs,
};
use super::Common;

#[derive(Debug, Args)]
pub struct SqlArgs {
    /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
    #[arg(default_value = "-")]
    sql: String,
    /// Run offline (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

/// The gates of `contracts-admit --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AdmitGate {
    /// Contracts contradict each other.
    Conflicts,
}

/// The gates of `project-checks --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProjectChecksFailOn {
    /// There is a finding (with --check, of that check).
    Findings,
}

#[derive(Debug, Subcommand)]
pub enum ParityCore {
    /// Structural complexity score and breakdown for SQL or SQLX.
    #[command(name = "sql-complexity")]
    SqlComplexity(SqlArgs),
    /// Validate that SQL is a single read-only SELECT statement.
    #[command(name = "sql-validate")]
    SqlValidate {
        #[command(flatten)]
        sql: SqlArgs,
        /// Maximum allowed query length in characters (default: 20000).
        #[arg(long, value_name = "CHARS")]
        max_chars: Option<usize>,
    },
    /// Split and classify GoogleSQL script statements without echoing raw SQL text.
    #[command(name = "sql-script")]
    SqlScript {
        #[command(flatten)]
        sql: SqlArgs,
        /// List the tables that the script reads, writes and makes temporarily, by name.
        #[arg(long)]
        tables: bool,
    },
    /// Translate GoogleSQL or static SQLX to DuckDB SQL offline (never runs DuckDB).
    #[command(name = "translate-duckdb")]
    TranslateDuckdb {
        #[command(flatten)]
        sql: SqlArgs,
        /// JSON file (or - for stdin) mapping SQLX relations and optional self_table.
        #[arg(long, value_name = "FILE", conflicts_with = "bindings_json")]
        bindings: Option<PathBuf>,
        /// Inline JSON object mapping SQLX relations and optional self_table.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        bindings_json: Option<String>,
    },
    /// Evaluate GoogleSQL or static SQLX in memory over JSON table rows.
    Eval {
        #[command(flatten)]
        sql: SqlArgs,
        /// Tables/params JSON file, or - for stdin.
        #[arg(long, value_name = "FILE", conflicts_with = "tables_json")]
        tables: Option<PathBuf>,
        /// Inline tables/params JSON object.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        tables_json: Option<String>,
        /// The rows of one table in a data file (.csv, .tsv, .json or .jsonl); repeatable. Each
        /// column has the type that all its values fit.
        #[arg(long = "table", value_name = "NAME=FILE")]
        table_files: Vec<String>,
        /// A file with CREATE TABLE FUNCTION statements that the query calls; repeatable.
        #[arg(long = "table-function", value_name = "FILE")]
        table_functions: Vec<PathBuf>,
        /// Session time zone (default: UTC).
        #[arg(long, value_name = "TZ")]
        time_zone: Option<String>,
        /// Fixed instant in microseconds since the Unix epoch.
        #[arg(long, value_name = "MICROS")]
        now_micros: Option<i64>,
    },
    /// Propagate admitted contract facts through a Dataform project pipeline.
    #[command(name = "facts-propagate")]
    FactsPropagate {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Contract manifest (JSON or YAML) or saved facts report.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Admission policy (default: contractual).
        #[arg(long, value_enum, default_value_t = AdmitPolicy::Contractual)]
        policy: AdmitPolicy,
        /// Caller-supplied Unix timestamp in seconds.
        #[arg(long, value_name = "SECONDS")]
        now: Option<i64>,
        /// Maximum observation age in seconds.
        #[arg(long, value_name = "SECONDS")]
        max_age_seconds: Option<i64>,
        #[command(flatten)]
        evidence: ContractEvidenceArgs,
        /// List the facts that no longer hold without this contract (its label or its fact id);
        /// repeatable.
        #[arg(long, value_name = "CONTRACT", requires = "contracts")]
        without: Vec<String>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Admit a JSON/YAML contract manifest (or saved facts report) under a policy.
    #[command(name = "contracts-admit")]
    ContractsAdmit {
        /// Contract manifest (JSON or YAML) or saved facts report.
        #[arg(value_name = "CONTRACTS")]
        contracts: PathBuf,
        /// Admission policy (default: analysis). `active_assertions` also admits enabled
        /// assertion contracts, assumed to pass, as conditional (never verified) facts.
        #[arg(long, value_enum, default_value_t = AdmitPolicy::Analysis)]
        policy: AdmitPolicy,
        /// Shorthand for `--policy active_assertions`.
        #[arg(long, conflicts_with = "policy")]
        assume_assertions: bool,
        /// `require_check_sql`: give the read-only check SQL of each converted unique key and NOT
        /// NULL fact that is not authorized.
        #[arg(long, value_name = "RULE")]
        data: Option<String>,
        /// A table known to have rows; repeatable. Contracts that no row can satisfy together are
        /// then listed under `conflicts`.
        #[arg(long, value_name = "TABLE")]
        nonempty: Vec<String>,
        /// Exit with status 3 on this.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<AdmitGate>,
        /// Caller-supplied Unix timestamp in seconds.
        #[arg(long, value_name = "SECONDS")]
        now: Option<i64>,
        /// Maximum observation age in seconds.
        #[arg(long, value_name = "SECONDS")]
        max_age_seconds: Option<i64>,
        #[command(flatten)]
        evidence: ContractEvidenceArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Simplify a query using functional dependencies and unique keys.
    #[command(name = "simplify-fd")]
    SimplifyFd {
        #[command(flatten)]
        sql: SqlArgs,
        /// JSON file (or - for stdin) mapping table names to {unique_keys, not_null, not_nan,
        /// functional_dependencies}.
        #[arg(long, value_name = "FILE", conflicts_with = "fds_json")]
        fds: Option<PathBuf>,
        /// The facts of the JSON file, inline.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        fds_json: Option<String>,
        /// Representative aggregate for removed GROUP BY dependents.
        #[arg(long, value_enum, default_value_t = RepresentativeKind::Auto)]
        representative: RepresentativeKind,
        /// Disable DISTINCT simplification.
        #[arg(long)]
        no_distinct: bool,
        /// Disable window PARTITION BY simplification.
        #[arg(long)]
        no_partition_by: bool,
        /// Contract manifest (JSON or YAML) or saved facts report whose facts count beside --fds.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Local table schema file, or - for stdin.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
    },
    /// Inspect a query for tie-dependent operations.
    Ties {
        #[command(flatten)]
        sql: SqlArgs,
        /// JSON file (or - for stdin) mapping table names to {unique_keys, not_null, not_nan,
        /// functional_dependencies}.
        #[arg(long, value_name = "FILE", conflicts_with = "facts_json")]
        facts: Option<PathBuf>,
        /// The facts of the JSON file, inline.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        facts_json: Option<String>,
        /// Contract manifest (JSON or YAML) or saved facts report whose facts count beside
        /// --facts.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Local table schema file, or - for stdin.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
    },
    /// Dataform project DAG nodes, edges, topological layers, roots, leaves, and cycles.
    #[command(name = "pipeline-graph")]
    PipelineGraph {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Job history export (JSON, JSONL or CSV) whose recorded reads are edges too, marked
        /// observed; repeatable.
        #[arg(long, value_name = "FILE")]
        jobs: Vec<PathBuf>,
        /// Only the jobs of --jobs whose field has this value, such as user_email or
        /// statement_type (repeatable; every one must match).
        #[arg(long, value_name = "FIELD=VALUE", requires = "jobs")]
        jobs_where: Vec<String>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Downstream blast radius for a table or column change in a Dataform project.
    Impact {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Target table name or key.
        #[arg(
            long,
            value_name = "TABLE",
            required_unless_present = "target",
            conflicts_with = "target"
        )]
        table: Option<String>,
        /// Optional target column name.
        #[arg(long, value_name = "COLUMN")]
        column: Option<String>,
        /// The column to follow as TABLE.COLUMN (the text after the last dot is the column), in
        /// place of --table and --column.
        #[arg(long, value_name = "TABLE.COLUMN", conflicts_with = "column")]
        target: Option<String>,
        /// Job history (an export, a manifest or a job folder) whose SQL joins the project's column
        /// lineage; its edges are labeled jobs. The tables an export records as read are listed in
        /// observed and queried, also for jobs without query text. Repeatable.
        #[arg(long, value_name = "PATH")]
        jobs: Vec<PathBuf>,
        /// The stored procedures that the jobs call and do not define: .sql files or folders with
        /// their CREATE PROCEDURE statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON
        /// lines or CSV); repeatable. A CALL is then read as the procedure's body.
        #[arg(long, requires = "jobs", value_name = "PATH")]
        procedures: Vec<PathBuf>,
        /// Report dependency file (version 1 JSON, as `report-dependencies` writes): dashboards and
        /// other reports that read a table; repeatable.
        #[arg(long, value_name = "FILE")]
        reports: Vec<PathBuf>,
        /// List only models whose key or name matches this glob (repeatable; `*` and `?`). The
        /// other readers are counted in out_of_scope.
        #[arg(long = "select", value_name = "GLOB")]
        select: Vec<String>,
        /// List only models with this tag (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// List only models whose file is in this project folder (repeatable).
        #[arg(long = "folder", value_name = "DIR")]
        folders: Vec<String>,
        /// Hops of column lineage to follow (default: all).
        #[arg(long, value_name = "N")]
        depth: Option<usize>,
        /// Counts only for the column report: no edges or consumers.
        #[arg(long, conflicts_with = "format")]
        summary: bool,
        /// json (one document) or ndjson (the edges and consumers of the column, one JSON object
        /// per line).
        #[arg(long, value_enum, value_name = "FORMAT")]
        format: Option<RecordFormat>,
        /// Change kind (default: drop-column when --column is given, else drop-table).
        #[arg(long, value_enum)]
        kind: Option<ImpactKind>,
        /// Usage exports of readers outside the project (a kumosql/usage/v1 document, rows of
        /// consumer, table and columns, job history, an assets report, a workbook or notebook);
        /// repeatable. The consumers the change reaches are listed as external_consumers.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Compare before/after schema snapshots against a Dataform project.
    #[command(name = "schema-change")]
    SchemaChange {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Baseline schema snapshot file.
        #[arg(long, value_name = "FILE")]
        before: PathBuf,
        /// Updated schema snapshot file.
        #[arg(long, value_name = "FILE")]
        after: PathBuf,
        /// A column that was renamed (repeatable). Without it a rename is a dropped column and an
        /// added one, and every reader breaks.
        #[arg(long = "rename", value_name = "TABLE.OLD=NEW")]
        renames: Vec<String>,
        #[command(flatten)]
        compiled: CompiledArg,
        /// Run offline (the only mode).
        #[arg(long)]
        offline: bool,
        /// Indent the JSON.
        #[arg(long)]
        pretty: bool,
    },
    /// Static repository checks for a Dataform project.
    #[command(name = "project-checks")]
    ProjectChecks {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Only this check, such as defined_twice or loader_diagnostics. An unknown name lists
        /// them all.
        #[arg(long, value_name = "CHECK")]
        check: Option<String>,
        /// Exit with status 3 on this.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<ProjectChecksFailOn>,
        #[command(flatten)]
        knowledge: ProjectKnowledgeArgs,
        #[command(flatten)]
        render: crate::format_args::FormatArgs,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Column documentation extraction and coverage metrics for a Dataform project.
    #[command(name = "column-docs")]
    ColumnDocs {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Limit output to one table key or name.
        #[arg(long, value_name = "TABLE")]
        table: Option<String>,
        /// A folder of Markdown pages with a table of columns and descriptions per project table;
        /// repeatable. A description that the project declares is kept over theirs.
        #[arg(long, value_name = "DIR")]
        docs: Vec<PathBuf>,
        /// A JSON or YAML file of column attributes ({"table.column": {"description": "..."}}),
        /// which replace the ones the project declares.
        #[arg(long, value_name = "FILE")]
        column_attributes: Option<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Pipeline coverage metrics and optional release-gate thresholds.
    Coverage {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Thresholds JSON file, or - for stdin.
        #[arg(long, value_name = "FILE", conflicts_with = "thresholds_json")]
        thresholds: Option<PathBuf>,
        /// Inline thresholds JSON object.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        thresholds_json: Option<String>,
        /// Job history export (JSON, JSONL or CSV): its reads are counted beside the edges read
        /// from the SQL (repeatable).
        #[arg(long, value_name = "FILE")]
        jobs: Vec<PathBuf>,
        /// A reviewer's counts per sampled impact report, a JSON object of
        /// {id: {correct, false_positive, missed}}: scored as precision, recall and accuracy.
        #[arg(long, value_name = "FILE")]
        verdicts: Option<PathBuf>,
        /// List this many impact reports to review (1 to 1000), each with the id its counts take
        /// in --verdicts.
        #[arg(long, value_name = "N")]
        sample: Option<usize>,
        /// The same seed picks the same reports.
        #[arg(long, value_name = "TEXT", default_value = "0", requires = "sample")]
        sample_seed: String,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Warehouse column lineage table from local job-history exports and optional schema/project.
    #[command(name = "warehouse-lineage")]
    WarehouseLineage {
        /// Job history export file (JSON, JSONL, or CSV) or job folder. Repeat for multiple inputs.
        #[arg(long, value_name = "PATH")]
        jobs: Vec<PathBuf>,
        /// The stored procedures that the jobs call and do not define: .sql files or folders with
        /// their CREATE PROCEDURE statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON
        /// lines or CSV); repeatable. A CALL is then read as the procedure's body.
        #[arg(long, value_name = "PATH")]
        procedures: Vec<PathBuf>,
        /// Optional Dataform project folder to extend.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Optional INFORMATION_SCHEMA.COLUMNS snapshot file (JSON, JSONL, or CSV).
        #[arg(long, value_name = "FILE")]
        columns: Option<PathBuf>,
        /// Root table pattern where lineage stops as complete. Repeat for multiple patterns.
        #[arg(long, value_name = "PATTERN")]
        root: Vec<String>,
        /// Target table pattern to emit column rows for. Repeat for multiple patterns.
        #[arg(long, value_name = "PATTERN")]
        target: Vec<String>,
        /// Row view mode: per-writer, union, or both.
        #[arg(long, value_enum, default_value_t = WarehouseRowView::PerWriter)]
        rows: WarehouseRowView,
        /// Start of the history window (inclusive, ISO timestamp or YYYY-MM-DD).
        #[arg(long, value_name = "TIME")]
        window_start: Option<String>,
        /// End of the history window (exclusive, ISO timestamp or YYYY-MM-DD).
        #[arg(long, value_name = "TIME")]
        window_end: Option<String>,
        /// Output form: json (one document, the default) or jsonl (one record per line: a
        /// header, the inputs, the summary, then each table, column row and shared chain step).
        #[arg(long, value_enum, default_value_t = WarehouseFormat::Json)]
        format: WarehouseFormat,
        /// How each column row writes its upstream chain: inline (the default), shared (each
        /// step once in chain_steps, rows list chain_refs) or omit.
        #[arg(long, value_enum, default_value_t = WarehouseChains::Inline)]
        chains: WarehouseChains,
        /// Leave out detail that grows with the graph rather than the targets: inline chains,
        /// the column lists of star expansions, and all but the first --detail-job-ids writers
        /// and readers of a table row.
        #[arg(long)]
        compact: bool,
        /// Job ids a table's detail lists before "and K more" (default 10; 0 gives a count).
        #[arg(long, value_name = "N")]
        detail_job_ids: Option<usize>,
        /// Also write the column rows to FILE: CSV for .csv, JSON lines for .jsonl or .ndjson, a
        /// JSON array for any other suffix. An existing file is replaced.
        #[arg(long, value_name = "FILE")]
        columns_out: Option<PathBuf>,
        /// Also write the table rows to FILE, in the same formats.
        #[arg(long, value_name = "FILE")]
        tables_out: Option<PathBuf>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        #[command(flatten)]
        common: Common,
    },
}

pub(crate) fn is_stdin(path: &Option<PathBuf>) -> bool {
    path.as_deref() == Some(Path::new("-"))
}

/// `value`, or all of stdin when it is `-`.
pub(crate) fn read_sql(value: String) -> Result<String, CliError> {
    if value != "-" {
        return Ok(value);
    }
    std::io::read_to_string(std::io::stdin().lock())
        .map_err(|_| CliError::new(ErrorKind::NotReadable, "cannot read stdin as UTF-8"))
}

pub(crate) fn check_single_stdin(count: usize) -> Result<(), CliError> {
    if count > 1 {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "only one input may use stdin",
        ));
    }
    Ok(())
}

pub(crate) fn resolve_json_input(
    file: Option<PathBuf>,
    inline: Option<String>,
    role: &str,
) -> Result<Option<JsonInput>, CliError> {
    match (file, inline) {
        (Some(path), None) if path.as_os_str() == "-" => Ok(Some(JsonInput::Text(
            read_bounded_json(std::io::stdin().lock(), role)?,
        ))),
        (Some(path), None) => Ok(Some(JsonInput::File(path))),
        (None, Some(text)) => Ok(Some(JsonInput::Text(text))),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(CliError::new(
            ErrorKind::BadArguments,
            format!("give either a {role} file or inline JSON"),
        )),
    }
}

impl ParityCore {
    /// Returns `(schema_slot, pretty, stdin_already_used)` for commands supporting `--schema -`.
    pub fn stdin_schema(&mut self) -> Option<(&mut Option<PathBuf>, bool, bool)> {
        match self {
            ParityCore::FactsPropagate { common, .. }
            | ParityCore::ContractsAdmit { common, .. }
            | ParityCore::PipelineGraph { common, .. }
            | ParityCore::Impact { common, .. }
            | ParityCore::ProjectChecks { common, .. }
            | ParityCore::ColumnDocs { common, .. }
            | ParityCore::WarehouseLineage { common, .. } => {
                Some((&mut common.schema, common.pretty, false))
            }
            ParityCore::Coverage {
                common,
                thresholds,
                verdicts,
                ..
            } => Some((
                &mut common.schema,
                common.pretty,
                is_stdin(thresholds) || is_stdin(verdicts),
            )),
            ParityCore::SimplifyFd {
                sql, fds, schema, ..
            } => Some((schema, sql.pretty, sql.sql == "-" || is_stdin(fds))),
            ParityCore::Ties {
                sql, facts, schema, ..
            } => Some((schema, sql.pretty, sql.sql == "-" || is_stdin(facts))),
            ParityCore::SqlComplexity(_)
            | ParityCore::SqlValidate { .. }
            | ParityCore::SqlScript { .. }
            | ParityCore::TranslateDuckdb { .. }
            | ParityCore::Eval { .. }
            | ParityCore::SchemaChange { .. } => None,
        }
    }

    pub fn request(self) -> Result<(Request, bool), CliError> {
        let mut render = None;
        let (req, pretty) = match self {
            ParityCore::SqlComplexity(args) => (
                ParityCoreRequest::SqlComplexity {
                    sql: read_sql(args.sql)?,
                },
                args.pretty,
            ),
            ParityCore::SqlValidate { sql, max_chars } => (
                ParityCoreRequest::SqlValidate {
                    sql: read_sql(sql.sql)?,
                    max_chars,
                },
                sql.pretty,
            ),
            ParityCore::SqlScript { sql, tables } => (
                ParityCoreRequest::SqlScript {
                    sql: read_sql(sql.sql)?,
                    tables,
                },
                sql.pretty,
            ),
            ParityCore::TranslateDuckdb {
                sql,
                bindings,
                bindings_json,
            } => {
                check_single_stdin(usize::from(sql.sql == "-") + usize::from(is_stdin(&bindings)))?;
                let sql_text = read_sql(sql.sql)?;
                let bindings = resolve_json_input(bindings, bindings_json, "bindings JSON")?;
                (
                    ParityCoreRequest::TranslateDuckdb {
                        sql: sql_text,
                        bindings,
                    },
                    sql.pretty,
                )
            }
            ParityCore::Eval {
                sql,
                tables,
                tables_json,
                table_files,
                table_functions,
                time_zone,
                now_micros,
            } => {
                check_single_stdin(usize::from(sql.sql == "-") + usize::from(is_stdin(&tables)))?;
                let sql_text = read_sql(sql.sql)?;
                let tables = resolve_json_input(tables, tables_json, "tables JSON")?;
                (
                    ParityCoreRequest::Eval {
                        sql: sql_text,
                        tables,
                        time_zone,
                        now_micros,
                        files: kumosql_cli::EvalFiles {
                            tables: table_files,
                            table_functions,
                        },
                    },
                    sql.pretty,
                )
            }
            ParityCore::FactsPropagate {
                project_dir,
                contracts,
                policy,
                now,
                max_age_seconds,
                evidence,
                without,
                compiled,
                common,
            } => (
                ParityCoreRequest::FactsPropagate {
                    without,
                    project_dir,
                    compiled: compiled.compiled,
                    contracts,
                    policy,
                    now,
                    max_age_seconds,
                    evidence: evidence.evidence(),
                    schema: common.schema,
                },
                common.pretty,
            ),
            ParityCore::ContractsAdmit {
                contracts,
                policy,
                assume_assertions,
                data,
                nonempty,
                fail_on,
                now,
                max_age_seconds,
                evidence,
                common,
            } => (
                ParityCoreRequest::ContractsAdmit {
                    contracts,
                    policy: if assume_assertions {
                        AdmitPolicy::ActiveAssertions
                    } else {
                        policy
                    },
                    now,
                    max_age_seconds,
                    evidence: evidence.evidence(),
                    data,
                    nonempty,
                    fail_on_conflicts: fail_on.contains(&AdmitGate::Conflicts),
                    schema: common.schema,
                },
                common.pretty,
            ),
            ParityCore::SimplifyFd {
                sql,
                fds,
                fds_json,
                representative,
                no_distinct,
                no_partition_by,
                contracts,
                schema,
            } => {
                check_single_stdin(usize::from(sql.sql == "-") + usize::from(is_stdin(&fds)))?;
                let sql_text = read_sql(sql.sql)?;
                let fds = resolve_json_input(fds, fds_json, "table facts JSON")?;
                (
                    ParityCoreRequest::SimplifyFd {
                        sql: sql_text,
                        fds,
                        contracts,
                        representative,
                        distinct: !no_distinct,
                        partition_by: !no_partition_by,
                        schema,
                    },
                    sql.pretty,
                )
            }
            ParityCore::Ties {
                sql,
                facts,
                facts_json,
                contracts,
                schema,
            } => {
                check_single_stdin(usize::from(sql.sql == "-") + usize::from(is_stdin(&facts)))?;
                let sql_text = read_sql(sql.sql)?;
                let facts = resolve_json_input(facts, facts_json, "table facts JSON")?;
                (
                    ParityCoreRequest::Ties {
                        sql: sql_text,
                        facts,
                        contracts,
                        schema,
                    },
                    sql.pretty,
                )
            }
            ParityCore::PipelineGraph {
                project_dir,
                jobs,
                jobs_where,
                compiled,
                common,
            } => (
                ParityCoreRequest::PipelineGraph {
                    project_dir,
                    compiled: compiled.compiled,
                    jobs,
                    jobs_where,
                    schema: common.schema,
                },
                common.pretty,
            ),
            ParityCore::Impact {
                project_dir,
                table,
                column,
                target,
                jobs,
                procedures,
                reports,
                select,
                tags,
                folders,
                depth,
                summary,
                format,
                kind,
                usage,
                compiled,
                common,
            } => {
                let (table, column) = match (table, target) {
                    (_, Some(target)) => match target.rsplit_once('.') {
                        Some((table, column)) if !table.is_empty() && !column.is_empty() => {
                            (table.to_string(), Some(column.to_string()))
                        }
                        _ => {
                            return Err(CliError::new(
                                ErrorKind::BadArguments,
                                "--target must be TABLE.COLUMN",
                            ))
                        }
                    },
                    (Some(table), None) => (table, column),
                    (None, None) => {
                        return Err(CliError::new(
                            ErrorKind::BadArguments,
                            "name the target with --table or --target",
                        ))
                    }
                };
                (
                    ParityCoreRequest::Impact {
                        project_dir,
                        compiled: compiled.compiled,
                        table,
                        column,
                        kind,
                        schema: common.schema,
                        usage,
                        view: ImpactView {
                            jobs,
                            procedures,
                            reports,
                            select,
                            tags,
                            folders,
                            depth,
                            summary,
                            format: format.unwrap_or_default(),
                        },
                    },
                    common.pretty,
                )
            }
            ParityCore::SchemaChange {
                project_dir,
                before,
                after,
                renames,
                compiled,
                pretty,
                ..
            } => (
                ParityCoreRequest::SchemaChange {
                    project_dir,
                    compiled: compiled.compiled,
                    before,
                    after,
                    renames,
                },
                pretty,
            ),
            ParityCore::ProjectChecks {
                project_dir,
                check,
                fail_on,
                knowledge,
                render: format,
                compiled,
                common,
            } => {
                render = Some(format);
                (
                    ParityCoreRequest::ProjectChecks {
                        project_dir,
                        check,
                        schema: common.schema,
                        options: Box::new(kumosql_cli::ProjectCheckOptions {
                            inputs: kumosql_cli::McpCallInputs {
                                compiled: compiled.compiled,
                                ..knowledge.inputs()
                            },
                            fail_on_findings: fail_on.contains(&ProjectChecksFailOn::Findings),
                        }),
                    },
                    common.pretty,
                )
            }
            ParityCore::ColumnDocs {
                project_dir,
                table,
                docs,
                column_attributes,
                compiled,
                common,
            } => (
                ParityCoreRequest::ColumnDocs {
                    project_dir,
                    compiled: compiled.compiled,
                    table,
                    inputs: ColumnDocsInputs {
                        docs,
                        column_attributes,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            ParityCore::Coverage {
                project_dir,
                thresholds,
                thresholds_json,
                jobs,
                verdicts,
                sample,
                sample_seed,
                compiled,
                common,
            } => {
                check_single_stdin(
                    usize::from(is_stdin(&thresholds)) + usize::from(is_stdin(&verdicts)),
                )?;
                let evidence = CoverageEvidence {
                    jobs,
                    verdicts: resolve_json_input(verdicts, None, "verdicts JSON")?,
                    sample: sample.map(|size| ImpactSampleArgs {
                        size,
                        seed: sample_seed,
                    }),
                };
                let thresholds =
                    resolve_json_input(thresholds, thresholds_json, "thresholds JSON")?;
                (
                    ParityCoreRequest::Coverage {
                        project_dir,
                        compiled: compiled.compiled,
                        thresholds,
                        evidence,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            ParityCore::WarehouseLineage {
                jobs,
                procedures,
                project,
                columns,
                root,
                target,
                rows,
                window_start,
                window_end,
                format,
                chains,
                compact,
                detail_job_ids,
                columns_out,
                tables_out,
                compiled,
                common,
            } => (
                ParityCoreRequest::WarehouseLineage {
                    jobs,
                    project,
                    compiled: compiled.compiled,
                    columns,
                    roots: root,
                    targets: target,
                    rows,
                    window_start,
                    window_end,
                    schema: common.schema,
                    output: WarehouseOutputOptions {
                        format,
                        chains,
                        compact,
                        detail_job_ids,
                    },
                    procedures,
                    files: WarehouseFiles {
                        columns: columns_out,
                        tables: tables_out,
                    },
                },
                common.pretty,
            ),
        };
        let request = Request::ParityCore(req);
        Ok((
            match render {
                Some(render) => render.apply(request),
                None => request,
            },
            pretty,
        ))
    }
}
