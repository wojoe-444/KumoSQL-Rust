//! Argument parsing for the checks that read rows: `data-profile`, `key-check`, `reconcile`,
//! `rules-check`, `compare-outputs` and `audit-columns`; and for `profile-sql`, which writes the
//! queries of `data-profile`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    default_profiles_dir, CliError, CompareOutputsArgs, ContractsCheckArgs, DataProfileArgs,
    ErrorKind, FloatArg, KeyCheckArgs, LocalDataRequest, LocalTables, OutputResults,
    ProfileSqlArgs, ReconcileArgs, ReconcileSides, Request, RulesCheckArgs,
};

#[derive(Debug, Args)]
pub struct Printed {
    /// Read local files only (the only mode: this binary has no warehouse access).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

/// What a profile covers.
#[derive(Debug, Args)]
pub struct ProfileScope {
    /// Only these columns (repeatable or comma-separated).
    #[arg(long = "column", value_name = "COLUMN")]
    columns: Vec<String>,
    /// Leave these columns out (repeatable or comma-separated).
    #[arg(long, value_name = "COLUMN")]
    exclude: Vec<String>,
    /// Profile a random share of the rows (above 0, at most 100).
    #[arg(long, value_name = "PERCENT")]
    sample_percent: Option<f64>,
    /// One SQL condition applied to the rows first, e.g. "status = 'open'".
    #[arg(long = "where", value_name = "CONDITION")]
    row_filter: Option<String>,
    /// Most common values listed per column (0 to 50).
    #[arg(long, value_name = "N", default_value_t = 10)]
    top_values: usize,
    /// Leave out the minimum and maximum of text columns and the most common values.
    #[arg(long)]
    no_values: bool,
    /// Profile at most this many columns.
    #[arg(long, value_name = "N", default_value_t = 500)]
    max_columns: usize,
}

/// A local DuckDB database in place of data files.
#[derive(Debug, Args)]
pub struct DuckDb {
    /// Read the tables of this DuckDB database file, opened read-only, instead of data files.
    /// Runs the DuckDB command-line program, which you install yourself.
    #[arg(long, value_name = "FILE")]
    duckdb: Option<PathBuf>,
    /// The DuckDB program (default: KUMOSQL_DUCKDB_CLI, else duckdb on PATH).
    #[arg(long, value_name = "PROGRAM", requires = "duckdb")]
    duckdb_cli: Option<PathBuf>,
    /// Stop a DuckDB query after this many seconds (default 600).
    #[arg(long, value_name = "SECONDS", requires = "duckdb")]
    duckdb_timeout: Option<f64>,
}

/// Rows a warehouse already returned.
#[derive(Debug, Args)]
pub struct Saved {
    /// Run nothing: read what a warehouse returned for the query that `profile-sql`,
    /// `key-check-sql` or `reconcile-sql` wrote with the same options. A .csv, .tsv, .json or
    /// .jsonl file per query, or a folder of them; repeatable. Name the tables as in --schema.
    #[arg(
        long,
        value_name = "FILE",
        requires = "schema",
        conflicts_with = "duckdb"
    )]
    results: Vec<PathBuf>,
    /// With --results: the columns and types of the tables. Same formats as `prove --schema`.
    #[arg(long, value_name = "FILE", requires = "results")]
    schema: Option<PathBuf>,
}

impl Saved {
    fn beside(self, from: LocalTables) -> LocalTables {
        LocalTables {
            results: self.results,
            schema: self.schema,
            ..from
        }
    }
}

impl DuckDb {
    fn tables(self, tables: Vec<String>) -> Result<LocalTables, CliError> {
        Ok(LocalTables {
            results: Vec::new(),
            schema: None,
            tables,
            duckdb: self.duckdb,
            duckdb_cli: self.duckdb_cli,
            duckdb_timeout: self.duckdb_timeout.map(FloatArg::from_f64).transpose()?,
        })
    }
}

/// Where the rows of a check are.
#[derive(Debug, Args)]
pub struct Rows {
    /// Load a data file as table NAME, for a query or a side to name; repeatable.
    #[arg(long = "table", value_name = "NAME=FILE", conflicts_with = "duckdb")]
    tables: Vec<String>,
    #[command(flatten)]
    duckdb: DuckDb,
}

impl Rows {
    fn tables(self) -> Result<LocalTables, CliError> {
        self.duckdb.tables(self.tables)
    }
}

/// The two sides of a reconciliation.
#[derive(Debug, Args)]
pub struct Sides {
    /// A data file (.csv, .tsv, .json, .jsonl), a table (of --table, --duckdb or --schema), a .sql
    /// file or a SELECT query.
    #[arg(long, value_name = "LEFT")]
    left: String,
    /// The other side, given the same way.
    #[arg(long, value_name = "RIGHT")]
    right: String,
    /// Key column or left_col=right_col (repeatable or comma-separated).
    #[arg(long = "key", required = true)]
    keys: Vec<String>,
    #[command(flatten)]
    rows: Rows,
    #[command(flatten)]
    saved: Saved,
    /// Columns that are not compared (repeatable or comma-separated).
    #[arg(long = "ignore")]
    ignore: Vec<String>,
    /// Which left column is which right column: a .json, .yml or .yaml crosswalk file, or `saved`
    /// for the entries of `kumosql equivalence`.
    #[arg(long, value_name = "FILE|saved")]
    map: Option<String>,
    /// The folder --map saved reads (default: the KumoSQL data folder).
    #[arg(long, value_name = "DIR", requires = "map")]
    data_dir: Option<PathBuf>,
    /// Absolute tolerance for floating-point columns.
    #[arg(long, default_value_t = 1e-12)]
    float_tolerance: f64,
    /// Relative tolerance for floating-point columns.
    #[arg(long, default_value_t = 1e-9)]
    float_relative: f64,
    /// Per-column tolerance, e.g. "amount=0.01,rate=0:1e-6,score=exact".
    #[arg(long)]
    tolerance: Option<String>,
}

impl Sides {
    fn args(self) -> Result<ReconcileSides, CliError> {
        Ok(ReconcileSides {
            left: self.left,
            right: self.right,
            keys: self.keys,
            from: self.saved.beside(self.rows.tables()?),
            ignore: self.ignore,
            map: self.map,
            data_dir: self.data_dir,
            float_tolerance: FloatArg::from_f64(self.float_tolerance)?,
            float_relative: FloatArg::from_f64(self.float_relative)?,
            tolerance: self.tolerance,
        })
    }
}

/// The gate `key-check --fail-on` knows.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum KeyGate {
    /// The key repeats, has a NULL, or the join fans out.
    Problems,
}

/// The gates `contracts-check --fail-on` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ContractGate {
    /// A contract does not hold.
    Violated,
    /// A contract was not checked.
    NotChecked,
}

/// The gate `reconcile --fail-on` knows.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RowGate {
    /// A row is neither matched nor explained.
    Unexplained,
}

/// The gate `rules-check --fail-on` knows.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RuleGate {
    /// A rule explains nothing, or far more than when it was verified.
    Flagged,
}

/// The gate `compare-outputs --fail-on` knows.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum OutputGate {
    /// A table differs, is missing on one side or has incomplete results.
    Difference,
}

#[derive(Debug, Subcommand)]
pub enum LocalData {
    /// Profile data files: rows and, per column, nulls, distinct values, range and common values.
    ///
    /// The output is what `kumosql containment` reads. It holds values of the data; --no-values
    /// leaves out those of text columns and the most common ones.
    DataProfile {
        /// Data files (.csv, .tsv, .json, .jsonl), each FILE or NAME=FILE to name its table, or
        /// with --duckdb, tables of the database; with --results, one table of --schema.
        #[arg(value_name = "FILE", required = true)]
        tables: Vec<String>,
        #[command(flatten)]
        duckdb: DuckDb,
        #[command(flatten)]
        saved: Saved,
        /// The queries of --results were written by `profile-sql --approximate`.
        #[arg(long, requires = "results")]
        approximate: bool,
        #[command(flatten)]
        scope: ProfileScope,
        /// Save each profile as TABLE.json in the profile folder, which `kumosql mcp serve` reads.
        #[arg(long)]
        save: bool,
        /// The profile folder (default: data-profiles in the KumoSQL data folder).
        #[arg(long, value_name = "DIR", requires = "save")]
        profiles: Option<PathBuf>,
        /// Add a Markdown summary of the profiles as `markdown`.
        #[arg(long)]
        markdown: bool,
        #[command(flatten)]
        output: Printed,
    },
    /// Write the queries of `data-profile` for a warehouse table, for you to run. Nothing is run.
    ///
    /// The schema file lists the columns. `columns` in the output says which column the figures
    /// of a result describe: c0_n, c0_d and kumo_col 0 are those of index 0. `data-profile
    /// --results` builds the profile from what the warehouse returned.
    ProfileSql {
        /// Tables of the schema file. Write project, dataset and table as BigQuery spells them.
        #[arg(value_name = "TABLE", required = true)]
        tables: Vec<String>,
        /// The columns and types of the tables. Same formats as `prove --schema`.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
        #[command(flatten)]
        scope: ProfileScope,
        /// Count distinct values with APPROX_COUNT_DISTINCT, which uses fewer slots.
        #[arg(long)]
        approximate: bool,
        #[command(flatten)]
        output: Printed,
    },
    /// Check on real rows that a key is unique and never NULL and, with --join, how far a join
    /// fans out.
    ///
    /// `key-check-sql` writes the query for a warehouse; this runs it on local data, or reads what
    /// the warehouse returned with --results.
    KeyCheck {
        /// A data file (.csv, .tsv, .json, .jsonl), a table (of --table, --duckdb or --schema), a
        /// .sql file or a SELECT query.
        #[arg(value_name = "TABLE")]
        table: String,
        /// Key column names (repeatable or comma-separated).
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        /// A table to join on the key, given the same way.
        #[arg(long)]
        join: Option<String>,
        /// Key mapping to the joined table as key_column=other_column (repeatable).
        #[arg(long = "on", requires = "join")]
        on: Vec<String>,
        /// Count the rows that find no partner by the values of one column of the table
        /// (left:COL) or of the joined table (right:COL). The values are shown.
        #[arg(long, value_name = "SIDE:COL", requires = "join")]
        split: Option<String>,
        #[command(flatten)]
        rows: Rows,
        #[command(flatten)]
        saved: Saved,
        /// Show the key values of the largest repeating groups.
        #[arg(long)]
        include_samples: bool,
        /// How many of the largest repeating groups, and of the values of --split, are listed (1 to
        /// 100).
        #[arg(long, default_value_t = 5)]
        top: usize,
        /// Exit with status 3 when the gate trips.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Option<KeyGate>,
        #[command(flatten)]
        output: Printed,
    },
    /// Check the contracts of a manifest on local rows: which hold, which do not, and how many
    /// rows break them.
    ///
    /// `checks` writes the same queries for a warehouse; this runs them on local data. Give the
    /// rows under the table names of the manifest. A contract that holds here holds for the given
    /// rows only.
    ContractsCheck {
        /// A contract manifest (JSON or YAML), or a saved report of `facts` or `mine-facts`.
        #[arg(long, value_name = "FILE")]
        contracts: PathBuf,
        #[command(flatten)]
        rows: Rows,
        /// Exit with status 3 when the gate trips; repeatable.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<ContractGate>,
        #[command(flatten)]
        output: Printed,
    },
    /// Match the rows of two tables by key: which match, which a known difference explains and
    /// which nothing explains.
    ///
    /// `reconcile-sql` writes the query for a warehouse; this runs it on local data. Keys of
    /// unexplained rows are shown only with --include-samples.
    Reconcile {
        #[command(flatten)]
        sides: Sides,
        /// A .yml, .yaml or .json file of known-difference rules (name, predicate over l and r,
        /// verified_at). The first rule that holds explains a row.
        #[arg(long, value_name = "FILE")]
        rules: Option<PathBuf>,
        /// A YAML or JSON file of accepted differences (default: `known_differences` of
        /// kumosql.yaml). Rows its entries account for count as explained.
        #[arg(long, value_name = "FILE")]
        known_differences: Option<PathBuf>,
        /// The name of the old model (default: the left table), which entries with `models` are
        /// matched against.
        #[arg(long, value_name = "NAME")]
        old_model: Option<String>,
        /// The name of the new model (default: the right table).
        #[arg(long, value_name = "NAME")]
        new_model: Option<String>,
        /// Show the keys of some unexplained rows of each kind.
        #[arg(long)]
        include_samples: bool,
        /// How many keys of each kind are shown (1 to 100).
        #[arg(long, default_value_t = 5, requires = "include_samples")]
        sample_limit: usize,
        /// Exit with status 3 when the gate trips.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Option<RowGate>,
        #[command(flatten)]
        output: Printed,
    },
    /// Check that each known-difference rule still explains rows, and not far more than when it
    /// was verified.
    RulesCheck {
        /// A .yml, .yaml or .json file of known-difference rules.
        #[arg(value_name = "RULES")]
        rules: PathBuf,
        #[command(flatten)]
        sides: Sides,
        /// Flag a rule that explains more than this many times its verified_count.
        #[arg(long, value_name = "X", default_value_t = 2.0)]
        growth_factor: f64,
        /// Never flag growth of this many rows or fewer.
        #[arg(long, value_name = "ROWS", default_value_t = 10)]
        min_growth: u64,
        /// Exit with status 3 when the gate trips.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Option<RuleGate>,
        #[command(flatten)]
        output: Printed,
    },
    /// Read the results of the queries `fingerprint-sql` wrote and say which tables match.
    ///
    /// Give the rows of `compare_sql` as RESULTS, or those of `before_sql` and `after_sql` with
    /// --before and --after. A file is CSV, a JSON array or JSON lines, as `bq query --format`
    /// writes it.
    CompareOutputs {
        /// The rows `compare_sql` returned.
        #[arg(
            value_name = "RESULTS",
            required_unless_present_all = ["before", "after"],
            conflicts_with_all = ["before", "after"]
        )]
        results: Option<PathBuf>,
        /// The rows `before_sql` returned.
        #[arg(long, value_name = "FILE", requires = "after")]
        before: Option<PathBuf>,
        /// The rows `after_sql` returned.
        #[arg(long, value_name = "FILE", requires = "before")]
        after: Option<PathBuf>,
        /// An earlier run, which confirms a proposed audit column: earlier `compare_sql` rows, or
        /// with --before, a snapshot taken before it.
        #[arg(long, value_name = "FILE")]
        previous: Option<PathBuf>,
        /// Exit with status 3 when the gate trips.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Option<OutputGate>,
        #[command(flatten)]
        output: Printed,
    },
    /// Find load-time columns: those that changed on every row between snapshots of one table
    /// while every other column stayed the same.
    AuditColumns {
        /// Two or more snapshots of one table (.csv, .tsv, .json, .jsonl), oldest first. A third
        /// confirms what the first two propose.
        #[arg(value_name = "SNAPSHOT", required = true, num_args = 2..)]
        snapshots: Vec<PathBuf>,
        /// Columns that identify a row (repeatable or comma-separated).
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        #[command(flatten)]
        output: Printed,
    },
}

impl LocalData {
    pub fn request(self) -> Result<(Request, bool), CliError> {
        let (request, output) = match self {
            Self::DataProfile {
                tables,
                duckdb,
                saved,
                approximate,
                scope,
                save,
                profiles,
                markdown,
                output,
            } => (
                LocalDataRequest::Profile(Box::new(DataProfileArgs {
                    tables,
                    from: saved.beside(duckdb.tables(Vec::new())?),
                    approximate,
                    columns: scope.columns,
                    exclude: scope.exclude,
                    sample_percent: scope.sample_percent.map(FloatArg::from_f64).transpose()?,
                    row_filter: scope.row_filter,
                    top_values: scope.top_values,
                    hide_values: scope.no_values,
                    max_columns: scope.max_columns,
                    save_in: save.then(|| profiles.unwrap_or_else(default_profiles_dir)),
                    markdown,
                })),
                output,
            ),
            Self::ProfileSql {
                tables,
                schema,
                scope,
                approximate,
                output,
            } => (
                LocalDataRequest::ProfileSql(Box::new(ProfileSqlArgs {
                    tables,
                    schema,
                    columns: scope.columns,
                    exclude: scope.exclude,
                    sample_percent: scope.sample_percent.map(FloatArg::from_f64).transpose()?,
                    row_filter: scope.row_filter,
                    top_values: scope.top_values,
                    hide_values: scope.no_values,
                    approximate,
                    max_columns: scope.max_columns,
                })),
                output,
            ),
            Self::KeyCheck {
                table,
                keys,
                join,
                on,
                split,
                rows,
                saved,
                include_samples,
                top,
                fail_on,
                output,
            } => (
                LocalDataRequest::KeyCheck(Box::new(KeyCheckArgs {
                    table,
                    keys,
                    join,
                    on,
                    split,
                    include_samples,
                    top,
                    from: saved.beside(rows.tables()?),
                    fail_on_problems: fail_on.is_some(),
                })),
                output,
            ),
            Self::ContractsCheck {
                contracts,
                rows,
                fail_on,
                output,
            } => (
                LocalDataRequest::ContractsCheck(Box::new(ContractsCheckArgs {
                    contracts,
                    from: rows.tables()?,
                    fail_on_violated: fail_on.contains(&ContractGate::Violated),
                    fail_on_unchecked: fail_on.contains(&ContractGate::NotChecked),
                })),
                output,
            ),
            Self::Reconcile {
                sides,
                rules,
                known_differences,
                old_model,
                new_model,
                include_samples,
                sample_limit,
                fail_on,
                output,
            } => (
                LocalDataRequest::Reconcile(Box::new(ReconcileArgs {
                    sides: sides.args()?,
                    rules,
                    known_differences,
                    old_model,
                    new_model,
                    include_samples,
                    sample_limit,
                    fail_on_unexplained: fail_on.is_some(),
                })),
                output,
            ),
            Self::RulesCheck {
                rules,
                sides,
                growth_factor,
                min_growth,
                fail_on,
                output,
            } => (
                LocalDataRequest::RulesCheck(Box::new(RulesCheckArgs {
                    sides: sides.args()?,
                    rules,
                    growth_factor: FloatArg::from_f64(growth_factor)?,
                    min_growth,
                    fail_on_flagged: fail_on.is_some(),
                })),
                output,
            ),
            Self::CompareOutputs {
                results,
                before,
                after,
                previous,
                fail_on,
                output,
            } => {
                let results = match (results, before, after) {
                    (Some(results), ..) => OutputResults::Compared { results, previous },
                    (None, Some(before), Some(after)) => OutputResults::Snapshots {
                        before,
                        after,
                        previous,
                    },
                    // clap requires RESULTS, or --before and --after together
                    _ => {
                        return Err(CliError::new(
                            ErrorKind::BadArguments,
                            "give the rows of compare_sql, or --before and --after",
                        ))
                    }
                };
                (
                    LocalDataRequest::CompareOutputs(CompareOutputsArgs {
                        results,
                        fail_on_difference: fail_on.is_some(),
                    }),
                    output,
                )
            }
            Self::AuditColumns {
                snapshots,
                keys,
                output,
            } => (LocalDataRequest::AuditColumns { snapshots, keys }, output),
        };
        Ok((Request::LocalData(request), output.pretty))
    }
}
