//! `kumosql`: parse the arguments, run the command from the `kumosql_cli` library, print its one
//! JSON document. Nothing else happens here.

mod asof_args;
mod asset_index_args;
mod config_args;
mod cost_args;
mod dataform_args;
mod equivalence_args;
mod existing_args;
mod format_args;
mod local_data_args;
mod malloy_args;
mod mcp_serve_args;
mod shared_args;
mod workbook_args;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::{ContextKind, ContextValue, ErrorKind as ClapErrorKind};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use kumosql_cli::malloy_input::Operation;
use kumosql_cli::{
    attach_config_ref, run_with_options, AnalysisCache, CliError, Command, ConfigOverrides,
    ErrorKind, GroupBy, LineageView, LoadedConfig, Output, RecordFormat, Request, RunOptions,
    SqlInput, UntangleOptions,
};
use malloy_args::{bad_args, TextArgs};
use parity_core_args::read_sql;
use project_definitions::Definitions;
use shared_args::{
    AdmissionArgs, CompiledArg, ConfigSchemaArg, CongruenceArgs, ContainmentArgs, EditTieArgs,
    OptionalProjectGraphArg, ProveTermsArgs, RewriteAdmitArgs, RewriteCongruenceArg, SchemaArg,
    SearchArgs, TableKnowledgeArgs, TieArgs,
};

mod baseline_args;
mod contract_args;
mod contract_clock;
mod local_args;
mod metrics_args;
mod parity_analysis_args;
mod parity_core_args;
mod project_definitions;
mod project_report_args;
mod proof_limit;
mod proof_project;
mod query_tool_args;
mod script_lineage_args;
mod table_place_args;
mod type_tool_args;

const ABOUT: &str =
    "Offline, deterministic JSON reports on SQL, SQLX, Dataform projects, Malloy models, \
Malloy serving, saved data profiles and assets";

const LONG_ABOUT: &str =
    "Offline, deterministic JSON reports on SQL, SQLX, Dataform projects, Malloy models, \
Malloy serving, saved data profiles and assets.

Pass inline queries or use - for stdin. Each command prints one JSON document to stdout. kumosql has no \
online mode: it never connects to a warehouse or any other service, sends no telemetry and writes \
no files unless you ask: `prove --record FILE` writes a proof record, `reduce --proof-cache DIR` \
keeps a cache folder, `--cache` (or --cache-dir) keeps an analysis cache folder that `cache clear` \
empties, and `reduce --resume FILE` and `minimize --resume FILE` write a search state file.";

const AFTER_HELP: &str = "Each document starts with \"schema\": \"kumosql/<command>/v1\" and \
\"kumosql_version\". `kumosql schema <command>` prints its JSON Schema.

Exit status: 0 when the document was printed (also when it lists unknown entries); 2 on an input \
error (a missing or unreadable file or folder, a bad --schema file, bad arguments), with a \
kumosql/error/v1 document on stdout and one line on stderr; 1 on an internal error.";

#[derive(Parser, Debug)]
#[command(
    name = "kumosql",
    bin_name = "kumosql",
    version,
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_help = AFTER_HELP,
    propagate_version = true,
    disable_help_subcommand = true
)]
struct Cli {
    /// Read this config file instead of looking for kumosql.yaml at the repository root.
    #[arg(
        long = "config",
        global = true,
        value_name = "FILE",
        conflicts_with = "no_config"
    )]
    config_file: Option<PathBuf>,
    /// Ignore kumosql.yaml.
    #[arg(long, global = true)]
    no_config: bool,
    /// Keep an on-disk cache of script readings and column traces, so a second run re-analyses
    /// only what changed. Off by default: it writes files, in the --cache-dir folder (default: a
    /// per-user cache folder, never inside the project). Also the `cache` key of kumosql.yaml.
    #[arg(long, global = true, conflicts_with = "no_cache")]
    cache: bool,
    /// Do not read or write the analysis cache, even when kumosql.yaml turns it on. Nothing is
    /// written.
    #[arg(long, global = true)]
    no_cache: bool,
    /// The analysis cache folder (turns the cache on; also KUMOSQL_CACHE_DIR names its parent). It
    /// must not be inside the project. `kumosql cache clear` empties it.
    #[arg(long, global = true, value_name = "DIR", conflicts_with = "no_cache")]
    cache_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

/// Flags for commands that accept a table schema.
#[derive(Args, Debug, Clone, Default)]
struct Common {
    /// Table schema file or - for stdin. Accepts CREATE TABLE DDL, nested or wrapped JSON/YAML
    /// ({"table": {"fields": [...]}} / {"tables": ...} / BigQuery tableReference metadata), or
    /// INFORMATION_SCHEMA.COLUMNS rows (CSV, JSON array, JSON lines, or {"rows"|"columns": [...]}).
    /// Used by `malloy resolve` (record paths), `transforms`, `change-report`, `mcp call` and
    /// `facts` (declared tables), `serve` and `prove` (column types). `actions`, `malloy`,
    /// `containment` and `checks` only read and check it.
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// Read local files only (the default and the only mode: this binary has no warehouse
    /// access). Accepted so scripts can say so explicitly.
    #[arg(long)]
    offline: bool,
    /// Indent the JSON (default: one compact line).
    #[arg(long)]
    pretty: bool,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Speak the Language Server Protocol over stdio for open SQL and SQLX buffers.
    #[cfg(feature = "lsp")]
    Lsp,
    /// One record per Dataform action: type, file, tags, refs, assertions.
    Actions {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// One record per Malloy source, imports followed across files; or `malloy resolve`.
    Malloy(MalloyArgs),
    /// Check a Malloy model's primary keys, joins, columns and ratio measures offline.
    CheckMalloy {
        /// A .malloy file or folder of .malloy files to check (default: `semantic.models` of
        /// kumosql.yaml).
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
        /// The Dataform project folder providing declared keys, models and column metadata.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Root folder bounding relative (`../`) Malloy imports (defaults to `semantic.models` of
        /// kumosql.yaml when it encloses PATH, else --project when enclosing PATH, else PATH's
        /// folder).
        #[arg(long, value_name = "DIR")]
        models_root: Option<PathBuf>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        #[command(flatten)]
        knowledge: TableKnowledgeArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Per-table transform classes and whether each table only reshapes its inputs.
    Transforms {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Only this table (its key, its name, or a unique trailing part).
        #[arg(long, value_name = "NAME")]
        table: Option<String>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Score pipeline complexity, duplication, pure reshape wrappers and DAG tangle.
    Untangle {
        /// The Dataform project folder, or a git revision (base snapshot when --compare is used).
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        compiled: CompiledArg,
        /// Head Dataform project folder or git revision (`origin/main`, `HEAD`, a tag, a commit
        /// id; `git:<name>` forces a revision) to compare against PROJECT_DIR.
        #[arg(long, value_name = "DIR_OR_REV")]
        compare: Option<PathBuf>,
        /// A folder inside the git repository that revisions are read from (default: the folder
        /// side, else the current folder). Only committed files are read; nothing is written.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Compiled Dataform graph (dataform compile --json) of the --compare project.
        #[arg(long, requires = "compare", value_name = "FILE")]
        compare_compiled: Option<PathBuf>,
        /// Usage CSV or JSON file for upstream rollup and orphan/report-chain scoring (repeatable).
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        /// Treat models with this tag as generated (repeatable).
        #[arg(long = "generated-tag", value_name = "TAG")]
        generated_tags: Vec<String>,
        /// Treat models under this path prefix as generated (repeatable).
        #[arg(long = "generated-path", value_name = "PREFIX")]
        generated_paths: Vec<String>,
        /// A model made for a reader outside the project, such as a report (repeatable): its key,
        /// `schema.name` or name. It may be a plain wrapper, and it ends a report chain.
        #[arg(long = "endpoint", value_name = "MODEL")]
        endpoint_models: Vec<String>,
        /// Treat this model as generated (repeatable): its key, `schema.name` or name.
        #[arg(long = "generated-model", value_name = "MODEL")]
        generated_models: Vec<String>,
        /// Report scores and findings by tag, tag-group (the config's tag_groups), folder (the first
        /// folder below definitions) or schema; repeatable. A model with several tags counts in
        /// each tag and once in the totals; --compare shows per-group deltas.
        #[arg(long = "group-by", value_name = "BY", value_parser = parse_group_by)]
        group_by: Vec<GroupBy>,
        /// List this many findings, highest impact first (default 50; 0 lists all). Findings not
        /// listed are counted in findings_summary.
        #[arg(long, value_name = "N", conflicts_with = "all")]
        top: Option<usize>,
        /// List every finding (same as --top 0).
        #[arg(long)]
        all: bool,
        /// Hide duplicate and repeated-code findings smaller than N AST nodes.
        #[arg(long, value_name = "N")]
        min_nodes: Option<usize>,
        /// List only these finding kinds (comma-separated or repeated).
        #[arg(long, value_name = "KIND", value_delimiter = ',')]
        kinds: Vec<String>,
        /// A local YAML or JSON file of suppressions (by fingerprint, model pair or glob, each with
        /// a reason and an optional expiry). Suppressed findings are counted, not listed.
        #[arg(long, value_name = "FILE")]
        suppressions: Option<PathBuf>,
        /// The date suppression expiries are compared with (YYYY-MM-DD; default: today, UTC).
        #[arg(long, value_name = "DATE")]
        today: Option<String>,
        #[command(flatten)]
        gates: baseline_args::UntangleGateArgs,
        #[command(flatten)]
        cost: cost_args::CostArgs,
        #[command(flatten)]
        render: format_args::FormatArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Whether a Malloy file's run: statements can serve a target table.
    Serve {
        /// The .malloy file holding the run: statements; imports are read relative to it (bounded by --models-root or an enclosing --project).
        #[arg(value_name = "RUN_FILE")]
        run_file: Option<PathBuf>,
        #[command(flatten)]
        input: TextArgs,
        /// SQL defining the named target, without a project.
        #[arg(long, allow_hyphen_values = true)]
        target_sql: Option<String>,
        /// The table the runs should serve: a model of --project, or a table of --schema.
        /// Defaults to `target_sql` when --target-sql is provided.
        #[arg(long, value_name = "TABLE", required_unless_present = "target_sql")]
        target: Option<String>,
        /// The key columns of the target, for when its SQL does not show them; repeatable, or with
        /// commas. A grain that the SQL shows is used in its place.
        #[arg(long, value_name = "COLUMN[,COLUMN]")]
        target_grain: Vec<String>,
        /// The Dataform project folder that builds the target.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Root folder bounding relative (`../`) Malloy imports (defaults to `semantic.models` of
        /// kumosql.yaml when it encloses RUN_FILE, else --project when enclosing RUN_FILE, else
        /// RUN_FILE's folder).
        #[arg(long, value_name = "DIR")]
        models_root: Option<PathBuf>,
        /// Try a static equivalence proof of the stacked runs against the target's SQL.
        #[arg(long)]
        equivalence: bool,
        /// Compare the stacked runs and the target's SQL over seeded synthetic data (local).
        #[arg(long)]
        synthetic: bool,
        /// How many synthetic datasets --synthetic compares (1 to 1000, default 8).
        #[arg(long, value_name = "N", requires = "synthetic")]
        seeds: Option<u64>,
        /// The time limit of each proof attempt of --equivalence, in seconds (default 20).
        #[arg(long, value_name = "N", requires = "equivalence")]
        timeout_seconds: Option<f64>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        #[command(flatten)]
        common: Common,
    },
    /// Whether every value of A appears in B. JSON on stdin is limited to 8 MiB.
    Containment {
        /// A v1 profile JSON file (one profile, a list, or {"profiles": [...]}), folder, or - for stdin.
        #[arg(value_name = "PROFILES", required_unless_present = "values")]
        profiles: Option<PathBuf>,
        /// Column A as TABLE.COLUMN.
        #[arg(value_name = "TABLE.COLUMN_A", required_unless_present = "values")]
        a: Option<String>,
        /// Column B as TABLE.COLUMN.
        #[arg(value_name = "TABLE.COLUMN_B", required_unless_present = "values")]
        b: Option<String>,
        /// Read {"a_values":["EU"],"b_values":["EU","US"],"a_complete":true,"b_complete":true}
        /// from stdin. Completeness defaults to false. Optional a_nulls adds to inline nulls.
        #[arg(long, conflicts_with_all = ["profiles", "a", "b"])]
        values: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Fix selected SQLFluff diagnostics on SQL or SQLX (default all supported codes).
    Fix {
        #[command(flatten)]
        query: Query,
        /// SQLFluff code. Repeat or separate codes with commas.
        #[arg(long, value_delimiter = ',')]
        rule: Vec<String>,
        /// Ordered table schemas, or - for stdin.
        #[arg(long)]
        schema: Option<PathBuf>,
        /// JSON object mapping table names to arrays of unique column sets.
        #[arg(long)]
        unique_keys: Option<String>,
        #[command(flatten)]
        files: FileArgs,
    },
    /// Format SQL, the query body of a SQLX model, or SQLX files and folders (a diff, or --write).
    Format {
        #[command(flatten)]
        query: Query,
        #[command(flatten)]
        files: FileArgs,
    },
    /// Apply verified rewrites in canonical order or specify rules in order.
    Rewrite {
        #[command(flatten)]
        query: Query,
        /// Rule name. Repeat for a sequence of rules.
        #[arg(long)]
        rule: Vec<String>,
        #[command(flatten)]
        schema: ConfigSchemaArg,
        /// JSON file mapping table names to {unique_keys, not_null, not_nan, functional_dependencies}
        /// (the format of `ties --facts`). Declaring facts authorizes the proofs that rest on them.
        #[arg(long, value_name = "FILE")]
        facts: Option<PathBuf>,
        /// Contract manifest (JSON or YAML) or saved facts report (the format of `prove
        /// --contracts`). Its facts authorize the proofs that rest on them.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        #[command(flatten)]
        admit: RewriteAdmitArgs,
        #[command(flatten)]
        ties: EditTieArgs,
        #[command(flatten)]
        congruence: RewriteCongruenceArg,
    },
    /// Prove equivalence of two queries, or with --statements of two scripts.
    Prove {
        #[command(flatten)]
        pair: Pair,
        /// Contract manifest (JSON or YAML) or saved facts report to assume under the contractual policy.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        #[command(flatten)]
        schema: SchemaArg,
        #[command(flatten)]
        admission: AdmissionArgs,
        /// Write a replayable proof record to FILE (JSON). It holds both queries and the
        /// declarations as written, so it is the one thing this command writes, and only when
        /// asked. Check it with `kumosql replay`.
        #[arg(long, value_name = "FILE")]
        record: Option<PathBuf>,
        /// Read every table of the generated assumption checks FOR SYSTEM_TIME AS OF one
        /// timestamp: a timestamp (2026-01-31 or 2026-01-31 10:00:00 UTC), auto
        /// (CURRENT_TIMESTAMP(), one value per statement) or @as_of (a query parameter you bind).
        /// The same option as reconcile-sql: run the checks at the snapshot you reconcile at.
        #[arg(long, value_name = "TIMESTAMP|auto|@as_of")]
        as_of: Option<String>,
        /// Assume the enabled assertion contracts of --contracts pass: a proof may rest on a fact
        /// such a contract states, as a conditional premise (rule data.assume_assertion), never
        /// as verified. Declared-only, disabled and failed contracts are not assumed.
        #[arg(long, requires = "contracts")]
        assume_assertions: bool,
        #[command(flatten)]
        search: SearchArgs,
        #[command(flatten)]
        terms: ProveTermsArgs,
    },
    /// Re-check a proof record written by `prove --record`, offline.
    Replay {
        /// The proof record.
        #[arg(value_name = "RECORD")]
        record: PathBuf,
        /// Current contract manifest (JSON or YAML) or saved facts report to check the record
        /// against instead of the declarations stored in it.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        #[command(flatten)]
        common: Common,
    },
    /// Trace output columns in a query, a Dataform project or a compiled Dataform graph.
    #[command(group(
        clap::ArgGroup::new("graph")
            .args(["project", "compiled_graph"])
            .multiple(true)
    ))]
    Lineage {
        /// SQL or SQLX text. Omit or pass - for stdin unless using --project or
        /// --compiled-graph.
        #[arg(conflicts_with = "graph")]
        sql: Option<String>,
        /// The Dataform project folder. With --compiled, the compiled SQL is read in place of the raw
        /// SQLX files.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Local JSON output of dataform compile --json (also --compiled-graph).
        #[arg(
            long = "compiled",
            visible_alias = "compiled-graph",
            value_name = "FILE"
        )]
        compiled_graph: Option<PathBuf>,
        /// Local job history export, job manifest, or folder containing a manifest; repeatable.
        #[arg(long, requires = "graph", value_name = "PATH")]
        jobs: Vec<PathBuf>,
        /// The stored procedures that the jobs call and do not define: .sql files or folders with
        /// their CREATE PROCEDURE statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON
        /// lines or CSV); repeatable. A CALL is then read as the procedure's body.
        #[arg(long, requires = "jobs", value_name = "PATH")]
        procedures: Vec<PathBuf>,
        /// The columns of the source tables, to expand stars and to place a column that names no
        /// table.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
        /// Report only this model (or declared source) and the columns above and below it; models
        /// that are neither its ancestors nor its descendants are not column-traced.
        #[arg(long, requires = "graph", value_name = "MODEL")]
        model: Option<String>,
        /// Limit --model to one output column (a.b is field b of struct column a).
        #[arg(long, requires = "model", value_name = "COLUMN")]
        column: Option<String>,
        /// Limit --model to this many hops above and below (default: all).
        #[arg(long, requires = "model", value_name = "N")]
        depth: Option<usize>,
        /// Counts of edges only, no rows or edges.
        #[arg(long, requires = "graph", conflicts_with = "format")]
        summary: bool,
        /// json (one document) or ndjson (one record per edge, one JSON object per line).
        #[arg(long, value_enum, requires = "graph", value_name = "FORMAT")]
        format: Option<RecordFormat>,
        /// A table that a trace is meant to end at, or a pattern such as 'proj.raw.*'; repeatable. A
        /// row is then complete only when every trace ends at a root, a declared source or a
        /// constant.
        #[arg(long = "root", requires = "graph", value_name = "TABLE")]
        roots: Vec<String>,
        /// Also list what produces each table, or why nothing loaded does.
        #[arg(long, requires = "graph")]
        table_statuses: bool,
        /// Also list every job statement that writes this table, each with its own lineage.
        #[arg(long, requires = "jobs", value_name = "TABLE")]
        writers: Option<String>,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Is the first query contained in the second, including multiplicities by default?
    QueryContainment {
        #[command(flatten)]
        pair: Pair,
        /// Ignore duplicate rows.
        #[arg(long)]
        set: bool,
        #[command(flatten)]
        terms: ContainmentArgs,
        #[command(flatten)]
        schema: SchemaArg,
    },
    #[command(flatten)]
    Local(local_args::Local),
    #[command(flatten)]
    ParityAnalysis(parity_analysis_args::ParityAnalysis),
    /// Metric consistency: the ranked report of metric clusters and acknowledgements of intended
    /// differences (`metrics consistency`, `metrics acknowledge`).
    Metrics(metrics_args::MetricsArgs),
    /// The stored quality baseline for CI gates (`baseline write`, `baseline update`); the gates
    /// themselves are flags of `untangle` and `change-report`.
    Baseline(baseline_args::BaselineArgs),
    /// Extract Dataform assertion facts and a reusable contract manifest.
    Facts {
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Report which declared Dataform assertions became facts (each one that did not, with a
    /// reason code), whether documented table keys have a matching uniqueKey and nonNull, and how
    /// the checks KumoSQL would generate compare with the declared ones. Reads local files only.
    Assertions {
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Markdown files with YAML front matter, or YAML files, holding a `keys` mapping of table
        /// names to key columns, or a folder of them. Repeatable. Default: `documented_keys` of
        /// kumosql.yaml.
        #[arg(long = "documented-keys", value_name = "PATH")]
        documented_keys: Vec<PathBuf>,
        /// A contract manifest (JSON or YAML) or saved facts report whose enabled unique,
        /// not-null and row-predicate facts are expected as assertions too.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Generate violation SQL and Dataform assertion text from a JSON or YAML manifest or facts report.
    Checks {
        #[arg(value_name = "CONTRACTS")]
        contracts: PathBuf,
        /// The columns that identify a row of a table, for example orders=order_id; repeatable.
        /// A check of single rows then returns each bad row with these columns, not a count.
        #[arg(long, value_name = "TABLE=COLUMN[,COLUMN]")]
        identity: Vec<String>,
        /// The BigQuery path the violation query reads for a table of the manifest, for example
        /// orders=project.shop.orders; repeatable (default: the name in the manifest).
        #[arg(long = "table", value_name = "TABLE=PATH")]
        tables: Vec<String>,
        #[command(flatten)]
        common: Common,
    },
    /// Convert SQL (a workbook, a job's script, DDL and DML) to Dataform SQLX files, returned in
    /// the JSON document; nothing is written to disk.
    #[command(name = "to-sqlx")]
    ToSqlx {
        /// The SQL file; `-` or nothing reads standard input.
        #[arg(value_name = "SQL_FILE")]
        input: Option<PathBuf>,
        /// A Dataform project folder to follow: the tables it declares become `${ref(...)}` calls
        /// in its style, each model gets config with the source of every field, and an existing
        /// model that provably returns the query is reported. Reads local files only.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// With --project: a YAML convention file (required tags and description, naming rules).
        /// Default: `conventions` of kumosql.yaml.
        #[arg(long, value_name = "FILE", requires = "project")]
        conventions: Option<PathBuf>,
        /// With --project: Markdown or YAML documentation pages (or folders) with documented keys
        /// and descriptions. Repeatable. Default: `documented_keys` of kumosql.yaml.
        #[arg(long = "documented-keys", value_name = "PATH", requires = "project")]
        documented_keys: Vec<PathBuf>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        /// Read local files only (the default and the only mode).
        #[arg(long)]
        offline: bool,
        /// Indent the JSON (default: one compact line).
        #[arg(long)]
        pretty: bool,
    },
    /// Generate join match, disjoint key, period overlap, invoice reconciliation and calendar
    /// (completeness, continuity, freshness) checks from one kumosql/business-checks-request/v1
    /// file. Nothing is run.
    BusinessChecks {
        /// The request JSON file, or - for stdin (up to 1 MiB).
        #[arg(value_name = "REQUEST", default_value = "-")]
        request: PathBuf,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Plan shared intermediate cubes for aggregate outputs over fact and dimension tables from
    /// one kumosql/cube-plan-request/v1 file: roll-up proofs, SQL sketches and costs. Nothing is
    /// run.
    CubePlan {
        /// The request JSON file, or - for stdin (up to 1 MiB). Optional with --outputs or with
        /// `semantic.output_specs` in kumosql.yaml. Omitted, standard input is read only when it
        /// is not a terminal and no output spec or --project/--existing-*/--emit-sqlx flag is
        /// given; otherwise the command stops with a usage error instead of waiting.
        #[arg(value_name = "REQUEST")]
        request: Option<PathBuf>,
        /// An output spec (YAML or JSON, kumosql/output-spec/v1), or a folder of them, to plan
        /// over the Malloy model given by --model: their measures, group-by paths and joins become
        /// cubes, and the plan reports the share of measures covered and a typed reason for each
        /// that is not. Repeatable; the specs are planned together. Default:
        /// `semantic.output_specs` of kumosql.yaml.
        #[arg(long, value_name = "FILE_OR_DIR")]
        outputs: Vec<PathBuf>,
        /// The folder of .malloy files the output specs' sources come from. Default:
        /// `semantic.models` of kumosql.yaml.
        #[arg(long, value_name = "DIR")]
        model: Option<PathBuf>,
        /// Contract manifest (JSON or YAML) or saved facts report supplying column-agreement join shortcuts.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Admission policy for --contracts (default: contractual). Exploratory never applies shortcuts.
        #[arg(long, value_enum)]
        policy: Option<kumosql_cli::ContractPolicy>,
        #[command(flatten)]
        cost: cost_args::CostArgs,
        #[command(flatten)]
        existing: existing_args::ExistingArgs,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Check whether a replacement query or star specification preserves the semantic information
    /// of a legacy SQL query (optionally masked to consumed columns).
    SemanticParity {
        /// Legacy SQL query text, local SQL file path, or - for stdin (omit with --model).
        #[arg(value_name = "LEGACY_SQL", required_unless_present = "model")]
        legacy_sql: Option<String>,
        /// Replacement SQL query text, local SQL file path, or - for stdin (omit with --star or
        /// --model).
        #[arg(value_name = "REPLACEMENT_SQL")]
        replacement_sql: Option<String>,
        #[command(flatten)]
        models: Box<ParityModelArgs>,
        /// Comma-separated downstream consumed legacy output columns.
        #[arg(long, value_delimiter = ',')]
        columns: Option<Vec<String>>,
        /// JSON star specification file (fact_name, fact_sql, dimensions).
        #[arg(long, value_name = "FILE", conflicts_with = "replacement_sql")]
        star: Option<PathBuf>,
        /// Local Tableau workbook (.twb/.twbx) or JSON column list used as a column mask.
        #[arg(long, value_name = "FILE", conflicts_with = "columns")]
        workbook: Option<PathBuf>,
        /// Contract manifest or saved facts report to apply to the prover schema.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Judge --contracts at this Unix timestamp in seconds. A contract with an `expires_at`
        /// is used only when this is given and is before it.
        #[arg(long, value_name = "SECONDS", requires = "contracts")]
        now: Option<i64>,
        #[command(flatten)]
        schema: SchemaArg,
        #[command(flatten)]
        ties: TieArgs,
        #[command(flatten)]
        congruence: CongruenceArgs,
        #[command(flatten)]
        admission: AdmissionArgs,
        #[command(flatten)]
        reconcile: ReconcileArgs,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Derive the columns of undeclared source tables from how a Dataform project reads them,
    /// labeled inferred_from_usage with a confidence, with a read-only SQL check that they exist.
    InferSchema {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Find repeated logic and repeated table scans across the models of a Dataform project.
    RepeatedWork {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Minimum AST node count for a candidate SELECT.
        #[arg(long, default_value_t = 12)]
        min_nodes: usize,
        /// Minimum Jaccard similarity for similar logic (0 to 1).
        #[arg(long, default_value_t = 0.7)]
        similarity: f64,
        /// A table read by at least this many models is a repeated scan (2 or more).
        #[arg(long, default_value_t = 3)]
        min_readers: usize,
        #[command(flatten)]
        jobs: cost_args::OptionalJobCosts,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Read usage exports of the readers outside the project (BI workbooks, scheduled jobs,
    /// warehouse readers) and print them as one kumosql/usage/v1 document.
    Usage {
        /// Usage exports: a kumosql/usage/v1 document, rows of consumer, consumer_type, table,
        /// columns, last_seen and frequency (CSV, JSON or JSON lines), an INFORMATION_SCHEMA.JOBS
        /// export, a `kumosql assets` report, a flat table usage file, or a Tableau workbook
        /// (.twb, .twbx) or notebook (.ipynb).
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// List this build's commands, their output schemas, input formats and optional features.
    Capabilities {
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Manage the analysis cache (see --cache).
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    #[command(flatten)]
    ParityCore(parity_core_args::ParityCore),
    #[command(flatten)]
    ProjectReports(project_report_args::ProjectReports),
    /// The saved crosswalk: which tables and columns are equal, differ or have no counterpart.
    #[command(subcommand)]
    Equivalence(equivalence_args::Equivalence),
    #[command(flatten)]
    LocalData(local_data_args::LocalData),
    /// Read or change the config blocks of a Dataform project's .sqlx files.
    #[command(subcommand)]
    SqlxConfig(dataform_args::SqlxConfigCmd),
    /// Which models each production schedule of a Dataform project runs, and which none runs.
    Schedules(dataform_args::Schedules),
    /// Where every column that BigQuery scripts write comes from, through loops, branches, CALL and
    /// EXECUTE IMMEDIATE.
    ScriptLineage(script_lineage_args::ScriptLineage),
    #[command(flatten)]
    QueryTools(query_tool_args::QueryTools),
    #[command(flatten)]
    TypeTools(type_tool_args::TypeTools),
    /// Prove pairs of queries with and without one contract, and say which verdicts change.
    ///
    /// Each named contract is withdrawn alone. A verdict that changes rests on that contract.
    ContractsWithdraw(contract_args::ContractsWithdraw),
    /// Say whether an as-of join can match several periods, from recorded runs of the overlap
    /// check, and print the check's SQL.
    AsofCheck(asof_args::AsOfCheck),
    /// Read one Tableau workbook, or change its field names, tables, colors or formats.
    #[command(subcommand)]
    Workbook(workbook_args::WorkbookCmd),
    /// Read one Jupyter notebook.
    #[command(subcommand)]
    Notebook(workbook_args::NotebookCmd),
    /// A saved index of who reads, writes, defines and names each table.
    #[command(subcommand)]
    AssetIndex(asset_index_args::AssetIndexCmd),
    /// Rename tables in code, configs, docs and workbooks. Only shows the plan without --apply.
    ///
    /// It reads the references from the asset index (kumosql asset-index add) and searches its
    /// folders again. The tables in the warehouse are not renamed.
    RenameAsset(asset_index_args::RenameAsset),
    /// Make a report dependency file (for asset-index add --reports) from saved OpenMetadata
    /// responses.
    ///
    /// It lists which dashboards, data models and pipelines read which tables. When a catalog
    /// table has no BigQuery name it is listed as unmapped and the exit status is 3; name it in
    /// --tables and run again.
    ReportDependencies(asset_index_args::ReportDependencies),
    /// Print the settings of kumosql.yaml after flags are applied; --explain shows each origin.
    Config {
        /// The project folder, overriding project_dir.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: Option<String>,
        /// Table schema file, overriding schema.
        #[arg(long, value_name = "FILE")]
        schema: Option<String>,
        /// Usage file overriding usage (repeatable).
        #[arg(long, value_name = "FILE")]
        usage: Vec<String>,
        /// Compiled graph file, overriding compiled.
        #[arg(long, visible_alias = "compiled", value_name = "FILE")]
        compiled_graph: Option<String>,
        /// Show where each setting came from: the file, a flag, or the default.
        #[arg(long)]
        explain: bool,
        /// Run offline (the only mode).
        #[arg(long)]
        offline: bool,
        /// Indent the JSON.
        #[arg(long)]
        pretty: bool,
    },
    /// Print the JSON Schema of a command's output document.
    Schema {
        #[arg(value_enum, value_name = "COMMAND")]
        command: Command,
    },
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct MalloyArgs {
    #[command(subcommand)]
    sub: Option<MalloySub>,
    /// The folder of .malloy files (write ./resolve for a folder named resolve).
    #[arg(value_name = "MODELS_DIR")]
    models_dir: Option<PathBuf>,
    #[command(flatten)]
    input: TextArgs,
    #[command(flatten)]
    common: Common,
}

#[derive(Subcommand, Debug)]
enum MalloySub {
    /// Resolve field paths (ALIAS.ALIAS2.FIELD, RECORD.CHILD) from a source through its joins
    /// and the records of --schema.
    Resolve {
        /// The models folder, or the source name with --text/--stdin.
        #[arg(value_name = "MODELS_DIR_OR_SOURCE")]
        first: PathBuf,
        /// SOURCE PATH... or just PATH... with --text/--stdin.
        #[arg(value_name = "FIELD", required = true)]
        fields: Vec<String>,
        #[command(flatten)]
        input: TextArgs,
        #[command(flatten)]
        common: Common,
    },
}

#[derive(Args, Debug)]
struct Query {
    /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
    #[arg(default_value = "-")]
    sql: String,
    #[command(flatten)]
    output: SqlOutput,
}

/// Files and folders for `format` and `fix`.
#[derive(Args, Debug, Default)]
struct FileArgs {
    /// A SQLX file or a folder searched for .sqlx files. Repeat for several. A SQL argument that
    /// names an existing file or folder counts as one. Without --write the output holds a
    /// unified diff.
    #[arg(long, value_name = "PATH")]
    path: Vec<PathBuf>,
    /// Replace each changed file in place. The only file these commands write.
    #[arg(long, conflicts_with = "check")]
    write: bool,
    /// Exit with status 1 when any file, or the text given to `format`, would change. Writes
    /// nothing.
    #[arg(long)]
    check: bool,
    /// Use this .sqlfluff for every path instead of the ones found from each file up to the
    /// repository root. `format` also takes it for text.
    #[arg(long, value_name = "FILE")]
    sqlfluff: Option<PathBuf>,
    /// Also edit the .sql files of the folders. Without it `sql_files_not_read` counts them.
    #[arg(long)]
    include_sql: bool,
}

impl FileArgs {
    /// The paths to edit: `--path` values plus the SQL argument when it names a file or folder.
    /// `None` when the arguments describe SQL text. `for_text` names the flags that text takes.
    fn resolve(
        self,
        sql: &str,
        for_text: &[&str],
    ) -> Result<Option<kumosql_api::FileOptions>, CliError> {
        let mut paths = self.path;
        if !sql.contains(['\n', '\0'])
            && sql != "-"
            && !sql.is_empty()
            && std::path::Path::new(sql).exists()
        {
            paths.insert(0, PathBuf::from(sql));
        }
        if paths.is_empty() {
            let given = [
                ("--write", self.write),
                ("--check", self.check),
                ("--sqlfluff", self.sqlfluff.is_some()),
                ("--include-sql", self.include_sql),
            ];
            if let Some((flag, _)) = given
                .iter()
                .find(|(flag, given)| *given && !for_text.contains(flag))
            {
                return Err(bad_args(&format!("{flag} needs a file or folder")));
            }
            return Ok(None);
        }
        Ok(Some(kumosql_api::FileOptions {
            paths,
            sqlfluff: self.sqlfluff,
            write: self.write,
            check: self.check,
            include_sql: self.include_sql,
        }))
    }
}

#[derive(Args, Debug)]
struct Pair {
    /// First SQL or SQLX query. Use - on either side for stdin.
    left: String,
    /// Second SQL or SQLX query.
    right: String,
    #[command(flatten)]
    ties: TieArgs,
    #[command(flatten)]
    output: SqlOutput,
}

/// Options for `reconciliation_sql`: one snapshot, a business key, a numeric tolerance. Without
/// them the SQL is unchanged.
#[derive(Args, Debug, Default)]
struct ReconcileArgs {
    /// Read every base table of reconciliation_sql FOR SYSTEM_TIME AS OF one timestamp: a
    /// timestamp (2026-01-31 or 2026-01-31 10:00:00 UTC), auto (CURRENT_TIMESTAMP(), one value
    /// per statement) or @as_of (a query parameter you bind).
    #[arg(long, value_name = "TIMESTAMP|auto|@as_of")]
    as_of: Option<String>,
    /// Business key column(s), comma-separated: reconciliation_sql then joins the two sides on
    /// the key and reports missing, duplicate, NULL-key and per-column differences.
    #[arg(long = "key", value_delimiter = ',', value_name = "COLUMNS")]
    reconcile_key: Vec<String>,
    /// Tolerance for FLOAT64 and NUMERIC columns (needs --key): abs:VALUE, rel:VALUE or a bare
    /// absolute VALUE, e.g. rel:1e-6. Columns of unknown type are compared exactly.
    #[arg(long, value_name = "abs:V|rel:V")]
    float_tolerance: Option<String>,
    /// A YAML or JSON file of accepted differences (default: `known_differences` of
    /// kumosql.yaml). A pair that differs only inside its entries is `known_difference`; the
    /// entry ids are in the report. Anything outside an entry still fails.
    #[arg(long, value_name = "FILE")]
    known_differences: Option<PathBuf>,
    /// The name of the old model, which entries with `models` are matched against.
    #[arg(long, value_name = "NAME")]
    old_model: Option<String>,
    /// The name of the new model, which entries with `models` are matched against.
    #[arg(long, value_name = "NAME")]
    new_model: Option<String>,
}

/// `semantic-parity`: take the two sides from models of a project.
#[derive(Args, Debug)]
struct ParityModelArgs {
    /// The new model, by name (its key, or a unique trailing part such as `schema.name`).
    /// `ref()` is resolved from the project graph; the resolved SQL and file of both sides are
    /// in the output as `left` and `right`. Give no SQL arguments.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["star"])]
    model: Option<String>,
    /// The model --model replaces, in the same project (or, with --base, in the base state when it
    /// was renamed). Without it --base and/or --head name the two states of --model.
    #[arg(long, value_name = "NAME", requires = "model")]
    replaces: Option<String>,
    /// The project folder --model is read from (default: the config's project_dir, else the
    /// current folder).
    #[arg(long, value_name = "DIR", requires = "model")]
    project: Option<PathBuf>,
    /// Read the old model from this project state: a folder or a git revision (`origin/main`,
    /// `HEAD~2`, a tag, a commit id; `git:<name>` forces a revision). Only committed files are
    /// read, with `git` as a read-only subprocess; nothing is fetched or written.
    #[arg(long, value_name = "DIR_OR_REV", requires = "model")]
    base: Option<PathBuf>,
    /// Read the new model from this project state (default: the project folder).
    #[arg(long, value_name = "DIR_OR_REV", requires = "model")]
    head: Option<PathBuf>,
    /// A folder inside the git repository that revisions are read from (default: the folder
    /// side, else the current folder).
    #[arg(long, value_name = "DIR", requires = "model")]
    repo: Option<PathBuf>,
    #[command(flatten)]
    compiled: CompiledArg,
    /// Fold these models of the old side into its query as WITH tables so both sides read the
    /// same tables (comma-separated or repeated; `all` is every model only the old side reads).
    /// Only plain tables and views are folded; an incremental table, a model with pre or post
    /// operations or one with a nondeterministic query is refused.
    #[arg(long, value_name = "NAMES", value_delimiter = ',', requires = "model")]
    inline_left: Vec<String>,
    /// As --inline-left, for the new side.
    #[arg(long, value_name = "NAMES", value_delimiter = ',', requires = "model")]
    inline_right: Vec<String>,
}

impl ParityModelArgs {
    fn selection(
        self,
        config: Option<&LoadedConfig>,
        has_sql: bool,
    ) -> Result<Option<kumosql_api::ModelSelection>, CliError> {
        let Some(model) = self.model else {
            return Ok(None);
        };
        if has_sql {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--model takes the two sides from the project: give no SQL arguments",
            ));
        }
        let project = self.project.or_else(|| {
            let config = config?;
            let dir = config.settings.project_dir.as_ref()?;
            Some(config.resolve_path(dir))
        });
        let compiled = self.compiled.compiled.or_else(|| {
            let config = config?;
            let file = config.settings.compiled.as_ref()?;
            Some(config.resolve_path(file))
        });
        Ok(Some(kumosql_api::ModelSelection {
            model,
            replaces: self.replaces,
            project,
            base: self.base,
            head: self.head,
            repo: self.repo,
            compiled,
            inline_left: self.inline_left,
            inline_right: self.inline_right,
        }))
    }
}

impl ReconcileArgs {
    fn flags(self) -> kumosql_api::ReconcileFlags {
        kumosql_api::ReconcileFlags {
            as_of: self.as_of,
            key: self.reconcile_key,
            float_tolerance: self.float_tolerance,
            known_differences: self.known_differences,
            old_model: self.old_model,
            new_model: self.new_model,
        }
    }
}

#[derive(Subcommand, Debug)]
enum CacheAction {
    /// Empty the analysis cache folder: remove the entries the cache wrote and nothing else.
    ///
    /// The folder is --cache-dir, else the per-user default. A folder that is not empty and holds
    /// no cache marker file is refused, so a mistyped folder loses nothing.
    Clear {
        #[command(flatten)]
        output: SqlOutput,
    },
}

#[derive(Args, Debug)]
struct SqlOutput {
    /// Run offline (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

fn inputs(left: String, right: String) -> Result<(String, String), CliError> {
    if left == "-" && right == "-" {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "only one query can use stdin",
        ));
    }
    Ok((read_sql(left)?, read_sql(right)?))
}

fn sql_or_file(value: String, role: &str) -> Result<String, CliError> {
    if value == "-" {
        return read_sql(value);
    }
    if !value.contains('\n') && !value.contains('\0') {
        let path = std::path::Path::new(&value);
        if path.is_file() {
            return kumosql_api::fs_paths::read_to_string(path).map_err(|_| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| role.to_string());
                CliError::new(
                    ErrorKind::NotReadable,
                    format!("cannot read the {role} {name} as UTF-8"),
                )
            });
        }
    }
    Ok(value)
}

/// Reserve stdin before reading any input, including when Malloy has a subcommand.
fn stdin_schema(command: &mut Cmd) -> Result<Option<String>, Output> {
    let (schema, pretty, in_use) = match command {
        Cmd::Actions { common, .. }
        | Cmd::CheckMalloy { common, .. }
        | Cmd::RepeatedWork { common, .. }
        | Cmd::InferSchema { common, .. }
        | Cmd::Transforms { common, .. }
        | Cmd::Untangle { common, .. }
        | Cmd::Facts { common, .. }
        | Cmd::Assertions { common, .. }
        | Cmd::Replay { common, .. }
        | Cmd::Checks { common, .. } => (&mut common.schema, common.pretty, false),
        Cmd::Serve { common, input, .. } => (&mut common.schema, common.pretty, input.uses_stdin()),
        Cmd::Malloy(args) => match &mut args.sub {
            Some(MalloySub::Resolve { common, input, .. }) => {
                (&mut common.schema, common.pretty, input.uses_stdin())
            }
            None => (
                &mut args.common.schema,
                args.common.pretty,
                args.input.uses_stdin(),
            ),
        },
        Cmd::Containment {
            common,
            profiles,
            values,
            ..
        } => (
            &mut common.schema,
            common.pretty,
            *values || profiles.as_deref() == Some(std::path::Path::new("-")),
        ),
        Cmd::Fix {
            query,
            schema,
            files,
            ..
        } => (
            schema,
            query.output.pretty,
            query.sql == "-" && files.path.is_empty(),
        ),
        Cmd::Rewrite { query, schema, .. } => {
            (&mut schema.schema, query.output.pretty, query.sql == "-")
        }
        Cmd::QueryContainment { pair, schema, .. } => (
            &mut schema.schema,
            pair.output.pretty,
            pair.left == "-" || pair.right == "-",
        ),
        Cmd::Prove {
            pair,
            schema,
            terms,
            ..
        } => (
            &mut schema.schema,
            pair.output.pretty,
            pair.left == "-" || pair.right == "-" || terms.reads_stdin(),
        ),
        Cmd::SemanticParity {
            legacy_sql,
            replacement_sql,
            schema,
            output,
            ..
        } => (
            &mut schema.schema,
            output.pretty,
            legacy_sql.as_deref() == Some("-") || replacement_sql.as_deref() == Some("-"),
        ),
        Cmd::Lineage {
            sql,
            project,
            compiled_graph,
            schema,
            output,
            ..
        } => (
            schema,
            output.pretty,
            project.is_none()
                && compiled_graph.is_none()
                && sql.as_deref().is_none_or(|sql| sql == "-"),
        ),
        Cmd::Local(local) => match local.common_mut() {
            Some(common) => (&mut common.schema, common.pretty, false),
            None => return Ok(None),
        },
        Cmd::ParityCore(inner) => match inner.stdin_schema() {
            Some(info) => info,
            None => return Ok(None),
        },
        Cmd::ParityAnalysis(cmd) => {
            let in_use = cmd.stdin_in_use();
            match cmd.common_mut() {
                Some(common) => (&mut common.schema, common.pretty, in_use),
                None => return Ok(None),
            }
        }
        Cmd::ProjectReports(cmd) => {
            let in_use = cmd.stdin_in_use();
            let common = cmd.common_mut();
            (&mut common.schema, common.pretty, in_use)
        }
        Cmd::LocalData(_)
        | Cmd::SqlxConfig(_)
        | Cmd::Schedules(_)
        | Cmd::ScriptLineage(_)
        | Cmd::QueryTools(_)
        | Cmd::TypeTools(_)
        | Cmd::ContractsWithdraw(_)
        | Cmd::AsofCheck(_)
        | Cmd::Workbook(_)
        | Cmd::Notebook(_)
        | Cmd::AssetIndex(_)
        | Cmd::RenameAsset(_)
        | Cmd::ReportDependencies(_) => return Ok(None),
        Cmd::Equivalence(cmd) => match cmd.common_mut() {
            Some(common) => (&mut common.schema, common.pretty, false),
            None => return Ok(None),
        },
        Cmd::Metrics(args) => {
            let common = args.common_mut();
            (&mut common.schema, common.pretty, false)
        }
        Cmd::Baseline(args) => {
            let common = args.common_mut();
            (&mut common.schema, common.pretty, false)
        }
        #[cfg(feature = "lsp")]
        Cmd::Lsp => return Ok(None),
        Cmd::Format { .. }
        | Cmd::ToSqlx { .. }
        | Cmd::BusinessChecks { .. }
        | Cmd::CubePlan { .. }
        | Cmd::Config { .. }
        | Cmd::Cache { .. }
        | Cmd::Capabilities { .. }
        | Cmd::Usage { .. }
        | Cmd::Schema { .. } => return Ok(None),
    };
    if schema.as_deref() != Some(std::path::Path::new("-")) {
        return Ok(None);
    }
    if in_use {
        return Err(Output::error(
            &CliError::new(ErrorKind::BadArguments, "only one input may use stdin"),
            pretty,
        ));
    }
    *schema = None;
    kumosql_cli::read_schema_text(std::io::stdin().lock())
        .map(Some)
        .map_err(|error| Output::error(&error, pretty))
}

/// The request and `--pretty`.
fn parse_group_by(text: &str) -> Result<GroupBy, String> {
    text.parse()
}

/// The semantic-layer paths of `kumosql.yaml` (none without a file), as one resolver gives them
/// to every command ([`kumosql_cli::resolve_semantic`]).
fn semantic_paths(config: Option<&LoadedConfig>) -> kumosql_cli::SemanticPaths {
    kumosql_cli::resolve_semantic(config, &kumosql_cli::SemanticOverrides::default())
}

/// Whether `cube-plan` was given a flag of project-driven planning on the command line (not as a
/// default from kumosql.yaml): then an omitted REQUEST never reads standard input.
fn cube_plan_project_flags(matches: &clap::ArgMatches) -> bool {
    let Some(("cube-plan", sub)) = matches.subcommand() else {
        return false;
    };
    [
        "project",
        "existing_schema",
        "existing_name",
        "existing_tag",
        "emit_sqlx",
    ]
    .iter()
    .any(|id| sub.value_source(id) == Some(clap::parser::ValueSource::CommandLine))
}

fn request(
    command: Cmd,
    config: Option<&LoadedConfig>,
    cache_dir: Option<PathBuf>,
    cube_plan_flags: bool,
) -> Result<(Request, bool), CliError> {
    Ok(match command {
        #[cfg(feature = "lsp")]
        Cmd::Lsp => unreachable!("handled before JSON report dispatch"),
        Cmd::Actions {
            project_dir,
            compiled,
            common,
        } => (
            Request::Actions {
                project_dir,
                compiled: compiled.compiled,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Malloy(args) => match args.sub {
            Some(MalloySub::Resolve {
                first,
                fields,
                input,
                common,
            }) => {
                let schema = common.schema;
                let request = match input.input(false)? {
                    Some(input) => {
                        let source = first
                            .into_os_string()
                            .into_string()
                            .map_err(|_| bad_args("expected a UTF-8 source name"))?;
                        Request::MalloyText {
                            input,
                            operation: Operation::Resolve {
                                source,
                                paths: fields,
                            },
                            schema,
                        }
                    }
                    None => {
                        if fields.len() < 2 {
                            return Err(bad_args("give at least one field path to resolve"));
                        }
                        let mut paths = fields;
                        let source = paths.remove(0);
                        Request::MalloyResolve {
                            models_dir: first,
                            source,
                            paths,
                            schema,
                        }
                    }
                };
                (request, common.pretty)
            }
            None => {
                let schema = args.common.schema;
                let request = match args.input.input(args.models_dir.is_some())? {
                    Some(input) => Request::MalloyText {
                        input,
                        operation: Operation::Read,
                        schema,
                    },
                    None => Request::Malloy {
                        models_dir: args
                            .models_dir
                            .or_else(|| semantic_paths(config).models)
                            .ok_or_else(|| {
                                bad_args(
                                    "give MODELS_DIR, --text or --stdin (or set semantic.models in kumosql.yaml)",
                                )
                            })?,
                        schema,
                    },
                };
                (request, args.common.pretty)
            }
        },
        Cmd::Transforms {
            project_dir,
            table,
            compiled,
            common,
        } => (
            Request::Transforms {
                project_dir,
                table,
                compiled: compiled.compiled,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Untangle {
            project_dir,
            compiled,
            compare,
            repo,
            compare_compiled,
            usage,
            generated_tags,
            generated_paths,
            endpoint_models,
            generated_models,
            group_by,
            top,
            all,
            min_nodes,
            kinds,
            suppressions,
            today,
            cost,
            gates,
            render,
            common,
        } => (
            render.apply(Request::Untangle {
                project_dir,
                compiled: compiled.compiled,
                compare_dir: compare,
                compare_compiled,
                repo,
                usage,
                generated_tags,
                generated_paths,
                options: UntangleOptions {
                    group_by,
                    tag_groups: config
                        .map(|c| c.settings.tag_groups.clone())
                        .unwrap_or_default(),
                    score_weights: config
                        .map(|c| c.settings.score_weights.clone())
                        .unwrap_or_default(),
                    endpoint_models,
                    generated_models,
                    top: if all { Some(0) } else { top },
                    min_nodes,
                    kinds,
                    suppressions,
                    today,
                    cost: cost.options(),
                    gates: gates.gates(),
                },
                schema: common.schema,
            }),
            common.pretty,
        ),
        Cmd::CheckMalloy {
            path,
            project,
            compiled,
            models_root,
            knowledge,
            common,
        } => {
            let semantic = semantic_paths(config);
            let path = path.or_else(|| semantic.models.clone()).ok_or_else(|| {
                bad_args(
                    "give PATH, a .malloy file or folder (or set semantic.models in kumosql.yaml)",
                )
            })?;
            let models_root = models_root.or_else(|| semantic.models_root_for(&path));
            (
                Request::CheckMalloy {
                    path,
                    inputs: Box::new(kumosql_cli::McpCallInputs {
                        // a configured graph is one of the project
                        compiled: compiled.compiled.filter(|_| project.is_some()),
                        ..knowledge.inputs()
                    }),
                    project,
                    models_root,
                    schema: common.schema,
                },
                common.pretty,
            )
        }
        Cmd::Serve {
            run_file,
            input,
            target_sql,
            target,
            target_grain,
            project,
            compiled,
            models_root,
            equivalence,
            synthetic,
            seeds,
            timeout_seconds,
            common,
        } => {
            let schema = common.schema;
            let limits = kumosql_cli::ServeLimits {
                seeds,
                timeout_seconds: timeout_seconds
                    .map(kumosql_cli::FloatArg::from_f64)
                    .transpose()?,
            };
            if project.is_some() && target_sql.is_some() {
                return Err(bad_args(
                    "--project cannot be used with --target-sql (use --models-root to anchor imports)",
                ));
            }
            let target = match target {
                Some(t) => t,
                None if target_sql.is_some() => {
                    kumosql_cli::malloy_input::DEFAULT_SQL_TARGET.to_string()
                }
                None => {
                    return Err(bad_args(
                        "--target is required unless --target-sql is given",
                    ));
                }
            };
            let request = match input.input(run_file.is_some())? {
                Some(input) => {
                    if project.is_some() {
                        return Err(bad_args("--project requires a run file"));
                    }
                    if models_root.is_some() {
                        return Err(bad_args("--models-root requires a run file"));
                    }
                    Request::MalloyText {
                        input,
                        operation: Operation::Serve {
                            target,
                            target_sql,
                            target_grain,
                            equivalence,
                            synthetic,
                            limits,
                        },
                        schema,
                    }
                }
                None => {
                    let run_file =
                        run_file.ok_or_else(|| bad_args("give RUN_FILE, --text or --stdin"))?;
                    let models_root =
                        models_root.or_else(|| semantic_paths(config).models_root_for(&run_file));
                    match target_sql {
                        Some(target_sql) => Request::ServeSql {
                            run_file,
                            target,
                            target_sql,
                            target_grain,
                            models_root,
                            equivalence,
                            synthetic,
                            limits,
                            schema,
                        },
                        None => Request::Serve {
                            run_file,
                            target,
                            target_grain,
                            project,
                            compiled: compiled.compiled,
                            models_root,
                            equivalence,
                            synthetic,
                            limits,
                            schema,
                        },
                    }
                }
            };
            (request, common.pretty)
        }
        Cmd::Containment {
            profiles,
            a,
            b,
            values,
            common,
        } => {
            let pretty = common.pretty;
            let schema = common.schema;
            let stdin = || kumosql_cli::read_containment_json(std::io::stdin().lock());
            let request = match (values, profiles, a, b) {
                (true, None, None, None) => Request::ContainmentValues {
                    json: stdin()?,
                    schema,
                },
                (false, Some(path), Some(a), Some(b)) if path.as_os_str() == "-" => {
                    Request::ContainmentJson {
                        profiles: stdin()?,
                        a,
                        b,
                        schema,
                    }
                }
                (false, Some(profiles), Some(a), Some(b)) => Request::Containment {
                    profiles,
                    a,
                    b,
                    schema,
                },
                _ => unreachable!("clap enforces the containment argument groups"),
            };
            (request, pretty)
        }
        Cmd::Fix {
            query,
            rule,
            schema,
            unique_keys,
            files,
        } => {
            let unique_keys = unique_keys
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| bad_args("invalid unique keys"))?
                .unwrap_or_default();
            let request = match files.resolve(&query.sql, &[])? {
                Some(files) => Request::FixFiles {
                    files,
                    rules: rule,
                    schema,
                    unique_keys,
                },
                None => Request::Fix {
                    sql: read_sql(query.sql)?,
                    rules: rule,
                    schema,
                    unique_keys,
                },
            };
            (request, query.output.pretty)
        }
        Cmd::Format { query, files } => {
            let (sqlfluff, check) = (files.sqlfluff.clone(), files.check);
            let request = match files.resolve(&query.sql, &["--check", "--sqlfluff"])? {
                Some(files) => Request::FormatFiles { files },
                None => Request::Format {
                    sql: read_sql(query.sql)?,
                    sqlfluff,
                    check,
                },
            };
            (request, query.output.pretty)
        }
        Cmd::Rewrite {
            query,
            rule,
            schema,
            facts,
            contracts,
            admit,
            ties,
            congruence,
        } => (
            Request::Rewrite {
                sql: read_sql(query.sql)?,
                rules: rule,
                schema: schema.schema,
                facts: facts.map(kumosql_api::JsonInput::File),
                contracts,
                admit: admit.categories()?,
                same_tie_breaking: ties.same_tie_breaking,
                congruence: congruence.congruence,
            },
            query.output.pretty,
        ),
        Cmd::Prove {
            pair,
            contracts,
            schema,
            record,
            as_of,
            admission,
            assume_assertions,
            search,
            terms,
        } => {
            let admission = admission.policy()?;
            let terms = terms.read(pair.left == "-" || pair.right == "-")?;
            let (left, right) = inputs(pair.left, pair.right)?;
            (
                Request::ProveWithContracts {
                    contracts,
                    schema: schema.schema,
                    left,
                    right,
                    same_tie_breaking: pair.ties.same_tie_breaking,
                    record,
                    admission,
                    as_of,
                    assume_assertions,
                    search: search.bounds(),
                    terms,
                },
                pair.output.pretty,
            )
        }
        Cmd::Replay {
            record,
            contracts,
            common,
        } => (
            Request::Replay {
                record,
                contracts,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Lineage {
            sql,
            project,
            compiled_graph,
            jobs,
            procedures,
            schema,
            model,
            column,
            depth,
            summary,
            format,
            roots,
            table_statuses,
            writers,
            output,
        } => {
            let graph_only = model.is_some()
                || summary
                || format.is_some()
                || !roots.is_empty()
                || table_statuses
                || writers.is_some();
            let view = LineageView {
                model,
                column,
                depth,
                summary,
                format: format.unwrap_or_default(),
                roots,
                table_statuses,
                writers,
                procedures,
            };
            let request = match (project, compiled_graph) {
                (Some(project_dir), compiled_graph) => Request::ProjectLineage {
                    project_dir,
                    compiled_graph,
                    jobs,
                    schema,
                    view,
                },
                (None, Some(compiled_graph)) => Request::CompiledLineage {
                    compiled_graph,
                    jobs,
                    schema,
                    view,
                },
                (None, None) if graph_only => {
                    return Err(CliError::new(
                        ErrorKind::BadArguments,
                        "options about a graph, such as --model and --summary, need --project or --compiled-graph",
                    ));
                }
                (None, None) => Request::Lineage {
                    sql: read_sql(sql.unwrap_or_else(|| "-".into()))?,
                    schema,
                },
            };
            (request, output.pretty)
        }
        Cmd::QueryContainment {
            pair,
            set,
            terms,
            schema,
        } => {
            let terms = terms.terms()?;
            let (narrow, broad) = inputs(pair.left, pair.right)?;
            (
                Request::QueryContainment {
                    narrow,
                    broad,
                    set,
                    same_tie_breaking: pair.ties.same_tie_breaking,
                    terms,
                    schema: schema.schema,
                },
                pair.output.pretty,
            )
        }
        Cmd::Local(local) => local.request(),
        Cmd::ParityAnalysis(cmd) => {
            let (mut request, pretty) = cmd.request()?;
            if let Request::MetricCandidates { config: loaded, .. } = &mut request {
                *loaded = config.cloned();
            }
            (request, pretty)
        }
        Cmd::Baseline(args) => args.request(config)?,
        Cmd::Metrics(args) => {
            let (mut request, pretty) = args.request()?;
            if let Request::MetricConsistency { params, .. } = &mut request {
                params.candidates.config = config.map(|c| c.settings.metrics.clone());
            }
            (request, pretty)
        }
        Cmd::Facts {
            project_dir,
            compiled,
            common,
        } => (
            Request::Facts {
                project_dir,
                compiled: compiled.compiled,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Assertions {
            project_dir,
            documented_keys,
            contracts,
            compiled,
            common,
        } => (
            Request::Assertions {
                project_dir,
                compiled: compiled.compiled,
                documented_keys,
                contracts,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Checks {
            contracts,
            identity,
            tables,
            common,
        } => (
            Request::Checks {
                contracts,
                naming: kumosql_cli::CheckNaming { identity, tables },
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::ToSqlx {
            input,
            project,
            compiled,
            conventions,
            documented_keys,
            pretty,
            ..
        } => {
            let input = match input {
                Some(path) if path.as_os_str() != "-" => SqlInput::File(path),
                _ => SqlInput::Text(std::io::read_to_string(std::io::stdin().lock()).map_err(
                    |_| CliError::new(ErrorKind::BadInput, "standard input is not UTF-8 text"),
                )?),
            };
            let project = project.map(|project_dir| kumosql_cli::SqlxProjectInput {
                project_dir,
                compiled: compiled.compiled,
                conventions,
                documented_keys,
            });
            (Request::ToSqlx { input, project }, pretty)
        }
        Cmd::BusinessChecks { request, output } => {
            let request = if request.as_os_str() == "-" {
                Request::BusinessChecksJson {
                    json: kumosql_cli::read_business_checks_json(std::io::stdin().lock())?,
                }
            } else {
                Request::BusinessChecks { request }
            };
            (request, output.pretty)
        }
        Cmd::CubePlan {
            request,
            outputs,
            model,
            contracts,
            policy,
            cost,
            existing,
            output,
        } if !existing.from_models
            && (!outputs.is_empty()
                || (request.is_none() && !semantic_paths(config).output_specs.is_empty())) =>
        {
            // output-spec mode: --outputs, else (no REQUEST) the configured output specs
            let semantic = kumosql_cli::resolve_semantic(
                config,
                &kumosql_cli::SemanticOverrides {
                    models: model,
                    output_specs: outputs,
                    ..Default::default()
                },
            );
            (
                Request::CubePlanOutputSpecs {
                    request: request.filter(|r| r.as_os_str() != "-"),
                    outputs: semantic.output_specs,
                    model: semantic.models,
                    contracts,
                    policy,
                    cost: cost.options(),
                    existing: existing.options(),
                },
                output.pretty,
            )
        }
        Cmd::CubePlan {
            contracts,
            policy,
            cost,
            existing,
            output,
            ..
        } if existing.from_models => (
            Request::CubePlanModels {
                contracts,
                policy,
                cost: cost.options(),
                existing: existing.options(),
            },
            output.pretty,
        ),
        Cmd::CubePlan {
            request,
            outputs: _,
            model,
            contracts,
            policy,
            cost,
            existing,
            output,
        } => {
            if model.is_some() {
                return Err(bad_args(
                    "--model needs --outputs (or semantic.output_specs in kumosql.yaml)",
                ));
            }
            let request = match request {
                Some(request) => request,
                None if cube_plan_flags || std::io::stdin().is_terminal() => {
                    return Err(bad_args(
                        "give REQUEST (a cube-plan request file, or - to read one from standard input), --project with --from-models, or --outputs with --model (or semantic.output_specs and semantic.models in kumosql.yaml)",
                    ));
                }
                None => PathBuf::from("-"),
            };
            let request = if request.as_os_str() == "-" {
                Request::CubePlanJson {
                    json: kumosql_cli::read_cube_plan_json(std::io::stdin().lock())?,
                    contracts,
                    policy,
                    cost: cost.clone().options(),
                    existing: existing.options(),
                }
            } else {
                Request::CubePlan {
                    request,
                    contracts,
                    policy,
                    cost: cost.options(),
                    existing: existing.options(),
                }
            };
            (request, output.pretty)
        }
        Cmd::SemanticParity {
            legacy_sql,
            replacement_sql,
            models,
            columns,
            star,
            workbook,
            contracts,
            now,
            schema,
            ties,
            congruence,
            admission,
            reconcile,
            output,
        } => {
            let admission = admission.policy()?;
            let TieArgs { same_tie_breaking } = ties;
            let kumosql_api::CongruenceArgs {
                congruence,
                shared_choice,
            } = congruence.options();
            if legacy_sql.as_deref() == Some("-") && replacement_sql.as_deref() == Some("-") {
                return Err(CliError::new(
                    ErrorKind::BadArguments,
                    "only one query can use stdin",
                ));
            }
            let models =
                (*models).selection(config, legacy_sql.is_some() || replacement_sql.is_some())?;
            let legacy_sql = legacy_sql
                .map(|s| sql_or_file(s, "legacy SQL file"))
                .transpose()?
                .unwrap_or_default();
            let replacement_sql = replacement_sql
                .map(|s| sql_or_file(s, "replacement SQL file"))
                .transpose()?;
            (
                Request::SemanticParity {
                    legacy_sql,
                    replacement_sql,
                    columns,
                    star,
                    workbook,
                    contracts,
                    schema: schema.schema,
                    same_tie_breaking,
                    congruence,
                    shared_choice,
                    admission,
                    reconcile: reconcile.flags(),
                    models,
                    now,
                },
                output.pretty,
            )
        }
        Cmd::InferSchema {
            project_dir,
            compiled,
            common,
        } => (
            Request::InferSchema {
                project_dir,
                compiled: compiled.compiled,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::RepeatedWork {
            project_dir,
            min_nodes,
            similarity,
            min_readers,
            jobs,
            compiled,
            common,
        } => (
            Request::RepeatedWork {
                project_dir,
                compiled: compiled.compiled,
                min_nodes,
                similarity: kumosql_cli::FloatArg::from_f64(similarity)?,
                min_readers,
                jobs: jobs.args(),
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Usage { files, output } => (Request::Usage { files }, output.pretty),
        Cmd::Capabilities { output } => (
            Request::Capabilities {
                features: compiled_features(),
            },
            output.pretty,
        ),
        Cmd::Cache {
            action: CacheAction::Clear { output },
        } => (Request::CacheClear { dir: cache_dir }, output.pretty),
        Cmd::ParityCore(inner) => inner.request()?,
        Cmd::ProjectReports(inner) => inner.request()?,
        Cmd::Equivalence(inner) => inner.request()?,
        Cmd::LocalData(inner) => inner.request()?,
        Cmd::SqlxConfig(inner) => inner.request(),
        Cmd::Schedules(inner) => inner.request(),
        Cmd::ScriptLineage(inner) => inner.request()?,
        Cmd::QueryTools(inner) => inner.request()?,
        Cmd::TypeTools(inner) => inner.request()?,
        Cmd::ContractsWithdraw(inner) => inner.request()?,
        Cmd::AsofCheck(inner) => inner.request(),
        Cmd::Workbook(inner) => inner.request(),
        Cmd::Notebook(inner) => inner.request(),
        Cmd::AssetIndex(inner) => inner.request(),
        Cmd::RenameAsset(inner) => inner.request()?,
        Cmd::ReportDependencies(inner) => inner.request(),
        Cmd::Config {
            project_dir,
            schema,
            usage,
            compiled_graph,
            explain,
            pretty,
            ..
        } => (
            Request::Config {
                config: config.cloned(),
                overrides: ConfigOverrides {
                    project_dir,
                    compiled: compiled_graph,
                    schema,
                    usage,
                },
                explain,
            },
            pretty,
        ),
        Cmd::Schema { command } => (Request::Schema { command }, false),
    })
}

/// The optional Cargo features this binary was built with.
fn compiled_features() -> Vec<String> {
    let mut features = Vec::new();
    if cfg!(feature = "lsp") {
        features.push("lsp".to_string());
    }
    features
}

fn emit(output: &Output) -> ExitCode {
    {
        let mut stdout = std::io::stdout().lock();
        // A closed pipe (`kumosql ... | head`) is not an error worth reporting.
        let _ = stdout.write_all(output.stdout.as_bytes());
        let _ = stdout.flush();
    }
    if let Some(line) = &output.stderr {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
    if output.exit_code == kumosql_cli::EXIT_INTERNAL {
        report_panic_location();
    }
    ExitCode::from(u8::try_from(output.exit_code).unwrap_or(1))
}

/// The source location of the panic behind an internal error, if one was recorded: one line on
/// stderr, without the panic's message.
fn report_panic_location() {
    if let Some(line) = kumosql_cli::panic_report::take_location() {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
}

/// The stack of the thread that parses the arguments. Building the parser for every command
/// needs more than the 1 MiB main-thread stack Windows gives a process; the request itself runs
/// on its own, larger stack in the library.
const CLI_STACK_BYTES: usize = 32 * 1024 * 1024;

fn main() -> ExitCode {
    // A panic message could quote what was being read; the library turns a panic into an
    // `internal` error document instead, and only the panic's source location is printed
    // (`KUMOSQL_DEBUG_PANIC=1` keeps the default hook).
    kumosql_cli::panic_report::install();
    match std::thread::Builder::new()
        .name("kumosql".into())
        .stack_size(CLI_STACK_BYTES)
        .spawn(cli_main)
    {
        Ok(handle) => handle.join().unwrap_or_else(|_| {
            report_panic_location();
            ExitCode::from(1)
        }),
        Err(_) => {
            let _ = writeln!(
                std::io::stderr().lock(),
                "kumosql: could not start the command thread"
            );
            ExitCode::from(1)
        }
    }
}

/// The analysis cache this run uses, if any: off unless `--cache`, `--cache-dir` or `cache: true`
/// of kumosql.yaml asks for it, and `--no-cache` beats all three.
fn analysis_cache(
    cache: bool,
    no_cache: bool,
    dir: Option<PathBuf>,
    config: Option<&LoadedConfig>,
) -> Option<std::sync::Arc<AnalysisCache>> {
    if no_cache {
        return None;
    }
    let on = cache || dir.is_some() || config.is_some_and(|c| c.settings.cache == Some(true));
    on.then(|| AnalysisCache::new(dir.unwrap_or_else(kumosql_cli::analysis_cache::default_dir)))
}

/// Build a deterministic error message from clap error metadata without ever
/// echoing user-supplied tokens (`e.render()`, `InvalidValue`,
/// `InvalidSubcommand`, or unknown-flag names).
fn sanitize_clap_error(e: &clap::Error, first_arg: Option<&std::ffi::OsString>) -> String {
    let sensitive_cmd = first_arg
        .and_then(|a| a.to_str())
        .and_then(Command::from_name)
        .is_some_and(Command::takes_sensitive_inline_input);
    // these kinds are told from the definitions of the arguments alone (see `defined_args`)
    let from_definitions = matches!(
        e.kind(),
        ClapErrorKind::MissingRequiredArgument
            | ClapErrorKind::ValueValidation
            | ClapErrorKind::ArgumentConflict
    );
    if sensitive_cmd && !from_definitions {
        return "invalid query arguments".to_string();
    }
    match e.kind() {
        ClapErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "a command is required".to_string()
        }
        ClapErrorKind::InvalidSubcommand => "unrecognized command".to_string(),
        ClapErrorKind::MissingSubcommand => "a subcommand is required".to_string(),
        ClapErrorKind::UnknownArgument => "unknown argument".to_string(),
        ClapErrorKind::InvalidValue => {
            if let Some(ContextValue::Strings(valid)) = e.get(ContextKind::ValidValue) {
                if !valid.is_empty() {
                    return format!("invalid value (possible values: {})", valid.join(", "));
                }
            }
            "invalid value".to_string()
        }
        ClapErrorKind::ValueValidation => match defined_args(e) {
            Some(args) => format!("invalid value for {args}"),
            None => "invalid value for argument".to_string(),
        },
        ClapErrorKind::WrongNumberOfValues
        | ClapErrorKind::TooManyValues
        | ClapErrorKind::TooFewValues => "wrong number of values for argument".to_string(),
        ClapErrorKind::NoEquals => "expected '=' for argument value".to_string(),
        ClapErrorKind::ArgumentConflict => {
            let prior = match e.get(ContextKind::PriorArg) {
                Some(ContextValue::String(arg)) => vec![arg.clone()],
                Some(ContextValue::Strings(args)) => args.clone(),
                _ => Vec::new(),
            };
            let named: Vec<String> = defined_args(e).into_iter().chain(prior).collect();
            if named.is_empty() {
                "conflicting arguments".to_string()
            } else {
                format!("conflicting arguments: {}", named.join(", "))
            }
        }
        ClapErrorKind::MissingRequiredArgument => match defined_args(e) {
            Some(args) => format!("missing required argument: {args}"),
            None => "missing required argument".to_string(),
        },
        _ => "invalid arguments".to_string(),
    }
}

/// The argument an error is about, as the command defines it (`--project <PROJECT>`,
/// `<PROJECT_DIR>`). For a missing argument, a rejected value and a conflict clap fills this from
/// the definition, never from what was typed, so it cannot echo user input. Other error kinds are
/// not read: for an unknown argument it would be the typed token.
fn defined_args(e: &clap::Error) -> Option<String> {
    match e.get(ContextKind::InvalidArg)? {
        ContextValue::String(arg) => Some(arg.clone()),
        ContextValue::Strings(args) if !args.is_empty() => Some(args.join(", ")),
        _ => None,
    }
}

fn cli_main() -> ExitCode {
    // kumosql.yaml first: its values become the defaults of the arguments.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let (explicit, no_config) = config_args::scan_flags(&args);
    let loaded = config_args::load(explicit.as_deref(), no_config);
    let parser = contract_clock::add(project_definitions::add(Cli::command()));
    let parser = proof_project::add(parser);
    let mut parser = proof_limit::add(parser);
    if let Ok(Some(config)) = &loaded {
        parser = config_args::apply(parser, config);
    }
    let parsed = parser.try_get_matches_from(&args).and_then(|matches| {
        let given = (
            cube_plan_project_flags(&matches),
            Definitions::given(&matches),
            proof_limit::given(&matches),
            contract_clock::given(&matches),
            proof_project::given(&matches),
        );
        Cli::from_arg_matches(&matches).map(|cli| (cli, given))
    });
    let (mut cli, given) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            if matches!(
                e.kind(),
                ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion
            ) {
                let _ = e.print();
                return ExitCode::SUCCESS;
            }
            let emit = if mcp_serve_args::requested(&args) {
                mcp_serve_args::refuse
            } else {
                emit
            };
            if let Err(error) = &loaded {
                // A broken config file is the first thing to fix.
                let pretty = std::env::args_os().any(|a| a == "--pretty");
                return emit(&Output::error(error, pretty));
            }
            let pretty = std::env::args_os().any(|a| a == "--pretty");
            let first_arg = config_args::command_arg(&args);
            let message = sanitize_clap_error(&e, first_arg.as_ref());
            let error = CliError::new(
                ErrorKind::BadArguments,
                format!("{message} (see kumosql --help)"),
            );
            return emit(&Output::error(&error, pretty));
        }
    };
    let (cube_plan_flags, definitions, proof_limit, contracts_now, proof_project) = given;
    #[cfg(feature = "lsp")]
    if matches!(cli.command, Cmd::Lsp) {
        return match kumosql_cli::lsp::serve(std::io::stdin().lock(), std::io::stdout()) {
            Ok(true) => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }
    if let Cmd::Local(local_args::Local::Mcp(local_args::Mcp::Serve(serve))) = cli.command {
        let config = match loaded {
            Ok(config) => config,
            Err(error) => return mcp_serve_args::refuse(&Output::error(&error, false)),
        };
        let wanted = cli.cache
            || cli.cache_dir.is_some()
            || config
                .as_ref()
                .is_some_and(|c| c.settings.cache == Some(true));
        let cache = (wanted && !cli.no_cache).then_some(cli.cache_dir);
        return serve.run(config.as_ref(), cache, definitions);
    }
    let pretty_flag = std::env::args_os().any(|a| a == "--pretty");
    // A schema or an LSP session reads no project, so the file is not read for them.
    let uses_config = !matches!(cli.command, Cmd::Schema { .. });
    let config = match loaded {
        Ok(config) if uses_config => config,
        Ok(_) => None,
        Err(error) if uses_config => return emit(&Output::error(&error, pretty_flag)),
        Err(_) => None,
    };
    if let (
        Some(config),
        Cmd::Lineage {
            sql,
            compiled_graph,
            ..
        },
    ) = (&config, &mut cli.command)
    {
        // Without a query or a graph, the file's compiled graph is the input (pass - to read a
        // query from stdin instead).
        if let (None, None, Some(compiled)) = (&sql, &compiled_graph, &config.settings.compiled) {
            *compiled_graph = Some(config.resolve_path(compiled));
        }
    }
    let schema = match stdin_schema(&mut cli.command) {
        Ok(schema) => schema,
        Err(output) => return emit(&output),
    };
    let cache = analysis_cache(
        cli.cache,
        cli.no_cache,
        cli.cache_dir.clone(),
        config.as_ref(),
    );
    let definitions = definitions.or_configured(config.as_ref());
    let proof_timeout_seconds = match proof_limit.transpose() {
        Ok(limit) => limit,
        Err(error) => return emit(&Output::error(&error, pretty_flag)),
    };
    match request(cli.command, config.as_ref(), cli.cache_dir, cube_plan_flags) {
        Ok((request, pretty)) => {
            let options = RunOptions {
                ignore: config
                    .as_ref()
                    .map(|c| c.settings.ignore.clone())
                    .unwrap_or_default(),
                malloy_ignore: config
                    .as_ref()
                    .map(|c| c.settings.effective_malloy_ignore())
                    .unwrap_or_default(),
                generated_marker: config
                    .as_ref()
                    .and_then(|c| c.settings.generated_marker.clone()),
                generated_header_lines: config
                    .as_ref()
                    .and_then(|c| c.settings.generated_header_lines),
                cache: cache.clone(),
                semantic: semantic_paths(config.as_ref()),
                functions: definitions.functions,
                views: definitions.views,
                known_lineage: definitions.known_lineage,
                metrics: config
                    .as_ref()
                    .map(|c| c.settings.metrics.clone())
                    .unwrap_or_default(),
                proof_timeout_seconds,
                contracts_now,
                proof_project,
            };
            let output = run_with_options(&request, pretty, schema.as_deref(), &options);
            if let Some(cache) = &cache {
                // what the cache did goes to stderr: the document is the same with or without it
                let stats = cache.stats();
                if !stats.is_empty() {
                    let _ = writeln!(std::io::stderr().lock(), "{}", stats.summary());
                }
            }
            emit(&match &config {
                Some(config) => attach_config_ref(output, &config.reference, pretty),
                None => output,
            })
        }
        Err(error) => emit(&Output::error(
            &error,
            std::env::args_os().any(|a| a == "--pretty"),
        )),
    }
}
