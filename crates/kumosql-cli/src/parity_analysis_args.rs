//! Argument parsing for the offline `kumosql-analysis` and `kumosql-refactor` commands.

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{read_parity_text, CliError, ErrorKind, FloatArg, IncrementalFacts, Request};

use super::shared_args::{
    ColumnGraphArg, CompiledArg, CongruenceArgs, EditAdmitArgs, EditTieArgs, FoldAdmitArgs,
    OptionalProjectGraphArg, PatchGraphArg, PlanAdmissionArgs, ProjectGraphArg,
    RefactorAdmissionArgs, ReuseAdmitArgs, SearchArgs, SnapshotGraphArgs,
};
use super::table_place_args::TablePlaceArgs;
use super::{Common, SqlOutput};

/// What `metric-diff` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MetricDiffFormat {
    Json,
    Markdown,
}

/// The value of `reduce --keep-assertions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum KeepAssertionsMode {
    /// The default: an assertion goes only when it checks nothing a kept action reads.
    Guarding,
    /// Never drop any assertion.
    Strict,
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

fn read_stdin(role: &str) -> Result<String, CliError> {
    read_parity_text(std::io::stdin().lock(), role)
}

fn read_sql_file(path: &std::path::Path, flag: &str, role: &str) -> Result<String, CliError> {
    let meta = std::fs::metadata(path)
        .map_err(|_| CliError::new(ErrorKind::BadInput, format!("could not read {flag}")))?;
    if !meta.is_file() {
        return Err(CliError::new(
            ErrorKind::BadInput,
            format!("{flag} must name a regular file"),
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|_| CliError::new(ErrorKind::BadInput, format!("could not open {flag}")))?;
    read_parity_text(file, role)
}

/// The JSON object given to `flag`; empty when the flag is absent.
fn parse_json_map<V>(
    raw: Option<String>,
    flag: &str,
    parse: impl FnOnce(&str) -> serde_json::Result<BTreeMap<String, V>>,
) -> Result<BTreeMap<String, V>, CliError> {
    let Some(text) = raw else {
        return Ok(BTreeMap::new());
    };
    parse(&text).map_err(|_| bad_args(format!("{flag} must be a valid JSON object")))
}

/// `AXIS=N` pairs of `--score-weight`.
fn parse_weights(items: &[String]) -> Result<BTreeMap<String, FloatArg>, CliError> {
    let mut out = BTreeMap::new();
    for item in items {
        let bad = || {
            CliError::new(
                ErrorKind::BadArguments,
                format!("--score-weight takes AXIS=N (a number not below 0), not '{item}'"),
            )
        };
        let (axis, value) = item.split_once('=').ok_or_else(bad)?;
        let value: f64 = value.trim().parse().map_err(|_| bad())?;
        if !value.is_finite() || value < 0.0 {
            return Err(bad());
        }
        out.insert(axis.trim().to_string(), FloatArg::from_f64(value)?);
    }
    Ok(out)
}

fn parse_float(value: Option<f64>) -> Result<Option<FloatArg>, CliError> {
    value.map(FloatArg::from_f64).transpose()
}

/// The flags `verify`, `apply-plan` and `plan-refactor` share. Their `--keep`, `--stand-ins` and
/// `--repo` differ in meaning, so each command declares its own.
#[derive(Debug, Args)]
pub struct StackFlags {
    /// A keep-set saved from an earlier reduce run, used as given.
    #[arg(long, value_name = "FILE")]
    keep_file: Option<PathBuf>,
    /// A usage export; every table it names is a kept output and is never dropped (repeatable,
    /// also the `usage` config key).
    #[arg(long, value_name = "FILE")]
    usage: Vec<PathBuf>,
    /// Schema name glob whose actions stay (repeatable, also config `protected.schemas`).
    #[arg(long = "protect-schema", value_name = "GLOB")]
    protect_schemas: Vec<String>,
    /// Table or action name glob that stays (repeatable, also config `protected.names`).
    #[arg(long = "protect-name", value_name = "GLOB")]
    protect_names: Vec<String>,
    /// Assertions: `--keep-assertions strict` never drops any assertion (`verify` also requires
    /// every assertion of the base). The bare flag means the default.
    #[arg(long, value_name = "MODE", num_args = 0..=1, default_missing_value = "guarding")]
    keep_assertions: Option<KeepAssertionsMode>,
    /// Optional per-proof timeout in seconds.
    #[arg(long)]
    timeout_seconds: Option<f64>,
    /// Logical table names (repeatable): files or folders of semantic source documents with
    /// `source` and `table`, or mappings of name to table. A contract's stand_in or canonical
    /// written as such a name resolves to that table. Default: `semantic.logical_tables` of
    /// kumosql.yaml.
    #[arg(long = "logical-tables", value_name = "PATH")]
    logical_tables: Vec<PathBuf>,
    /// Remember proofs in this folder across runs (created if missing). Without it nothing is
    /// cached.
    #[arg(long, value_name = "DIR")]
    proof_cache: Option<PathBuf>,
    #[command(flatten)]
    admit: EditAdmitArgs,
    #[command(flatten)]
    congruence: CongruenceArgs,
    #[command(flatten)]
    ties: EditTieArgs,
}

/// How the rewrite searches of `apply-plan` and `plan-refactor` run, as for `reduce`.
#[derive(Debug, Default, Args)]
pub struct StackSearchFlags {
    /// Limit each rewrite search to this many units of prover work. Unlike --max-seconds it does
    /// not depend on the machine: equal inputs and an equal budget give equal output.
    #[arg(long, value_name = "UNITS")]
    work_budget: Option<u64>,
    /// The most bytes of SQL one table may reach in a rewrite search (1 to 67108864; default
    /// 200000, also the `max_sql_bytes` config key).
    #[arg(long, value_name = "BYTES")]
    max_sql_bytes: Option<usize>,
    /// Let a reduce step edit files whose header marks them as generated from a spec.
    #[arg(long)]
    include_generated: bool,
    /// Let a reduce step fold away a table with inline `assertions` by moving its checks, as
    /// `reduce --migrate-assertions` does.
    #[arg(long)]
    migrate_assertions: bool,
}

impl StackFlags {
    /// The arguments of one of the three requests. `admission` makes the policy from whether
    /// `--admit` authorizes declared facts. Every field of the API structs is listed: a new one
    /// does not compile until this decides what these commands give.
    #[allow(clippy::too_many_arguments)]
    fn stack_args(
        self,
        keep: Vec<String>,
        stand_ins: Vec<PathBuf>,
        repo: Option<PathBuf>,
        compiled: Option<PathBuf>,
        head_compiled: Option<PathBuf>,
        admission: impl FnOnce(bool) -> kumosql_cli::RefactorAdmission,
        search: StackSearchFlags,
    ) -> Result<kumosql_cli::StackArgs, CliError> {
        let StackSearchFlags {
            work_budget,
            max_sql_bytes,
            include_generated,
            migrate_assertions,
        } = search;
        let Self {
            keep_file,
            usage,
            protect_schemas,
            protect_names,
            keep_assertions,
            timeout_seconds,
            logical_tables,
            proof_cache,
            admit,
            congruence,
            ties,
        } = self;
        let admit = admit.categories()?;
        Ok(kumosql_cli::StackArgs {
            keep,
            repo,
            compiled,
            head_compiled,
            keep_args: kumosql_cli::ReduceKeepArgs {
                usage,
                keep_file,
                allow_delete: Vec::new(),
                protect_schemas,
                protect_names,
                strict_assertions: keep_assertions == Some(KeepAssertionsMode::Strict),
                migrate_assertions,
                preview: false,
                exclude_moves: Vec::new(),
                pin: Vec::new(),
                score_weights: BTreeMap::new(),
                max_axis_worsening: None,
                allow_worsening: false,
                cost: Default::default(),
                admit,
                same_tie_breaking: ties.same_tie_breaking,
                congruence: congruence.options(),
                stand_ins: Vec::new(),
                logical_tables: Vec::new(),
            },
            timeout_seconds: parse_float(timeout_seconds)?,
            stand_ins,
            logical_tables,
            admission: admission(admit.data),
            limits: kumosql_cli::StackLimits {
                work_budget,
                max_sql_bytes,
                include_generated,
                proof_cache,
            },
        })
    }
}

/// Which models `overlap` and `rollups` compare the target with, and what is known about table
/// roles.
#[derive(Debug, Default, Args)]
pub struct ScopeArgs {
    /// Compare only with models whose key or name matches this glob (repeatable; `*` and `?`).
    #[arg(long = "select", value_name = "GLOB")]
    select: Vec<String>,
    /// Compare only with models that have this tag (repeatable).
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Compare only with models whose file is in this project folder (repeatable).
    #[arg(long = "folder", value_name = "DIR")]
    folders: Vec<String>,
    /// Declared table role as TABLE=dimension|fact|bridge (repeatable).
    #[arg(long = "role", value_name = "SPEC")]
    roles: Vec<String>,
    /// A JSON file of table sizes, as `advisor --sizes` reads it. Row counts help tell a
    /// dimension from a fact table.
    #[arg(long, value_name = "FILE")]
    sizes: Option<PathBuf>,
}

impl ScopeArgs {
    fn scope(self) -> kumosql_api::CandidateScope {
        let Self {
            select,
            tags,
            folders,
            roles,
            sizes,
        } = self;
        kumosql_api::CandidateScope {
            select,
            tags,
            folders,
            roles,
            sizes,
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub enum ParityAnalysis {
    /// Profile every model in a Dataform project or a single SQL query with roles and source grains.
    TableProfile {
        /// Dataform project folder (omit when using --sql).
        #[arg(
            value_name = "PROJECT_DIR",
            required_unless_present = "sql",
            conflicts_with = "sql"
        )]
        project_dir: Option<PathBuf>,
        /// Single SQL or SQLX query text, or - for stdin.
        #[arg(long, value_name = "SQL")]
        sql: Option<String>,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// Declared table role as TABLE=dimension|fact|bridge (repeatable).
        #[arg(long = "role", value_name = "SPEC")]
        role_declared: Vec<String>,
        /// A JSON file of table sizes, as `advisor --sizes` reads it. Row counts help tell a
        /// dimension from a fact table.
        #[arg(long, value_name = "FILE")]
        sizes: Option<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Find exact canonical duplicates and near-duplicate clusters across a Dataform project.
    Duplicates {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Minimum AST node count for a candidate SELECT.
        #[arg(long, default_value_t = 12)]
        min_nodes: usize,
        /// Minimum Jaccard similarity for near-duplicate clustering (0 to 1).
        #[arg(long, default_value_t = 0.7)]
        threshold: f64,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Check overlap between a model or SQL query and models in a Dataform project.
    Overlap {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Target model name inside the project.
        #[arg(long, conflicts_with = "sql", required_unless_present = "sql")]
        model: Option<String>,
        /// Target SQL query text, or - for stdin.
        #[arg(long, value_name = "SQL")]
        sql: Option<String>,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// Smallest share (0 to 1) of the target's columns with known lineage needed to compare a table; below it the table is skipped (default 0.5).
        #[arg(long = "min-coverage", value_name = "RATIO")]
        min_coverage: Option<f64>,
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Find finer-grain source tables and derivability for a target model or SQL query.
    Rollups {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Target model name inside the project.
        #[arg(long, conflicts_with = "sql", required_unless_present = "sql")]
        model: Option<String>,
        /// Target SQL query text, or - for stdin.
        #[arg(long, value_name = "SQL")]
        sql: Option<String>,
        /// Finer-to-coarser grain mapping as CHILD=PARENT (repeatable), each a column with the full
        /// name of its table: col:project.dataset.table.column. Add `,fixed` when a child never changes its parent and
        /// `,complete` when every child has one; without them the result names both as conditions.
        #[arg(long = "mapping", value_name = "CHILD=PARENT[,fixed][,complete]")]
        mappings: Vec<String>,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// Smallest share (0 to 1) of the target's non-key columns with known lineage needed to compare a table; below it the table is skipped (default 0, any known column).
        #[arg(long = "min-coverage", value_name = "RATIO")]
        min_coverage: Option<f64>,
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Attempt an unconditionally proven rewrite of a query over an existing model.
    ModelReuse {
        /// Query SQL (or - for stdin). Omit when using --query-file.
        #[arg(value_name = "QUERY")]
        query: Option<String>,
        /// Existing model SQL (or - for stdin). Omit when using --model-file.
        #[arg(value_name = "MODEL")]
        model: Option<String>,
        /// Read query SQL from a local UTF-8 file instead of a positional argument.
        #[arg(long = "query-file", value_name = "PATH")]
        query_file: Option<PathBuf>,
        /// Read existing model SQL from a local UTF-8 file instead of a positional argument.
        #[arg(long = "model-file", value_name = "PATH")]
        model_file: Option<PathBuf>,
        /// Name the rewritten query reads the model by.
        #[arg(long, default_value = "mv0")]
        model_name: String,
        /// Only accept an identity rewrite returning the model's columns unchanged.
        #[arg(long)]
        identity: bool,
        /// JSON object mapping table names to lists of unique column sets.
        #[arg(long)]
        unique_keys: Option<String>,
        /// JSON object mapping table names to lists of NOT NULL column names.
        #[arg(long)]
        not_null: Option<String>,
        #[command(flatten)]
        admit: ReuseAdmitArgs,
        #[command(flatten)]
        admission: RefactorAdmissionArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Mine shared join shapes across a Dataform project or a JSON SQL workload.
    ViewCandidates {
        /// Dataform project folder (omit when using --workload).
        #[arg(
            value_name = "PROJECT_DIR",
            required_unless_present = "workload",
            conflicts_with = "workload"
        )]
        project_dir: Option<PathBuf>,
        /// Workload JSON file ({name: sql} or [sql, ...]), or - for stdin.
        #[arg(long, value_name = "FILE")]
        workload: Option<PathBuf>,
        /// Minimum number of queries sharing a join shape.
        #[arg(long, default_value_t = 2)]
        min_support: usize,
        /// Maximum tables per candidate join shape (2 to 4).
        #[arg(long, default_value_t = 4)]
        max_tables: usize,
        /// Optional greedy view selection budget.
        #[arg(long)]
        budget: Option<usize>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Generate read-only keyed FULL OUTER JOIN reconciliation SQL (never runs). `reconcile --results`
    /// reads what the warehouse returned for it.
    ReconcileSql {
        /// Left table name or SELECT/WITH query (or - for stdin).
        #[arg(long, value_name = "LEFT")]
        left: String,
        /// Right table name or SELECT/WITH query (or - for stdin).
        #[arg(long, value_name = "RIGHT")]
        right: String,
        /// Key column or left_col=right_col (repeatable or comma-separated).
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        /// Column names to ignore (repeatable or comma-separated).
        #[arg(long = "ignore")]
        ignore: Vec<String>,
        /// Include sample rows in the generated reconciliation SQL.
        #[arg(long)]
        include_samples: bool,
        /// Maximum sample rows per mismatch category.
        #[arg(long, default_value_t = 5, requires = "include_samples")]
        sample_limit: usize,
        /// Emit standalone reconciliation SQL.
        #[arg(long)]
        standalone: bool,
        /// Default absolute tolerance for floating-point comparisons.
        #[arg(long, default_value_t = 1e-12)]
        float_tolerance: f64,
        /// Default relative tolerance for floating-point comparisons.
        #[arg(long, default_value_t = 1e-9)]
        float_relative: f64,
        /// Per-column tolerance spec, e.g. "amount=0.01,rate=0:1e-6".
        #[arg(long)]
        tolerance: Option<String>,
        /// Read every base table of both sides FOR SYSTEM_TIME AS OF one timestamp: a timestamp,
        /// auto (CURRENT_TIMESTAMP(), one value per statement) or @as_of (a query parameter you
        /// bind).
        #[arg(long, value_name = "TIMESTAMP|auto|@as_of")]
        as_of: Option<String>,
        /// A YAML or JSON file of accepted differences (default: `known_differences` of
        /// kumosql.yaml). Rows its entries account for count as explained; an entry with an
        /// expected size gets a check column in the SQL.
        #[arg(long, value_name = "FILE")]
        known_differences: Option<PathBuf>,
        /// The name of the old model (default: the left table), which entries with `models` are
        /// matched against.
        #[arg(long, value_name = "NAME")]
        old_model: Option<String>,
        /// The name of the new model (default: the right table).
        #[arg(long, value_name = "NAME")]
        new_model: Option<String>,
        /// Which left column is which right column: a .json, .yml or .yaml crosswalk file, or
        /// `saved` for the entries of `kumosql equivalence`.
        #[arg(long, value_name = "FILE|saved")]
        map: Option<String>,
        /// The folder --map saved reads (default: the KumoSQL data folder).
        #[arg(long, value_name = "DIR", requires = "map")]
        data_dir: Option<PathBuf>,
        /// A .yml, .yaml or .json file of known-difference rules (name, predicate over l and r,
        /// verified_at). The first rule that holds explains a row.
        #[arg(long, value_name = "FILE")]
        rules: Option<PathBuf>,
        #[command(flatten)]
        common: Common,
    },
    /// Generate read-only before/after output comparison fingerprint SQL (never runs).
    FingerprintSql {
        /// Dataform project folder for multi-table comparison.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Before table name (single-pair mode).
        #[arg(long)]
        before: Option<String>,
        /// After table name (single-pair mode).
        #[arg(long)]
        after: Option<String>,
        /// The dataset that holds every table before the change (with --project). Without it each
        /// table is in the dataset of its model.
        #[arg(long)]
        before_dataset: Option<String>,
        /// The dataset that holds every table after the change (with --project).
        #[arg(long)]
        after_dataset: Option<String>,
        #[command(flatten)]
        places: TablePlaceArgs,
        /// The edited project, when the change adds, removes or moves models or columns: a folder
        /// or a git revision (committed files only). --project is then the state before it, and
        /// may be a revision too.
        #[arg(long, value_name = "FOLDER_OR_REV", requires = "project")]
        after_project: Option<PathBuf>,
        /// Also write one query that covers every table of --project (`one_query`), to run and
        /// save once.
        #[arg(long, requires = "project")]
        one_query: bool,
        /// Explicit column names (repeatable; not with --project).
        #[arg(long = "column")]
        columns: Vec<String>,
        /// Optional model label for single-pair mode.
        #[arg(long)]
        label: Option<String>,
        /// Predicate that limits both sides, such as a partition filter. With --project it applies
        /// to every compared model.
        #[arg(long = "where")]
        where_clause: Option<String>,
        /// JSON object mapping column name to normalization template with `{col}`.
        #[arg(long)]
        normalize: Option<String>,
        /// Key columns for keyed row diff SQL (repeatable). With --project a model without them
        /// gets the diagnostic `key_not_in_columns` and no `diff_sql`.
        #[arg(long = "key")]
        keys: Vec<String>,
        /// Row limit for optional diff SQL.
        #[arg(long)]
        limit: Option<usize>,
        /// Compare only this model of --project (repeatable).
        #[arg(long = "model", value_name = "MODEL", requires = "project")]
        models: Vec<String>,
        /// The predicate of one model of --project, in place of --where (repeatable).
        #[arg(long, value_name = "MODEL=PREDICATE", requires = "project")]
        model_where: Vec<String>,
        /// Leave this column out of every checksum, e.g. a load time (repeatable). Without
        /// --project it needs --schema or --column.
        #[arg(long = "ignore-column", value_name = "COLUMN")]
        ignore_columns: Vec<String>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        #[command(flatten)]
        common: Common,
    },
    /// Generate read-only key uniqueness and optional join fanout check SQL (never runs). `key-check
    /// --results` reads what the warehouse returned for it.
    KeyCheckSql {
        /// Table name or SELECT/WITH query (or - for stdin).
        #[arg(value_name = "TABLE")]
        table: String,
        /// Key column names (repeatable or comma-separated).
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        /// Optional join target table name or SELECT/WITH query.
        #[arg(long)]
        join: Option<String>,
        /// Key mapping to the join target as left=right (repeatable).
        #[arg(long = "on")]
        on: Vec<String>,
        /// Optional unmatched-row breakdown for standalone join_sql (left:COL or right:COL).
        #[arg(long)]
        split: Option<String>,
        /// Include repeating key samples in generated SQL.
        #[arg(long)]
        include_samples: bool,
        /// Maximum repeating groups or split rows to list.
        #[arg(long, default_value_t = 5)]
        top: usize,
        #[command(flatten)]
        common: Common,
    },
    /// Plan join order offline from a query, and a statistics file or the data files of its tables.
    JoinOrder {
        /// SQL query text (or - for stdin).
        #[arg(value_name = "SQL")]
        sql: String,
        /// Path to JSON or gzip-JSON statistics file (or - for stdin), as --save-stats writes it.
        #[arg(
            long,
            value_name = "FILE",
            required_unless_present = "tables",
            conflicts_with = "tables"
        )]
        stats: Option<PathBuf>,
        /// Collect the statistics from a data file (.csv, .tsv, .json, .jsonl): NAME is the table
        /// as the query names it. Give one for each table; repeatable.
        #[arg(long = "table", value_name = "NAME=FILE")]
        tables: Vec<String>,
        /// Write the collected statistics to FILE, for --stats of a later run. The file holds
        /// rows of the tables.
        #[arg(long, value_name = "FILE", requires = "tables")]
        save_stats: Option<PathBuf>,
        /// Rows to keep of each table (default 100000); a larger table is sampled.
        #[arg(long, value_name = "N", requires = "tables")]
        sample_rows: Option<usize>,
        /// Seed of the sample (default 42).
        #[arg(long, value_name = "N", requires = "tables")]
        seed: Option<u64>,
        /// Cost model (`cout` or `hash`).
        #[arg(long, default_value = "cout")]
        model: String,
        /// Force greedy ordering instead of DPccp.
        #[arg(long)]
        greedy: bool,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Analyze incremental models in a Dataform project or a single SQLX model offline.
    Incremental {
        /// Dataform project folder (omit when using --sqlx).
        #[arg(
            value_name = "PROJECT_DIR",
            required_unless_present = "sqlx",
            conflicts_with = "sqlx"
        )]
        project_dir: Option<PathBuf>,
        /// Single incremental SQLX model text, or - for stdin.
        #[arg(long, value_name = "SQLX")]
        sqlx: Option<String>,
        /// Number of random counterexample search seeds.
        #[arg(long, default_value_t = 20)]
        seeds: u64,
        /// Number of batches per random sequence.
        #[arg(long, default_value_t = 4)]
        batches: usize,
        /// Base seed for deterministic simulation.
        #[arg(long, default_value_t = 0)]
        seed: u64,
        /// Change kinds for single-model SQLX mode (repeatable).
        #[arg(long = "change-kind")]
        change_kinds: Vec<String>,
        /// Only this source table changes between runs (repeatable; default: every source). A
        /// dimension that never changes can make an append over a join safe.
        #[arg(long = "changing-table", value_name = "TABLE")]
        changing_tables: Vec<String>,
        /// Assume that these columns identify a row of the source TABLE (repeatable). Without it,
        /// a column named id is taken as the key.
        #[arg(long, value_name = "TABLE=COL[,COL]")]
        assume_grain: Vec<String>,
        /// The event-time column of the source TABLE (repeatable). Without it, a TIMESTAMP named
        /// ts or *_at is taken.
        #[arg(long = "event-time", value_name = "TABLE=COL")]
        event_times: Vec<String>,
        /// An output column that may differ from a full refresh, such as a load time (repeatable
        /// or comma-separated).
        #[arg(long = "ignore-column", value_name = "COLUMN")]
        ignore_columns: Vec<String>,
        /// Stop the search for a counterexample after this many seconds, for each model and kind of
        /// change (above 0, at most 3600; default 30). A search cut short is `timeout`.
        #[arg(long, visible_alias = "timeout", value_name = "SECONDS")]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Produce a conservative CI check conclusion comparing two local Dataform snapshots.
    CiCheck {
        /// The base: a Dataform project folder or a git revision (`origin/main`, a tag, a commit
        /// id; `git:<name>` forces a revision).
        #[arg(value_name = "BASE")]
        base: PathBuf,
        /// The head: a folder or a git revision, as the base.
        #[arg(value_name = "HEAD")]
        head: PathBuf,
        /// Fail (conclusion: failure) when any changed model is unproven.
        #[arg(long)]
        fail_on_unproven: bool,
        /// A folder inside the git repository that revisions are read from (default: the folder
        /// side, else the current folder). Only committed files are read; nothing is written.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        #[command(flatten)]
        cost: crate::cost_args::CostArgs,
        #[command(flatten)]
        costs: crate::cost_args::SuppliedCosts,
        /// Also compare each added or modified model with the other tables of HEAD, and with the
        /// tables HEAD removes, that may already compute the same thing. The comment lists them.
        /// At most 25 models.
        #[arg(long)]
        overlaps: bool,
        /// A usage export naming readers outside the project (repeatable, also the `usage` config
        /// key), as `change-report --usage`: the comment lists the ones each change reaches.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        #[command(flatten)]
        graphs: SnapshotGraphArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Dry-run consolidation proposal folding tables into a target (never writes files).
    Consolidate {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Table to fold into the target (repeatable).
        #[arg(long = "table", required = true)]
        tables: Vec<String>,
        /// Target table to fold into.
        #[arg(long)]
        target: String,
        /// Accept proofs assuming LIMIT picks stable rows.
        #[arg(long)]
        stable_selection: bool,
        /// Allow folding files whose header marks them as generated from a spec. Without it such
        /// a table is refused.
        #[arg(long)]
        include_generated: bool,
        /// Optional per-proof timeout in seconds.
        #[arg(long)]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        admit: FoldAdmitArgs,
        #[command(flatten)]
        ties: EditTieArgs,
        #[command(flatten)]
        admission: RefactorAdmissionArgs,
        /// Settle the inline `assertions` (uniqueKey, nonNull, rowConditions) of each folded
        /// table as `reduce --migrate-assertions` does: subsumed by the target, moved into its
        /// config, or into a proposed standalone `type: "assertion"` file over the folded table's
        /// own query (`assertion_files`); and rewrite each standalone assertion that reads a
        /// folded table. Every move is proved; nothing is written. Without it the checks are
        /// listed in `dropped_assertions`.
        #[arg(long)]
        migrate_assertions: bool,
        /// A usage export (as `reduce --usage` reads it; repeatable, also the `usage` config
        /// key). A folded table it names is read outside the project, so the fold is refused
        /// unless `--allow-delete` names it.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        /// Fold this table away although a usage export names it (repeatable).
        #[arg(long, value_name = "ACTION")]
        allow_delete: Vec<String>,
        #[command(flatten)]
        common: Common,
    },
    /// Prove that two models of a project return the same rows, through the models upstream of
    /// them, or show source rows on which they differ.
    ///
    /// Upstream models that are proved equal stand for each other (`lemmas`), then the two models
    /// are compared; when that is not enough, the models upstream are pasted in as subqueries.
    /// Columns are compared by position. `status` says what was found and `admission` whether one
    /// model may replace the other under the flags given. Nothing is run or written.
    #[command(name = "prove-models")]
    ProveModels {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// The first model: its full name, or the last parts of it that name one model.
        #[arg(value_name = "LEFT")]
        left: String,
        /// The second model.
        #[arg(value_name = "RIGHT")]
        right: String,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        admit: FoldAdmitArgs,
        #[command(flatten)]
        ties: EditTieArgs,
        /// Accept proofs assuming LIMIT picks stable rows.
        #[arg(long)]
        stable_selection: bool,
        #[command(flatten)]
        congruence: CongruenceArgs,
        #[command(flatten)]
        admission: RefactorAdmissionArgs,
        /// Let the proof assume the tables that `kumosql equivalence add --whole` saved as equal,
        /// when it finds no admitted proof without them. The ones used are listed in
        /// `equivalences`; only --admit data admits such a proof.
        #[arg(long)]
        equivalences: bool,
        /// With --equivalences: the folder of the saved crosswalk (default: the KumoSQL data
        /// folder).
        #[arg(long, value_name = "DIR", requires = "equivalences")]
        data_dir: Option<PathBuf>,
        /// When nothing is proved, also list the facts under which the two would be equal
        /// (`conditions`, with check SQL). Costs more proofs.
        #[arg(long)]
        conditions: bool,
        #[command(flatten)]
        search: SearchArgs,
        /// Optional per-proof timeout in seconds.
        #[arg(long)]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        common: Common,
    },
    /// Dry-run repeated-CTE detection and shared-model extraction proposals (never writes files).
    SharedModels {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Optional repeated-CTE group id to build a dry-run extraction patch for.
        #[arg(long)]
        group_id: Option<String>,
        /// Optional name for the extracted shared model.
        #[arg(long)]
        name: Option<String>,
        /// Optional kind for the extracted shared model (`view` or `table`).
        #[arg(long)]
        kind: Option<String>,
        /// Minimum AST node count for repeated CTE detection.
        #[arg(long, default_value_t = 12)]
        min_nodes: usize,
        /// A YAML convention file the new model must follow: name prefix and pattern, required
        /// tags, description and schema rules (default: `conventions` of `kumosql.yaml`).
        #[arg(long, value_name = "FILE")]
        conventions: Option<PathBuf>,
        /// Place every group in a tier: proved, conditional (ranked after the proved ones, each
        /// with the unlockers that would settle it), unknown or refuted. Checks the patch of each
        /// extractable group, so it costs a proof per group (the first 25).
        #[arg(long)]
        tiers: bool,
        /// Also propose a shared superset model for each near-duplicate cluster (an extra
        /// column, an extra filter, a different constant), every thin caller proved equal to its
        /// variant (`near_duplicate_groups`). Costs a proof per variant.
        #[arg(long)]
        near_duplicates: bool,
        #[command(flatten)]
        admit: EditAdmitArgs,
        /// Least similarity (0 to 1) of a near duplicate to the variant its cluster is built on
        /// (default 0.7).
        #[arg(long, value_name = "RATIO", requires = "near_duplicates")]
        similarity: Option<f64>,
        /// For each near duplicate that is not proven, also list the facts it would hold under
        /// (`conditions`, with check SQL) and what would settle it (`unlockers`). No status
        /// changes. Costs more proofs.
        #[arg(long, requires = "near_duplicates")]
        conditions: bool,
        #[command(flatten)]
        schedules: crate::dataform_args::WorkflowFlags,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Dry-run table minimization over a JSON map of {name: sql} (never writes files).
    Minimize {
        /// JSON file mapping table names to SQL strings, or - for stdin.
        #[arg(value_name = "TABLES_JSON")]
        tables: PathBuf,
        /// Protected table names (repeatable).
        #[arg(long = "protect", required = true)]
        protect: Vec<String>,
        /// Factor repeated queries into shared tables.
        #[arg(long)]
        factor: bool,
        /// Require strictly lower score for every accepted step.
        #[arg(long)]
        lower_score_only: bool,
        /// Optional wall-clock search budget in seconds.
        #[arg(long)]
        max_seconds: Option<f64>,
        /// Optional maximum number of search steps.
        #[arg(long)]
        max_steps: Option<usize>,
        /// Optional per-proof timeout in seconds.
        #[arg(long)]
        timeout_seconds: Option<f64>,
        /// Limit the search to this many units of prover work. Unlike --max-seconds it does not
        /// depend on the machine: equal inputs and an equal budget give equal output.
        #[arg(long, value_name = "UNITS")]
        work_budget: Option<u64>,
        /// Continue the search from this state file when it exists, and write the state it ends
        /// in to it (a local file with the SQL the search reached; written only with this flag).
        #[arg(long, value_name = "STATE_FILE")]
        resume: Option<PathBuf>,
        /// Remember proofs in this folder across runs (created if missing). Without it nothing is
        /// cached.
        #[arg(long, value_name = "DIR")]
        proof_cache: Option<PathBuf>,
        /// The most bytes of SQL one table may reach in the search (1 to 67108864; default
        /// 200000, also the `max_sql_bytes` config key). A move that makes a table longer is
        /// rejected as `sql_too_large`; a larger value tries moves that first grow a query.
        #[arg(long, value_name = "BYTES")]
        max_sql_bytes: Option<usize>,
        #[command(flatten)]
        admit: EditAdmitArgs,
        #[command(flatten)]
        congruence: CongruenceArgs,
        /// Keep this table exactly as given (repeatable). Its SQL is not read, so list its
        /// columns as TABLE=col1,col2 if other tables select * from it.
        #[arg(long, value_name = "TABLE[=COLUMNS]")]
        pin: Vec<String>,
        /// Never prune these columns of a table, as TABLE=col1,col2 (repeatable).
        #[arg(long = "keep-column", value_name = "TABLE=COLUMNS")]
        keep_columns: Vec<String>,
        /// This table may go, but while it exists it must stay proved equal on the columns it
        /// keeps (repeatable).
        #[arg(long, value_name = "TABLE")]
        check: Vec<String>,
        /// Leave this move out of the search (repeatable): an id from `move_details` of an earlier
        /// run (`m-` and ten hex digits), or the exact text of the move.
        #[arg(long = "exclude-move", value_name = "ID")]
        exclude_moves: Vec<String>,
        /// Limit the search to this many prover checks (candidate moves checked).
        #[arg(long, value_name = "CHECKS")]
        max_attempts: Option<u64>,
        /// A table statistics export, as `reduce --stats` reads it (repeatable). The axes of each
        /// move then include `scan_bytes`, the estimated bytes the tables read.
        #[arg(long, value_name = "FILE")]
        stats: Vec<PathBuf>,
        /// A file mapping a table name or a query hash (`sql_hash`) to the bytes a dry run
        /// reported; it replaces the estimate from statistics.
        #[arg(long, value_name = "FILE")]
        dry_run_bytes: Option<PathBuf>,
        /// JSON file mapping the tables that the given ones read to their unique_keys and
        /// not_null columns, as for `prove --facts`. A step rests on one only with --admit data.
        #[arg(long, value_name = "FILE", conflicts_with = "facts_json")]
        facts: Option<PathBuf>,
        /// The facts of --facts as inline JSON.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        facts_json: Option<String>,
        /// Weight an axis of the moves (repeatable, `AXIS=N`): `complexity`, `duplication` or
        /// `depth`, default 1. With any weight the search takes a move only when the weighted
        /// change of the axes is below 0.
        #[arg(long = "score-weight", value_name = "AXIS=N")]
        score_weights: Vec<String>,
        /// Refuse a move that improves one axis while worsening another by more than N (weighted
        /// units).
        #[arg(long, value_name = "N")]
        max_axis_worsening: Option<f64>,
        /// Take moves --max-axis-worsening would refuse (they stay flagged).
        #[arg(long)]
        allow_worsening: bool,
        #[command(flatten)]
        ties: EditTieArgs,
        #[command(flatten)]
        compiled: ColumnGraphArg,
        #[command(flatten)]
        common: Common,
    },
    /// Dry-run project reduction proposal (never calls apply and never writes files).
    Reduce {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        compiled: PatchGraphArg,
        /// Output model to keep (repeatable). `auto` also keeps every action that no action
        /// reads (an assertion does not count as a reader). Give at least one keep root: this,
        /// `--keep-file`, `--usage` (or the `usage` config key), or `--protect-schema` /
        /// `--protect-name` (or the `protected` config key).
        #[arg(long = "keep")]
        keep: Vec<String>,
        /// A keep-set saved from an earlier run (its `keep_set` member, or the whole reduce
        /// document), used as given: `{"explicit": [...], "auto_roots": {"no_readers": [...],
        /// "usage_exports": [...], "protected": [...]}}`.
        #[arg(long, value_name = "FILE")]
        keep_file: Option<PathBuf>,
        /// A usage export (CSV or JSON as `untangle --usage` reads it, or a `kumosql assets`
        /// report; repeatable, also the `usage` config key). Every table it names stays: it is
        /// never deleted or folded away unless `--allow-delete` says so. Enough on its own: no
        /// `--keep` is needed.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        /// Delete this action although a usage export or protected pattern names it (repeatable).
        #[arg(long, value_name = "ACTION")]
        allow_delete: Vec<String>,
        /// Schema name glob whose actions stay (repeatable, also config `protected.schemas`).
        #[arg(long = "protect-schema", value_name = "GLOB")]
        protect_schemas: Vec<String>,
        /// Table or action name glob that stays (repeatable, also config `protected.names`).
        #[arg(long = "protect-name", value_name = "GLOB")]
        protect_names: Vec<String>,
        /// Plan only: list every deletion and fold with its reason and evidence; prove and patch
        /// nothing. Add --no-rewrite to skip the rewrite search and plan deletions only.
        #[arg(long)]
        preview: bool,
        /// Assertions: an assertion stays when it checks a table a kept action reads (directly or
        /// through actions the reduction folds), and the output lists what kept each and why each
        /// other one went. `--keep-assertions strict` never drops any assertion. The bare flag
        /// means the default.
        #[arg(long, value_name = "MODE", num_args = 0..=1, default_missing_value = "guarding")]
        keep_assertions: Option<KeepAssertionsMode>,
        /// Let an intermediate table with inline `assertions` (uniqueKey, nonNull, rowConditions)
        /// be folded away by moving its checks: into the config of a table that stays and is
        /// proved to return the same rows on the checked columns, or else into new standalone
        /// `type: "assertion"` files over the folded table's own query. Without it such a table
        /// goes only when a table that stays already states its checks; otherwise it stays.
        /// `migrated_assertions` lists where each check went. No effect with
        /// `--keep-assertions strict`.
        #[arg(long)]
        migrate_assertions: bool,
        /// Require every surviving table to remain proved equal.
        #[arg(long)]
        strict: bool,
        /// Only delete unneeded models; disable SQL rewrites.
        #[arg(long)]
        no_rewrite: bool,
        /// Disable factoring repeated queries into shared tables.
        #[arg(long)]
        no_factor: bool,
        /// Model type for new shared tables (`view` or `table`).
        #[arg(long, default_value = "view")]
        new_table_type: String,
        /// Optional wall-clock budget in seconds.
        #[arg(long)]
        max_seconds: Option<f64>,
        /// Optional per-proof timeout in seconds.
        #[arg(long)]
        timeout_seconds: Option<f64>,
        /// Limit the rewrite search to this many units of prover work. Unlike --max-seconds it
        /// does not depend on the machine: equal inputs and an equal budget give equal output.
        #[arg(long, value_name = "UNITS")]
        work_budget: Option<u64>,
        /// Limit the rewrite search to this many prover checks (candidate moves checked), counted
        /// over the whole search including a run it resumes. Whole checks make resuming exact: a
        /// run stopped at n checks and resumed with --max-attempts m equals one run with m.
        #[arg(long, value_name = "CHECKS")]
        max_attempts: Option<u64>,
        /// The most bytes of SQL one table may reach in the rewrite search and the final proof
        /// (1 to 67108864; default 200000, also the `max_sql_bytes` config key). A move that
        /// makes a table longer is rejected as `sql_too_large`; a larger value tries moves that
        /// first grow a query. The value in effect is reported as `max_sql_bytes`.
        #[arg(long, value_name = "BYTES")]
        max_sql_bytes: Option<usize>,
        /// Continue the search from this state file when it exists, and write the state it ends
        /// in to it (a local file with the SQL the search reached; written only with this flag).
        #[arg(long, value_name = "STATE_FILE")]
        resume: Option<PathBuf>,
        /// Remember proofs in this folder across runs (created if missing). Without it nothing is
        /// cached.
        #[arg(long, value_name = "DIR")]
        proof_cache: Option<PathBuf>,
        /// Allow edits to files whose header marks them as generated from a spec. Without it a
        /// generated file is never rewritten or deleted, and findings name its spec.
        #[arg(long)]
        include_generated: bool,
        /// Leave this move out of the rewrite search (repeatable): an id from a `move_details` entry
        /// of an earlier run (`m-` and ten hex digits), or the exact text of the move. The search
        /// goes on without it, and the result is proved as always.
        #[arg(long = "exclude-move", value_name = "ID")]
        exclude_moves: Vec<String>,
        /// Keep this action exactly as written, with everything it reads (repeatable; a name or
        /// path, as for --keep).
        #[arg(long, value_name = "ACTION")]
        pin: Vec<String>,
        /// Weight an axis of the moves (repeatable, `AXIS=N`; also the `score_weights` config key):
        /// `complexity`, `duplication` or `depth`, default 1. With any weight the search takes a
        /// move only when the weighted change of the axes is below 0, and moves are ranked with
        /// the weights.
        #[arg(long = "score-weight", value_name = "AXIS=N")]
        score_weights: Vec<String>,
        /// Refuse a move that improves one axis while worsening another by more than N (weighted
        /// units; also the `max_axis_worsening` config key). The refusal is reported and the
        /// patch is proved as always. Without it no move is refused for its axes.
        #[arg(long, value_name = "N")]
        max_axis_worsening: Option<f64>,
        /// Take moves --max-axis-worsening would refuse (they stay flagged).
        #[arg(long)]
        allow_worsening: bool,
        #[command(flatten)]
        admit: EditAdmitArgs,
        #[command(flatten)]
        congruence: CongruenceArgs,
        #[command(flatten)]
        ties: EditTieArgs,
        /// A kumosql/stand-in/v1 contract file (JSON or YAML) or a folder of them (repeatable;
        /// config `stand_ins` and the stand-in contracts among `semantic.contracts`). A reader of
        /// a contract's stand_in table that reads only its keys and column_map columns is
        /// rewritten onto its canonical table, so a stand-in nothing kept reads any more drops.
        /// The rewrite rests on the contract (a data assumption): only with --admit data;
        /// otherwise it is refused and stand_in_checks carries the contract's read-only check SQL.
        #[arg(long = "stand-ins", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        /// Logical table names for --stand-ins (repeatable): files or folders of semantic source
        /// documents with `source` and `table`, or mappings of name to table. Default:
        /// `semantic.logical_tables` of kumosql.yaml.
        #[arg(long = "logical-tables", value_name = "PATH")]
        logical_tables: Vec<PathBuf>,
        #[command(flatten)]
        cost: crate::cost_args::CostArgs,
        #[command(flatten)]
        admission: RefactorAdmissionArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Offline materialization, incremental-fit, and cost advisor over a Dataform project.
    Advisor {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Optional local job history export (JSON, JSONL, or CSV); repeatable. A job in two files
        /// counts once.
        #[arg(long, value_name = "FILE")]
        jobs: Vec<PathBuf>,
        #[command(flatten)]
        window: crate::cost_args::JobWindow,
        /// Optional table sizes JSON file.
        #[arg(long, value_name = "FILE")]
        sizes: Option<PathBuf>,
        /// Override daily refresh count.
        #[arg(long)]
        refresh_per_day: Option<f64>,
        /// Override observation window length in days.
        #[arg(long)]
        days: Option<f64>,
        /// Optional storage budget in bytes.
        #[arg(long)]
        budget_bytes: Option<f64>,
        /// Limit incremental-fit advice to the first N tables.
        #[arg(long)]
        limit: Option<usize>,
        /// Suggest a view as a table only when at least this many models read it (default 3).
        #[arg(long, value_name = "N")]
        min_readers: Option<usize>,
        /// List at most this many findings of each kind in `static_advice` (default 100). Its
        /// summary counts them all.
        #[arg(long, value_name = "N")]
        max_per_kind: Option<usize>,
        #[command(flatten)]
        pricing: crate::cost_args::PricingFlags,
        /// Money per GB (2^30 bytes) stored for a month.
        #[arg(long = "usd-per-gb-month", value_name = "N", value_parser = crate::cost_args::parse_price)]
        usd_per_gb_month: Option<f64>,
        #[command(flatten)]
        schedules: crate::dataform_args::WorkflowFlags,
        /// The share of a table's partitions with new or changed rows per run (0 to 1), for the
        /// cost of an incremental build (default: one day of a year).
        #[arg(long, value_name = "X")]
        changed_fraction: Option<f64>,
        /// How many partitions of a table one changed parent partition touches when the two are
        /// partitioned by different columns (default 2).
        #[arg(long, value_name = "X")]
        late_spread: Option<f64>,
        /// How many partitions hold the old and new rows of the changed keys, for a build by key
        /// (default 3).
        #[arg(long, value_name = "X")]
        key_span: Option<f64>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Describe what determines the value of an output column: its aggregate and measure, the
    /// condition inside it, ratio sides, scale, row scope, time window, grain, fan-out risks and
    /// NULL handling. Without --model every column of every model is described.
    MetricDefinition {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Model name or key (all models when omitted).
        #[arg(long)]
        model: Option<String>,
        /// Output column of --model (all its columns when omitted).
        #[arg(long, requires = "model")]
        column: Option<String>,
        /// Also describe the column in each branch of the UNION it comes from (`branches`).
        #[arg(long, requires = "column")]
        branches: bool,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Explain how two output columns differ as metrics: the aggregate, measure, row scope,
    /// ratio parts, scale, NULL handling, grain, time window and fan-out, each with its file and
    /// line on both sides. The result states whether the definitions differ; it does not prove
    /// the values are equal.
    MetricDiff {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Column A as MODEL.COLUMN.
        #[arg(long, value_name = "MODEL.COLUMN")]
        left: String,
        /// Column B as MODEL.COLUMN.
        #[arg(long, value_name = "MODEL.COLUMN")]
        right: String,
        /// `json` (default) prints the kumosql/metric-diff/v1 document; `markdown` a table.
        #[arg(long, value_enum, default_value_t = MetricDiffFormat::Json)]
        format: MetricDiffFormat,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// A source column that is never NULL, as PROJECT.SCHEMA.TABLE.COLUMN (repeatable). The
        /// comparison of row scopes may assume it.
        #[arg(long, value_name = "COLUMN")]
        not_null: Vec<String>,
        /// A source column that holds whole numbers, INT64 (repeatable; written as for
        /// --not-null).
        #[arg(long, value_name = "COLUMN")]
        integer: Vec<String>,
        /// A source column of an exact numeric type: INT64, NUMERIC or BIGNUMERIC (repeatable;
        /// written as for --not-null).
        #[arg(long, value_name = "COLUMN")]
        exact: Vec<String>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Find output columns that are probably trying to be the same metric, from their names,
    /// descriptions, metric definitions and readers. A candidate is not a claim that the values
    /// or the definitions are equal.
    MetricCandidates {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Only models whose key or name matches this glob (repeatable; `*` and `?`).
        #[arg(long = "select", value_name = "GLOB")]
        select: Vec<String>,
        /// Only models with this tag (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Only models whose file is in this project folder (repeatable).
        #[arg(long = "folder", value_name = "DIR")]
        folders: Vec<String>,
        /// Score from which two metrics are a candidate pair (0 to 1; default 0.4). Beats the
        /// config file's metrics.candidate_threshold.
        #[arg(long = "candidate-threshold", value_name = "SCORE")]
        candidate_threshold: Option<f64>,
        /// Score below which a pair is a weak link when a group is split (0 to 1; default 0.5).
        /// Beats the config file's metrics.split_threshold.
        #[arg(long = "split-threshold", value_name = "SCORE")]
        split_threshold: Option<f64>,
        /// An abbreviation as WORD=EXPANSION, added to the built-in list (repeatable). Replaces
        /// the config file's metrics.abbreviations.
        #[arg(long = "abbreviation", value_name = "WORD=EXPANSION")]
        abbreviations: Vec<String>,
        /// Also compare metrics that are columns of the same model.
        #[arg(long = "compare-within-model")]
        compare_within_model: bool,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// Also compare the calculated fields of Tableau workbooks (a .twb or .twbx file, or a
        /// folder of them; repeatable). Read from files only; nothing is contacted.
        #[arg(long = "assets", value_name = "PATH")]
        assets: Vec<PathBuf>,
        /// Also compare the measures of the .malloy files in this folder; repeatable.
        #[arg(long = "malloy", value_name = "DIR")]
        malloy: Vec<PathBuf>,
        /// A usage export naming readers outside the project (repeatable, also the `usage` config
        /// key). Metrics that the same reports read are more likely to be one metric.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Prove two output columns hold the same metric, or show source rows on which they differ
    /// and the SQL that sizes the gap. `equivalent` means proven under the listed facts;
    /// `unknown` is not "equal". The SQL is printed, never run.
    MetricProof {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Column A as MODEL.COLUMN.
        #[arg(long, value_name = "MODEL.COLUMN")]
        left: String,
        /// Column B as MODEL.COLUMN.
        #[arg(long, value_name = "MODEL.COLUMN")]
        right: String,
        /// How many keys the gap SQL lists (default 10).
        #[arg(long, value_name = "N")]
        top: Option<usize>,
        /// Values within this distance count as equal in the gap SQL: abs:VALUE, rel:VALUE or a
        /// bare number (absolute).
        #[arg(long, value_name = "abs:V|rel:V|V")]
        tolerance: Option<String>,
        /// Read both tables as of one timestamp (RFC 3339) in the gap SQL.
        #[arg(long, value_name = "TIMESTAMP")]
        snapshot: Option<String>,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// Optional per-proof timeout in seconds. A proof cut short is `unknown`.
        #[arg(long)]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        search: SearchArgs,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Compare the definitions of each table that more than one file defines: the kept file and the
    /// rule that picked it, a class (identical, equivalent or drifted) and, for drifted, a diff
    /// (never writes files).
    DuplicateDrift {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Optional per-proof timeout in seconds (default 30).
        #[arg(long)]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Compare a staged table of what jobs read (CSV or JSON lines) with the lineage of a project, in
    /// both directions: reads the project does not explain and project edges no job exercised in the
    /// window (reads only the files named; never writes files).
    JobLineageCompare {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// An export of the staged job-lineage table (CSV or JSON lines; repeat for several files).
        #[arg(long = "job-lineage", value_name = "FILE", required = true)]
        job_lineage: Vec<PathBuf>,
        /// Which export column holds a field, as field=COLUMN (repeatable). Fields: job_id, table,
        /// column, user, time, destination. Defaults: job_id, referenced_table, referenced_column,
        /// user_email, creation_time, destination_table.
        #[arg(long = "map", value_name = "FIELD=COLUMN")]
        mapping: Vec<String>,
        /// Only rows at or after this date or timestamp count.
        #[arg(long = "from", value_name = "TIME")]
        window_start: Option<String>,
        /// Only rows before this date or timestamp count.
        #[arg(long = "to", value_name = "TIME")]
        window_end: Option<String>,
        /// The most examples listed per section (default 10, at most 1000).
        #[arg(long)]
        examples: Option<usize>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Re-prove every kept output of an edited project against a base, with one verdict per output.
    /// Each side is a project folder or a git revision (read-only, committed files only). Reads the
    /// states you name and writes nothing.
    Verify {
        /// The original: a Dataform project folder or a git revision (`origin/main`, a tag, a commit
        /// id; `git:<name>` forces a revision).
        #[arg(long, value_name = "FOLDER_OR_REV")]
        base: PathBuf,
        /// The edited state to prove: a folder or a git revision, as --base.
        #[arg(long, value_name = "FOLDER_OR_REV")]
        head: PathBuf,
        /// Output model to keep (repeatable): the outputs proved. `auto` also keeps every action that
        /// no action reads. Give at least one keep root: this, `--keep-file`, `--usage` (or the
        /// `usage` config key), or `--protect-schema` / `--protect-name` (or the `protected`
        /// config key).
        #[arg(long = "keep")]
        keep: Vec<String>,
        /// A folder inside the git repository that revisions are read from (default: the folder
        /// side, else the current folder). Only committed files are read; nothing is written.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Compiled Dataform graph (dataform compile --json) of BASE.
        #[arg(long, visible_alias = "compiled", value_name = "FILE")]
        base_compiled: Option<PathBuf>,
        /// Compiled Dataform graph (dataform compile --json) of HEAD. With it, each side that has
        /// a graph is compared as its graph compiles it; a side without one keeps what its files
        /// leave unevaluated unknown.
        #[arg(long, value_name = "FILE")]
        head_compiled: Option<PathBuf>,
        /// A kumosql/stand-in/v1 contract file (JSON or YAML) or a folder of them (repeatable;
        /// config `stand_ins` and the stand-in contracts among `semantic.contracts`). A reader of
        /// a contract's stand_in table that reads only its keys and column_map columns is
        /// rewritten onto its canonical table, so a stand-in nothing kept reads any more drops.
        /// The rewrite rests on the contract (a data assumption): only with --admit data;
        /// otherwise it is refused and stand_in_checks carries the contract's read-only check SQL.
        #[arg(long = "stand-ins", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        #[command(flatten)]
        admission: RefactorAdmissionArgs,
        /// Optional wall-clock budget of the whole run, in seconds. An output whose proof it cuts
        /// short is not proved, and `timed_out` is true.
        #[arg(long)]
        max_seconds: Option<f64>,
        #[command(flatten)]
        flags: StackFlags,
        #[command(flatten)]
        common: Common,
    },
    /// Apply the steps of a plan (reduce, extract a shared model, replace a stand-in, edit) to a
    /// project in memory, then prove every kept output of the final state against the ORIGINAL
    /// project in one step. One final verdict per kept output; the verdicts of the steps are never
    /// combined. Writes nothing unless --write.
    ApplyPlan {
        /// The original: a Dataform project folder or a git revision.
        #[arg(value_name = "PROJECT")]
        project: PathBuf,
        /// The plan: a kumosql/plan/v1 JSON file (`kumosql schema apply-plan`, `$defs.plan`), or `-`
        /// for stdin.
        #[arg(long, value_name = "FILE")]
        plan: PathBuf,
        /// Output model to keep (repeatable), in addition to the plan's own `keep`.
        #[arg(long = "keep")]
        keep: Vec<String>,
        /// A folder inside the git repository that a revision is read from.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        #[command(flatten)]
        compiled: ProjectGraphArg,
        /// Optional wall-clock budget of the whole run, in seconds: one deadline for every step,
        /// every proof and the final proof. Steps it leaves no time for are skipped
        /// (`skipped_steps`, `budget_exhausted`), and `--write` then writes nothing.
        #[arg(long)]
        max_seconds: Option<f64>,
        /// Write the final state into the project folder, only when every kept output is proved
        /// against the original. Without it nothing is written.
        #[arg(long)]
        write: bool,
        /// A kumosql/stand-in/v1 contract file or folder that every replace_stand_in and reduce
        /// step reads (repeatable; default: `stand_ins` of kumosql.yaml, and the stand-in
        /// contracts among `semantic.contracts`). Applied only with --admit data; the final proof
        /// rests on the contracts the steps applied.
        #[arg(long = "stand-ins", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        #[command(flatten)]
        admission: RefactorAdmissionArgs,
        #[command(flatten)]
        search: StackSearchFlags,
        #[command(flatten)]
        flags: StackFlags,
        #[command(flatten)]
        common: Common,
    },
    /// Plan an architectural refactoring (dry run): replace stand-ins under their contracts
    /// (--stand-ins, with --admit data), move aggregate models onto shared cubes, extract repeated
    /// WITH tables into shared models, then drop every model no kept output or --usage table needs.
    /// A stage is kept only when the state it leaves still proves every kept output and usage
    /// reader against the ORIGINAL project. Prints the kumosql/plan/v1 plan (pipe `.plan` into
    /// `kumosql apply-plan --plan -`) with the final proof. Never writes.
    PlanRefactor {
        /// The original: a Dataform project folder or a git revision.
        #[arg(id = "project_dir", value_name = "PROJECT_DIR")]
        project: PathBuf,
        /// Output model to keep (repeatable). `auto` also keeps every action that no action reads.
        /// Give at least one keep root: this, `--keep-file`, `--usage` (or the `usage` config
        /// key), or `--protect-schema` / `--protect-name` (or the `protected` config key).
        #[arg(long = "keep")]
        keep: Vec<String>,
        /// A folder inside the git repository that a revision is read from.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        #[command(flatten)]
        compiled: ProjectGraphArg,
        /// Optional wall-clock budget of the whole run, in seconds: one deadline for every stage,
        /// every proof and the final run. Stages it leaves no time for are skipped and the plan is
        /// marked partial (`budget_exhausted`, `skipped_stages`).
        #[arg(long)]
        max_seconds: Option<f64>,
        /// A kumosql/stand-in/v1 contract file or folder (repeatable; default: `stand_ins` of
        /// kumosql.yaml). The plan's replace_stand_in step names these paths.
        #[arg(long = "stand-ins", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        /// A kumosql/cube-plan-request/v1 file for the cube stage (written into the plan).
        /// Default: the outputs are the project's aggregate models.
        #[arg(long = "cube-request", value_name = "FILE")]
        cube_request: Option<PathBuf>,
        /// A schema (dataset) glob selecting existing cubes. Repeatable (default:
        /// `existing_cubes.schemas` of kumosql.yaml).
        #[arg(long = "existing-schema", value_name = "GLOB")]
        existing_schema: Vec<String>,
        /// A model or table name glob selecting existing cubes. Repeatable.
        #[arg(long = "existing-name", value_name = "GLOB")]
        existing_name: Vec<String>,
        /// A tag selecting existing cubes. Repeatable.
        #[arg(long = "existing-tag", value_name = "TAG")]
        existing_tag: Vec<String>,
        /// A YAML convention file for the new cube models (default: `conventions` of kumosql.yaml).
        #[arg(long, value_name = "FILE")]
        conventions: Option<PathBuf>,
        /// When a tag runs, as TAG=HH:MM or TAG="M H * * *" (daily). Repeatable (default:
        /// `schedules` of kumosql.yaml).
        #[arg(long = "schedule", value_name = "TAG=WHEN")]
        schedule: Vec<String>,
        /// Also rank the read-only checks that would unlock more refactors of the original project,
        /// in the time the stages leave. Adds `suggested_tests` to the output; never runs a query,
        /// never writes a file, and never admits a recommendation into a proof.
        #[arg(long = "suggest-tests")]
        suggest_tests: bool,
        /// Most recommendations `plan-refactor --suggest-tests` shows (default 10, at most 200).
        #[arg(
            long = "suggest-tests-top",
            value_name = "N",
            requires = "suggest_tests"
        )]
        suggest_tests_top: Option<usize>,
        #[command(flatten)]
        admission: PlanAdmissionArgs,
        #[command(flatten)]
        search: StackSearchFlags,
        #[command(flatten)]
        flags: StackFlags,
        #[command(flatten)]
        common: Common,
    },
    /// Rank read-only BigQuery checks by how many refactors they would unlock. Prints SQL and
    /// draft contracts; never runs a query, never writes a file, and never admits a recommendation
    /// into a proof.
    SuggestTests {
        /// A Dataform project folder or a git revision.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// A folder inside the git repository that a revision is read from.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        #[command(flatten)]
        compiled: ProjectGraphArg,
        /// Consumer usage export: a check that unlocks models many consumers read ranks higher.
        /// Repeatable (default: `usage` of kumosql.yaml).
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        /// A kumosql/stand-in/v1 contract file or folder (repeatable; default: `stand_ins` of
        /// kumosql.yaml and stand-in contracts among `semantic.contracts`). Their pairs are not
        /// discovered again, and refused ones are ranked.
        #[arg(long = "stand-ins", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        /// A kumosql/suggest-tests-request/v1 JSON document. Flags override it.
        #[arg(long, value_name = "FILE")]
        request: Option<PathBuf>,
        /// Most recommendations to show (default 20, at most 200).
        #[arg(long, value_name = "N")]
        top: Option<usize>,
        /// Only these kinds (comma-separated or repeatable): stand_in_candidate,
        /// model_overlap_candidate, uniqueness_check, not_null_check, fd_check, scope_check.
        #[arg(long, value_name = "LIST")]
        kinds: Vec<String>,
        /// Minimum confidence for a discovered stand-in or model-overlap candidate, from 0 to 1
        /// (default 0.5).
        #[arg(long, value_name = "F")]
        min_confidence: Option<f64>,
        /// Skip discovering stand-in hypotheses between root tables and thin wrappers.
        #[arg(long = "no-discover-stand-ins")]
        no_discover_stand_ins: bool,
        /// Wall-clock budget in seconds: past it the result is marked `partial` with lower-bound
        /// unlock counts.
        #[arg(long, value_name = "N")]
        max_seconds: Option<f64>,
        /// Optional per-proof timeout in seconds.
        #[arg(long, value_name = "N")]
        timeout_seconds: Option<f64>,
        /// Smallest query (in AST nodes) compared for near duplicates (default 12).
        #[arg(long, value_name = "N")]
        min_nodes: Option<usize>,
        /// Only these collectors (comma-separated or repeatable): supplied_stand_ins,
        /// model_overlap, model_merges, near_duplicate_supersets, shared_models, folds.
        #[arg(long, value_name = "LIST")]
        collectors: Vec<String>,
        #[command(flatten)]
        cost: crate::cost_args::CostArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Find models that repeat one core of joins and derived columns, and the base they could
    /// share. Prints SQL; never runs a query, never writes a file, and never admits a rewrite
    /// into a proof.
    SharedCore {
        /// A Dataform project folder or a git revision.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// A folder inside the git repository that a revision is read from.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        #[command(flatten)]
        compiled: ProjectGraphArg,
        /// A kumosql/stand-in/v1 contract file or folder (repeatable; default: `stand_ins` of
        /// kumosql.yaml and stand-in contracts among `semantic.contracts`). Each pair is read as
        /// one table.
        #[arg(long = "stand-ins", value_name = "PATH")]
        stand_ins: Vec<PathBuf>,
        /// Most clusters to show (default 20, 1 to 200).
        #[arg(long, value_name = "N")]
        top: Option<usize>,
        /// The fewest models that make a cluster (default 2, 2 to 100).
        #[arg(long, value_name = "N")]
        min_models: Option<usize>,
        /// Do not use confident discovered stand-ins as hints.
        #[arg(long = "no-discover-stand-ins")]
        no_discover_stand_ins: bool,
        /// Wall-clock budget in seconds: past it the result is marked `partial`.
        #[arg(long, value_name = "N")]
        max_seconds: Option<f64>,
        /// Optional per-proof timeout in seconds.
        #[arg(long, value_name = "N")]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        common: Common,
    },
}

impl ParityAnalysis {
    pub fn common_mut(&mut self) -> Option<&mut Common> {
        match self {
            Self::TableProfile { common, .. }
            | Self::Duplicates { common, .. }
            | Self::Overlap { common, .. }
            | Self::Rollups { common, .. }
            | Self::ModelReuse { common, .. }
            | Self::ViewCandidates { common, .. }
            | Self::ReconcileSql { common, .. }
            | Self::FingerprintSql { common, .. }
            | Self::KeyCheckSql { common, .. }
            | Self::Incremental { common, .. }
            | Self::CiCheck { common, .. }
            | Self::Consolidate { common, .. }
            | Self::ProveModels { common, .. }
            | Self::SharedModels { common, .. }
            | Self::Minimize { common, .. }
            | Self::Reduce { common, .. }
            | Self::Advisor { common, .. }
            | Self::MetricDefinition { common, .. }
            | Self::MetricDiff { common, .. }
            | Self::MetricCandidates { common, .. }
            | Self::MetricProof { common, .. }
            | Self::DuplicateDrift { common, .. }
            | Self::Verify { common, .. }
            | Self::ApplyPlan { common, .. }
            | Self::PlanRefactor { common, .. }
            | Self::SuggestTests { common, .. }
            | Self::SharedCore { common, .. }
            | Self::JobLineageCompare { common, .. } => Some(common),
            Self::JoinOrder { .. } => None,
        }
    }

    pub fn stdin_in_use(&self) -> bool {
        match self {
            Self::TableProfile { sql, .. }
            | Self::Overlap { sql, .. }
            | Self::Rollups { sql, .. } => sql.as_deref() == Some("-"),
            Self::ModelReuse {
                query,
                model,
                query_file,
                model_file,
                ..
            } => {
                (query_file.is_none() || model_file.is_none())
                    && (query.as_deref() == Some("-") || model.as_deref() == Some("-"))
            }
            Self::ViewCandidates { workload, .. } => {
                workload.as_deref() == Some(std::path::Path::new("-"))
            }
            Self::ReconcileSql { left, right, .. } => left == "-" || right == "-",
            Self::KeyCheckSql { table, join, .. } => table == "-" || join.as_deref() == Some("-"),
            Self::JoinOrder { sql, stats, .. } => {
                sql == "-" || stats.as_deref() == Some(std::path::Path::new("-"))
            }
            Self::Incremental { sqlx, .. } => sqlx.as_deref() == Some("-"),
            Self::Minimize { tables, facts, .. } => {
                tables.as_os_str() == "-" || facts.as_deref() == Some(std::path::Path::new("-"))
            }
            Self::ApplyPlan { plan, .. } => plan.as_os_str() == "-",
            Self::Duplicates { .. }
            | Self::FingerprintSql { .. }
            | Self::CiCheck { .. }
            | Self::Consolidate { .. }
            | Self::ProveModels { .. }
            | Self::SharedModels { .. }
            | Self::Reduce { .. }
            | Self::Advisor { .. }
            | Self::MetricDefinition { .. }
            | Self::MetricDiff { .. }
            | Self::MetricCandidates { .. }
            | Self::MetricProof { .. }
            | Self::DuplicateDrift { .. }
            | Self::Verify { .. }
            | Self::PlanRefactor { .. }
            | Self::SuggestTests { .. }
            | Self::SharedCore { .. }
            | Self::JobLineageCompare { .. } => false,
        }
    }

    pub fn request(self) -> Result<(Request, bool), CliError> {
        Ok(match self {
            Self::TableProfile {
                project_dir,
                sql,
                assume_grain,
                role_declared,
                compiled,
                sizes,
                common,
            } => {
                let sql = match sql {
                    Some(s) if s == "-" => Some(read_stdin("SQL input")?),
                    other => other,
                };
                (
                    Request::TableProfile {
                        project_dir,
                        compiled: compiled.compiled,
                        sql,
                        assume_grain,
                        role_declared,
                        sizes,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::Duplicates {
                project_dir,
                min_nodes,
                threshold,
                compiled,
                common,
            } => (
                Request::Duplicates {
                    project_dir,
                    compiled: compiled.compiled,
                    min_nodes,
                    threshold: FloatArg::from_f64(threshold)?,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::Overlap {
                project_dir,
                model,
                sql,
                assume_grain,
                compiled,
                min_coverage,
                scope,
                common,
            } => {
                let sql = match sql {
                    Some(s) if s == "-" => Some(read_stdin("SQL input")?),
                    other => other,
                };
                (
                    Request::Overlap {
                        project_dir,
                        compiled: compiled.compiled,
                        model,
                        sql,
                        assume_grain,
                        min_coverage: parse_float(min_coverage)?,
                        scope: scope.scope(),
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::Rollups {
                project_dir,
                model,
                sql,
                mappings,
                assume_grain,
                compiled,
                min_coverage,
                scope,
                common,
            } => {
                let sql = match sql {
                    Some(s) if s == "-" => Some(read_stdin("SQL input")?),
                    other => other,
                };
                (
                    Request::Rollups {
                        project_dir,
                        compiled: compiled.compiled,
                        model,
                        sql,
                        mappings,
                        assume_grain,
                        min_coverage: parse_float(min_coverage)?,
                        scope: scope.scope(),
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::ModelReuse {
                query,
                model,
                query_file,
                model_file,
                model_name,
                identity,
                unique_keys,
                not_null,
                admit: ReuseAdmitArgs { admit },
                admission,
                common,
            } => {
                let (query_inline, model_inline) = match (query, model, &query_file, &model_file) {
                    (None, None, Some(_), Some(_)) => (None, None),
                    (Some(_), _, Some(_), Some(_)) | (_, Some(_), Some(_), Some(_)) => {
                        return Err(bad_args(
                            "do not pass positional SQL arguments with both --query-file and --model-file",
                        ));
                    }
                    (Some(m), None, Some(_), None) | (None, Some(m), Some(_), None) => {
                        (None, Some(m))
                    }
                    (Some(_), Some(_), Some(_), None) => {
                        return Err(bad_args(
                            "--query-file cannot be used with a positional query SQL argument",
                        ));
                    }
                    (None, None, Some(_), None) => {
                        return Err(bad_args(
                            "give model SQL as a positional argument or with --model-file",
                        ));
                    }
                    (Some(q), None, None, Some(_)) => (Some(q), None),
                    (Some(_), Some(_), None, Some(_)) => {
                        return Err(bad_args(
                            "--model-file cannot be used with a positional model SQL argument",
                        ));
                    }
                    (None, None, None, Some(_)) => {
                        return Err(bad_args(
                            "give query SQL as a positional argument or with --query-file",
                        ));
                    }
                    (Some(q), Some(m), None, None) => (Some(q), Some(m)),
                    _ => {
                        return Err(bad_args(
                            "give query SQL (or --query-file) and model SQL (or --model-file)",
                        ));
                    }
                };
                if query_inline.as_deref() == Some("-") && model_inline.as_deref() == Some("-") {
                    return Err(bad_args("only one input may use stdin"));
                }
                let query = match (query_file, query_inline) {
                    (Some(path), None) => read_sql_file(&path, "--query-file", "query SQL")?,
                    (None, Some(q)) if q == "-" => read_stdin("query SQL")?,
                    (None, Some(q)) => q,
                    _ => return Err(bad_args("give query SQL or --query-file")),
                };
                let model = match (model_file, model_inline) {
                    (Some(path), None) => read_sql_file(&path, "--model-file", "model SQL")?,
                    (None, Some(m)) if m == "-" => read_stdin("model SQL")?,
                    (None, Some(m)) => m,
                    _ => return Err(bad_args("give model SQL or --model-file")),
                };
                (
                    Request::ModelReuse {
                        query,
                        model,
                        model_name,
                        identity,
                        unique_keys: parse_json_map(unique_keys, "--unique-keys", |t| {
                            serde_json::from_str(t)
                        })?,
                        not_null: parse_json_map(not_null, "--not-null", |t| {
                            serde_json::from_str(t)
                        })?,
                        admission: admission.admission(admit),
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::ViewCandidates {
                project_dir,
                workload,
                min_support,
                max_tables,
                budget,
                compiled,
                common,
            } => {
                let (workload, workload_json) = match workload {
                    Some(path) if path.as_os_str() == "-" => {
                        (None, Some(read_stdin("workload JSON")?))
                    }
                    other => (other, None),
                };
                (
                    Request::ViewCandidates {
                        project_dir,
                        compiled: compiled.compiled,
                        workload,
                        workload_json,
                        min_support,
                        max_tables,
                        budget,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::ReconcileSql {
                left,
                right,
                keys,
                ignore,
                include_samples,
                sample_limit,
                standalone,
                float_tolerance,
                float_relative,
                tolerance,
                as_of,
                known_differences,
                old_model,
                new_model,
                map,
                data_dir,
                rules,
                common,
            } => {
                if left == "-" && right == "-" {
                    return Err(bad_args("only one input may use stdin"));
                }
                let left = if left == "-" {
                    read_stdin("--left")?
                } else {
                    left
                };
                let right = if right == "-" {
                    read_stdin("--right")?
                } else {
                    right
                };
                (
                    Request::ReconcileSql {
                        left,
                        right,
                        keys,
                        ignore,
                        include_samples,
                        sample_limit,
                        standalone,
                        float_tolerance: FloatArg::from_f64(float_tolerance)?,
                        float_relative: FloatArg::from_f64(float_relative)?,
                        tolerance,
                        as_of,
                        known_differences,
                        old_model,
                        new_model,
                        mapping: kumosql_api::ReconcileMapping {
                            map,
                            data_dir,
                            rules,
                        },
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::FingerprintSql {
                project,
                compiled,
                before,
                after,
                before_dataset,
                after_dataset,
                places,
                after_project,
                one_query,
                columns,
                label,
                where_clause,
                normalize,
                keys,
                limit,
                models,
                ignore_columns,
                model_where,
                common,
            } => (
                Request::FingerprintSql {
                    project_dir: project,
                    compiled: compiled.compiled,
                    before,
                    after,
                    before_dataset,
                    after_dataset,
                    columns,
                    label,
                    where_clause,
                    normalize: parse_json_map(normalize, "--normalize", |t| {
                        serde_json::from_str(t)
                    })?,
                    keys,
                    limit,
                    scope: {
                        let (before_location, after_location) = places.locations();
                        kumosql_cli::FingerprintScope {
                            models,
                            ignore_columns,
                            model_where,
                            before_location,
                            after_location,
                            after_project,
                            one_query,
                        }
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::KeyCheckSql {
                table,
                keys,
                join,
                on,
                split,
                include_samples,
                top,
                common,
            } => {
                if table == "-" && join.as_deref() == Some("-") {
                    return Err(bad_args("only one input may use stdin"));
                }
                let table = if table == "-" {
                    read_stdin("TABLE")?
                } else {
                    table
                };
                let join = match join {
                    Some(j) if j == "-" => Some(read_stdin("--join")?),
                    other => other,
                };
                (
                    Request::KeyCheckSql {
                        table,
                        keys,
                        join,
                        on,
                        split,
                        include_samples,
                        top,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::JoinOrder {
                sql,
                stats,
                tables,
                save_stats,
                sample_rows,
                seed,
                model,
                greedy,
                output,
            } => {
                let stdin = stats.as_deref() == Some(std::path::Path::new("-"));
                if sql == "-" && stdin {
                    return Err(bad_args("only one input may use stdin"));
                }
                let sql = if sql == "-" {
                    read_stdin("SQL input")?
                } else {
                    sql
                };
                let (stats, stats_json) = if stdin {
                    (None, Some(read_stdin("stats JSON")?))
                } else {
                    (stats, None)
                };
                (
                    Request::JoinOrder {
                        sql,
                        stats,
                        stats_json,
                        model,
                        greedy,
                        data: kumosql_cli::JoinOrderData {
                            tables,
                            sample_rows,
                            seed,
                            save: save_stats,
                        },
                    },
                    output.pretty,
                )
            }
            Self::Incremental {
                project_dir,
                sqlx,
                seeds,
                batches,
                seed,
                change_kinds,
                changing_tables,
                assume_grain,
                event_times,
                ignore_columns,
                timeout_seconds,
                compiled,
                common,
            } => {
                let sqlx = match sqlx {
                    Some(s) if s == "-" => Some(read_stdin("SQLX input")?),
                    other => other,
                };
                (
                    Request::Incremental {
                        project_dir,
                        compiled: compiled.compiled,
                        sqlx,
                        seeds,
                        batches,
                        seed,
                        change_kinds,
                        changing_tables,
                        facts: IncrementalFacts {
                            assume_grain,
                            event_times,
                            ignore_columns,
                        },
                        timeout_seconds: parse_float(timeout_seconds)?,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::CiCheck {
                base,
                head,
                fail_on_unproven,
                repo,
                cost,
                costs,
                overlaps,
                usage,
                graphs:
                    SnapshotGraphArgs {
                        base_compiled,
                        head_compiled,
                    },
                common,
            } => (
                Request::CiCheck {
                    base,
                    head,
                    base_compiled,
                    head_compiled,
                    repo,
                    fail_on_unproven,
                    details: kumosql_cli::CiCheckDetails {
                        cost: cost.options(),
                        costs: costs.costs,
                        overlaps,
                        usage,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::Consolidate {
                project_dir,
                tables,
                target,
                stable_selection,
                include_generated,
                timeout_seconds,
                compiled,
                admit: FoldAdmitArgs { admit },
                ties,
                admission,
                migrate_assertions,
                usage,
                allow_delete,
                common,
            } => (
                Request::Consolidate {
                    project_dir,
                    compiled: compiled.compiled,
                    tables,
                    target,
                    stable_selection,
                    include_generated,
                    timeout_seconds: parse_float(timeout_seconds)?,
                    admission: admission.admission(admit),
                    same_tie_breaking: ties.same_tie_breaking,
                    migrate_assertions,
                    usage,
                    allow_delete,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::ProveModels {
                project_dir,
                left,
                right,
                compiled,
                admit: FoldAdmitArgs { admit },
                ties,
                stable_selection,
                congruence,
                admission,
                equivalences,
                data_dir,
                conditions,
                search,
                timeout_seconds,
                common,
            } => (
                Request::ProveModels {
                    project_dir,
                    args: kumosql_cli::ProveModelsArgs {
                        left,
                        right,
                        compiled: compiled.compiled,
                        admission: admission.admission(admit),
                        same_tie_breaking: ties.same_tie_breaking,
                        stable_selection,
                        congruence: congruence.options(),
                        conditions,
                        equivalences,
                        data_dir,
                        search: search.bounds(),
                        timeout_seconds: parse_float(timeout_seconds)?,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::SharedModels {
                project_dir,
                group_id,
                name,
                kind,
                min_nodes,
                conventions,
                tiers,
                near_duplicates,
                compiled,
                admit,
                similarity,
                conditions,
                schedules,
                common,
            } => (
                Request::SharedModels {
                    project_dir,
                    compiled: compiled.compiled,
                    group_id,
                    name,
                    kind,
                    min_nodes,
                    conventions,
                    tiers,
                    near_duplicates,
                    proofs: kumosql_api::SharedModelProofs {
                        admit: admit.categories()?,
                        similarity: parse_float(similarity)?,
                        conditions,
                    },
                    schedules: schedules.files(),
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::Minimize {
                tables,
                protect,
                factor,
                lower_score_only,
                max_seconds,
                max_steps,
                timeout_seconds,
                work_budget,
                resume,
                proof_cache,
                max_sql_bytes,
                admit,
                congruence,
                ties,
                compiled,
                pin,
                keep_columns,
                check,
                exclude_moves,
                max_attempts,
                stats,
                dry_run_bytes,
                facts,
                facts_json,
                score_weights,
                max_axis_worsening,
                allow_worsening,
                common,
            } => {
                let admit = admit.categories()?;
                if tables.as_os_str() == "-" && facts.as_deref() == Some(std::path::Path::new("-"))
                {
                    return Err(CliError::new(
                        ErrorKind::BadArguments,
                        "only one input may use stdin",
                    ));
                }
                let role = "table facts JSON";
                let facts = crate::parity_core_args::resolve_json_input(facts, facts_json, role)?;
                let (tables, tables_json) = if tables.as_os_str() == "-" {
                    (None, Some(read_stdin("tables JSON")?))
                } else {
                    (Some(tables), None)
                };
                (
                    Request::Minimize {
                        tables,
                        tables_json,
                        compiled: compiled.compiled,
                        protect,
                        factor,
                        lower_score_only,
                        max_seconds: parse_float(max_seconds)?,
                        max_steps,
                        timeout_seconds: parse_float(timeout_seconds)?,
                        work_budget,
                        resume,
                        proof_cache,
                        max_sql_bytes,
                        admit,
                        same_tie_breaking: ties.same_tie_breaking,
                        congruence: congruence.options(),
                        rules: kumosql_api::MinimizeRules {
                            pin,
                            keep_columns,
                            check,
                            exclude_moves,
                            max_attempts,
                            axes: kumosql_api::MoveAxes {
                                score_weights: parse_weights(&score_weights)?,
                                max_axis_worsening: parse_float(max_axis_worsening)?,
                                allow_worsening,
                            },
                            cost: kumosql_cli::CostOptions {
                                stats,
                                dry_run_bytes,
                                ..Default::default()
                            },
                            facts,
                        },
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::Reduce {
                project_dir,
                compiled,
                keep,
                keep_assertions,
                migrate_assertions,
                strict,
                no_rewrite,
                no_factor,
                new_table_type,
                max_seconds,
                timeout_seconds,
                work_budget,
                max_attempts,
                max_sql_bytes,
                resume,
                proof_cache,
                include_generated,
                keep_file,
                usage,
                allow_delete,
                protect_schemas,
                protect_names,
                preview,
                exclude_moves,
                pin,
                score_weights,
                max_axis_worsening,
                allow_worsening,
                admit,
                congruence,
                ties,
                stand_ins,
                logical_tables,
                cost,
                admission,
                common,
            } => (
                Request::Reduce {
                    project_dir,
                    compiled: compiled.compiled,
                    keep,
                    keep_assertions: keep_assertions.is_some(),
                    strict,
                    no_rewrite,
                    no_factor,
                    new_table_type,
                    max_seconds: parse_float(max_seconds)?,
                    timeout_seconds: parse_float(timeout_seconds)?,
                    work_budget,
                    max_attempts,
                    max_sql_bytes,
                    resume,
                    proof_cache,
                    include_generated,
                    keep_args: kumosql_api::ReduceKeepArgs {
                        usage,
                        keep_file,
                        allow_delete,
                        protect_schemas,
                        protect_names,
                        strict_assertions: keep_assertions == Some(KeepAssertionsMode::Strict),
                        migrate_assertions,
                        preview,
                        exclude_moves,
                        pin,
                        score_weights: parse_weights(&score_weights)?,
                        max_axis_worsening: parse_float(max_axis_worsening)?,
                        allow_worsening,
                        cost: cost.options(),
                        admit: admit.categories()?,
                        same_tie_breaking: ties.same_tie_breaking,
                        congruence: congruence.options(),
                        stand_ins,
                        logical_tables,
                    },
                    admission: admission.admission(None),
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::Advisor {
                project_dir,
                jobs,
                window,
                sizes,
                refresh_per_day,
                days,
                budget_bytes,
                limit,
                compiled,
                min_readers,
                max_per_kind,
                pricing,
                usd_per_gb_month,
                schedules,
                changed_fraction,
                late_spread,
                key_span,
                common,
            } => (
                Request::Advisor {
                    project_dir,
                    compiled: compiled.compiled,
                    jobs: (!jobs.is_empty()).then(|| window.history(jobs)),
                    sizes,
                    refresh_per_day: parse_float(refresh_per_day)?,
                    days: parse_float(days)?,
                    budget_bytes: parse_float(budget_bytes)?,
                    limit,
                    static_limits: kumosql_api::StaticAdviceLimits {
                        min_readers,
                        max_per_kind,
                    },
                    inputs: kumosql_api::AdvisorInputs {
                        pricing: pricing.args(usd_per_gb_month),
                        schedules: schedules.files(),
                        changed_fraction: parse_float(changed_fraction)?,
                        late_spread: parse_float(late_spread)?,
                        key_span: parse_float(key_span)?,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::MetricDefinition {
                project_dir,
                model,
                column,
                branches,
                assume_grain,
                compiled,
                common,
            } => (
                Request::MetricDefinition {
                    project_dir,
                    compiled: compiled.compiled,
                    model,
                    column,
                    branches,
                    assume_grain,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::MetricDiff {
                project_dir,
                left,
                right,
                format,
                assume_grain,
                compiled,
                not_null,
                integer,
                exact,
                common,
            } => (
                Request::MetricDiff {
                    project_dir,
                    compiled: compiled.compiled,
                    left,
                    right,
                    assume_grain,
                    markdown: format == MetricDiffFormat::Markdown,
                    facts: kumosql_api::MetricColumnFacts {
                        not_null,
                        integer,
                        exact,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::MetricCandidates {
                project_dir,
                select,
                tags,
                folders,
                candidate_threshold,
                split_threshold,
                abbreviations,
                compare_within_model,
                assume_grain,
                assets,
                malloy,
                usage,
                compiled,
                common,
            } => (
                Request::MetricCandidates {
                    project_dir,
                    compiled: compiled.compiled,
                    select,
                    tags,
                    folders,
                    candidate_threshold: parse_float(candidate_threshold)?,
                    split_threshold: parse_float(split_threshold)?,
                    abbreviations,
                    compare_within_model,
                    assume_grain,
                    assets,
                    malloy,
                    usage,
                    // The loaded config file is added by the caller.
                    config: None,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::MetricProof {
                project_dir,
                left,
                right,
                top,
                tolerance,
                snapshot,
                assume_grain,
                timeout_seconds,
                search,
                compiled,
                common,
            } => (
                Request::MetricProof {
                    project_dir,
                    compiled: compiled.compiled,
                    left,
                    right,
                    assume_grain,
                    top,
                    tolerance,
                    snapshot,
                    timeout_seconds: parse_float(timeout_seconds)?,
                    search: search.bounds(),
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::DuplicateDrift {
                project_dir,
                timeout_seconds,
                compiled,
                common,
            } => (
                Request::DuplicateDrift {
                    project_dir,
                    compiled: compiled.compiled,
                    timeout_seconds: parse_float(timeout_seconds)?,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::JobLineageCompare {
                project_dir,
                job_lineage,
                mapping,
                window_start,
                window_end,
                examples,
                compiled,
                common,
            } => (
                Request::JobLineageCompare {
                    project_dir,
                    compiled: compiled.compiled,
                    job_lineage,
                    mapping,
                    window_start,
                    window_end,
                    examples,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::Verify {
                base,
                head,
                keep,
                repo,
                base_compiled,
                head_compiled,
                admission,
                stand_ins,
                max_seconds,
                flags,
                common,
            } => (
                Request::Verify {
                    base,
                    head,
                    args: flags.stack_args(
                        keep,
                        stand_ins,
                        repo,
                        base_compiled,
                        head_compiled,
                        |_| admission.admission(None),
                        StackSearchFlags::default(),
                    )?,
                    max_seconds: parse_float(max_seconds)?,
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::ApplyPlan {
                project,
                plan,
                keep,
                repo,
                compiled,
                max_seconds,
                write,
                stand_ins,
                admission,
                search,
                flags,
                common,
            } => {
                let plan = if plan.as_os_str() == "-" {
                    kumosql_cli::PlanInput::Text(read_stdin("plan")?)
                } else {
                    kumosql_cli::PlanInput::File(plan)
                };
                (
                    Request::ApplyPlan {
                        project,
                        plan,
                        args: flags.stack_args(
                            keep,
                            stand_ins,
                            repo,
                            compiled.compiled,
                            None,
                            |_| admission.admission(None),
                            search,
                        )?,
                        max_seconds: parse_float(max_seconds)?,
                        write,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            Self::PlanRefactor {
                project,
                keep,
                repo,
                compiled,
                max_seconds,
                stand_ins,
                cube_request,
                existing_schema,
                existing_name,
                existing_tag,
                conventions,
                schedule,
                suggest_tests,
                suggest_tests_top,
                admission,
                search,
                flags,
                common,
            } => (
                Request::PlanRefactor {
                    project,
                    args: kumosql_cli::PlanRefactorArgs {
                        stack: flags.stack_args(
                            keep,
                            stand_ins,
                            repo,
                            compiled.compiled,
                            None,
                            |admits_data| admission.admission(admits_data),
                            search,
                        )?,
                        cube_request,
                        existing_schemas: existing_schema,
                        existing_names: existing_name,
                        existing_tags: existing_tag,
                        conventions,
                        schedules: schedule
                            .iter()
                            .map(|entry| {
                                let (tag, when) = entry.split_once('=').unwrap_or((entry, ""));
                                (tag.trim().to_string(), when.trim().to_string())
                            })
                            .collect(),
                        max_seconds: parse_float(max_seconds)?,
                        suggest_tests: suggest_tests.then(|| kumosql_cli::SuggestTestsArgs {
                            top: Some(suggest_tests_top.unwrap_or(10)),
                            ..kumosql_cli::SuggestTestsArgs::default()
                        }),
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::SuggestTests {
                project_dir,
                repo,
                compiled,
                usage,
                stand_ins,
                request,
                top,
                kinds,
                min_confidence,
                no_discover_stand_ins,
                max_seconds,
                timeout_seconds,
                min_nodes,
                collectors,
                cost,
                common,
            } => (
                Request::SuggestTests {
                    project: project_dir,
                    args: kumosql_cli::SuggestTestsArgs {
                        repo,
                        compiled: compiled.compiled,
                        usage,
                        cost: cost.options(),
                        stand_ins,
                        request,
                        top,
                        kinds,
                        min_confidence: parse_float(min_confidence)?,
                        discover_stand_ins: no_discover_stand_ins.then_some(false),
                        max_seconds: parse_float(max_seconds)?,
                        timeout_seconds: parse_float(timeout_seconds)?,
                        min_nodes,
                        collectors,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
            Self::SharedCore {
                project_dir,
                repo,
                compiled,
                stand_ins,
                top,
                min_models,
                no_discover_stand_ins,
                max_seconds,
                timeout_seconds,
                common,
            } => (
                Request::SharedCore {
                    project: project_dir,
                    args: kumosql_cli::SharedCoreArgs {
                        repo,
                        compiled: compiled.compiled,
                        stand_ins,
                        top,
                        min_models,
                        discover_stand_ins: no_discover_stand_ins.then_some(false),
                        max_seconds: parse_float(max_seconds)?,
                        timeout_seconds: parse_float(timeout_seconds)?,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
        })
    }
}
