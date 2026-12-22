//! Argument parsing for the tools over one or two queries: `optimize`, `canonicalize`,
//! `difference`, `certificate`, `sample-check`, `sample-data`, `prove-backend` and
//! `rewrite-rules`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    CanonicalizeArgs, CertificateArgs, CliError, DifferenceArgs, FloatArg, JsonInput, OptimizeArgs,
    ProofBackend, ProveBackendArgs, QueryTool, Request, SampleCheckArgs, SampleDataArgs,
    TableDeclarations,
};

use crate::shared_args::{BackendSharedChoiceArg, OptimizeAdmitArgs, TieArgs};

/// What the caller declares about the tables.
#[derive(Debug, Args)]
pub struct Tables {
    /// Table schema file with column names and types. Same formats as `prove --schema`.
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// JSON file mapping table names to {unique_keys, not_null, not_nan, functional_dependencies} (the
    /// format of `ties --facts`).
    #[arg(long, value_name = "FILE")]
    facts: Option<PathBuf>,
    /// Contract manifest (JSON or YAML) or saved facts report (the format of `prove
    /// --contracts`).
    #[arg(long, value_name = "FILE")]
    contracts: Option<PathBuf>,
}

impl Tables {
    fn into_declarations(self) -> TableDeclarations {
        TableDeclarations {
            schema: self.schema,
            facts: self.facts.map(JsonInput::File),
            contracts: self.contracts,
        }
    }
}

#[derive(Debug, Args)]
pub struct Printing {
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

/// Which prover `prove-backend` asks.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BackendName {
    /// The built-in constraint prover alone.
    Algebraic,
    /// Match the unchanged parts of the queries and prove only the changed ones.
    Congruence,
    /// Read SQLX expressions spelled the same on both sides as one unknown value.
    SharedTemplates,
    /// The constraint prover, then SQLSolver when that decides nothing.
    Auto,
    /// The SQLSolver JAR you installed, run with your Java.
    Sqlsolver,
    /// The z3 program you installed.
    Z3,
}

impl From<BackendName> for ProofBackend {
    fn from(name: BackendName) -> Self {
        match name {
            BackendName::Algebraic => Self::Algebraic,
            BackendName::Congruence => Self::Congruence,
            BackendName::SharedTemplates => Self::SharedTemplates,
            BackendName::Auto => Self::Auto,
            BackendName::Sqlsolver => Self::Sqlsolver,
            BackendName::Z3 => Self::Z3,
        }
    }
}

/// The commands, each at the top level of `kumosql`.
#[derive(Debug, Subcommand)]
pub enum QueryTools {
    /// Find a simpler form of a query that is proven to return the same rows.
    ///
    /// Merges subqueries and filters, drops unused CTEs, and deletes joins, predicates, DISTINCT
    /// and GROUP BY keys that the prover shows redundant. `sql` is the query as given when
    /// nothing is proven.
    Optimize {
        /// SQL or SQLX text. Omit or pass - for stdin.
        #[arg(default_value = "-", hide_default_value = true)]
        sql: String,
        #[command(flatten)]
        tables: Tables,
        #[command(flatten)]
        admit: OptimizeAdmitArgs,
        /// Do not look for clauses to delete.
        #[arg(long)]
        no_deletions: bool,
        /// Also list each form that was tried, and whether it was proven.
        #[arg(long)]
        candidates: bool,
        #[command(flatten)]
        printing: Printing,
    },
    /// Say what a check query proves when it returns no rows: a unique key, a column that is
    /// never NULL, a foreign key. Prints a contract manifest for --contracts.
    ///
    /// The query is not run. `facts` does this for the assertions of a project.
    MineFacts {
        /// A query that returns the rows breaking a rule. Omit or pass - for stdin.
        #[arg(default_value = "-", hide_default_value = true)]
        sql: String,
        #[command(flatten)]
        printing: Printing,
    },
    /// Print the prover's canonical form of a query and its fingerprint.
    ///
    /// CTEs are inlined, joins and predicates put in a fixed order and aliases renamed. Two
    /// queries with the same form return the same rows, up to the listed assumptions.
    Canonicalize {
        /// SQL or SQLX text. Omit or pass - for stdin.
        #[arg(default_value = "-", hide_default_value = true)]
        sql: String,
        #[command(flatten)]
        tables: Tables,
        /// Keep an ORDER BY of the whole query.
        #[arg(long)]
        keep_row_order: bool,
        /// Leave out the output column names.
        #[arg(long)]
        ignore_names: bool,
        /// Read a column that WHERE fixes to a constant as that constant.
        #[arg(long)]
        propagate_constants: bool,
        /// Put sums and products in a fixed order, as if arithmetic never rounded or overflowed.
        #[arg(long)]
        exact_arithmetic: bool,
        #[command(flatten)]
        printing: Printing,
    },
    /// Say where two queries differ: the same rows except when a verified predicate holds.
    Difference {
        /// First SQL or SQLX query. Use - on either side for stdin.
        left: String,
        /// Second SQL or SQLX query.
        right: String,
        #[command(flatten)]
        tables: Tables,
        #[command(flatten)]
        ties: TieArgs,
        /// The name of the known-difference rule in the report.
        #[arg(long, value_name = "NAME")]
        rule_name: Option<String>,
        /// Write the rule to a new .yaml, .yml or .json file, for `reconcile --rules`.
        #[arg(long, value_name = "FILE")]
        save_rule: Option<PathBuf>,
        #[command(flatten)]
        printing: Printing,
    },
    /// Make a small proof certificate for one rewrite, or check a saved one.
    ///
    /// Rules: a filter that a stronger one implies, a LEFT JOIN to grouped rows that nothing
    /// reads, and GROUP BY of one key against DISTINCT. The check replays the rule on the queries
    /// and the schema given now, without a search. A certificate holds no SQL.
    Certificate {
        /// The query to simplify, as SQL or SQLX. Use - on either side for stdin.
        before: String,
        /// The simpler query.
        after: String,
        /// Table schema file with column names and types. Same formats as `prove --schema`.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
        /// Leave the output column names out of the claim.
        #[arg(long)]
        ignore_names: bool,
        /// Write the certificate to a new JSON file. Nothing is written when there is none.
        #[arg(long, value_name = "FILE", conflicts_with = "check")]
        save: Option<PathBuf>,
        /// Check this saved certificate against the queries.
        #[arg(long, value_name = "FILE")]
        check: Option<PathBuf>,
        #[command(flatten)]
        printing: Printing,
    },
    /// Run two queries on generated rows and compare the results.
    ///
    /// A difference is a real counterexample, printed with its rows. Agreement is evidence, not
    /// proof. No table is read: the rows are made from a seed and respect the declared keys.
    SampleCheck {
        /// First SQL or SQLX query. Use - on either side for stdin.
        left: String,
        /// Second SQL or SQLX query.
        right: String,
        #[command(flatten)]
        tables: Tables,
        /// Make one set of tables from this seed; repeatable. Default: seeds 0 to 7.
        #[arg(long, value_name = "N")]
        seed: Vec<u64>,
        #[command(flatten)]
        printing: Printing,
    },
    /// Generate rows for the tables of a query or a schema, as input for `eval --tables`.
    SampleData {
        /// A SQL or SQLX query whose tables are made (- for stdin). Without one, every table of
        /// --schema.
        sql: Option<String>,
        #[command(flatten)]
        tables: Tables,
        /// The same seed gives the same rows.
        #[arg(long, value_name = "N", default_value_t = 0)]
        seed: u64,
        /// Rows per table. A table with a key can get fewer.
        #[arg(long, value_name = "N", default_value_t = 25)]
        rows: usize,
        /// The share of NULLs in columns that allow them, from 0 to 1.
        #[arg(long, value_name = "SHARE", default_value_t = 0.15)]
        null_rate: f64,
        /// The share of rows that repeat an earlier one in tables without a key, from 0 to 1.
        #[arg(long, value_name = "SHARE", default_value_t = 0.15)]
        duplicate_rate: f64,
        #[command(flatten)]
        printing: Printing,
    },
    /// Ask one named prover whether two queries return the same rows.
    ///
    /// `prove` combines the built-in provers and applies the admission policy; use it to accept a
    /// change. This command is a second opinion. auto, sqlsolver and z3 start a program that you
    /// installed on this computer and give it the queries.
    ProveBackend {
        /// First SQL or SQLX query. Use - on either side for stdin.
        left: String,
        /// Second SQL or SQLX query.
        right: String,
        #[arg(long, value_enum, value_name = "NAME", default_value = "algebraic")]
        backend: BackendName,
        #[command(flatten)]
        tables: Tables,
        /// Stop after this many seconds and answer unknown.
        #[arg(
            long,
            visible_alias = "timeout-seconds",
            value_name = "SECONDS",
            default_value_t = 30
        )]
        timeout: u64,
        /// algebraic: compare sums and products as if arithmetic never rounded or overflowed.
        #[arg(long)]
        exact_arithmetic: bool,
        /// algebraic: also read LEFT SEMI and ANTI JOIN, (VALUES ...) and SUBSTRING(x FROM a FOR b).
        #[arg(long)]
        extended_syntax: bool,
        #[command(flatten)]
        shared_choice: BackendSharedChoiceArg,
        #[command(flatten)]
        ties: TieArgs,
        /// Compare the order of the rows too.
        #[arg(long)]
        ordered: bool,
        /// Do not compare the output column names.
        #[arg(long)]
        ignore_names: bool,
        #[command(flatten)]
        search: crate::shared_args::SearchArgs,
        #[command(flatten)]
        printing: Printing,
    },
    /// List the rules that `rewrite`, `optimize` and `fix` know.
    RewriteRules {
        #[command(flatten)]
        printing: Printing,
    },
}

impl QueryTools {
    pub fn request(self) -> Result<(Request, bool), CliError> {
        let (tool, printing) = match self {
            Self::Optimize {
                sql,
                tables,
                admit,
                no_deletions,
                candidates,
                printing,
            } => (
                QueryTool::Optimize(OptimizeArgs {
                    admit: admit.categories()?,
                    sql: crate::read_sql(sql)?,
                    tables: tables.into_declarations(),
                    no_deletions,
                    candidates,
                }),
                printing,
            ),
            Self::MineFacts { sql, printing } => {
                (QueryTool::MineFacts(crate::read_sql(sql)?), printing)
            }
            Self::Canonicalize {
                sql,
                tables,
                keep_row_order,
                ignore_names,
                propagate_constants,
                exact_arithmetic,
                printing,
            } => (
                QueryTool::Canonicalize(CanonicalizeArgs {
                    sql: crate::read_sql(sql)?,
                    tables: tables.into_declarations(),
                    keep_row_order,
                    ignore_names,
                    propagate_constants,
                    exact_arithmetic,
                }),
                printing,
            ),
            Self::Difference {
                left,
                right,
                tables,
                ties,
                rule_name,
                save_rule,
                printing,
            } => {
                let (left, right) = crate::inputs(left, right)?;
                (
                    QueryTool::Difference(DifferenceArgs {
                        left,
                        right,
                        tables: tables.into_declarations(),
                        same_tie_breaking: ties.same_tie_breaking,
                        rule_name,
                        save_rule,
                    }),
                    printing,
                )
            }
            Self::Certificate {
                before,
                after,
                schema,
                ignore_names,
                save,
                check,
                printing,
            } => {
                let (before, after) = crate::inputs(before, after)?;
                (
                    QueryTool::Certificate(CertificateArgs {
                        before,
                        after,
                        schema,
                        ignore_names,
                        save,
                        check,
                    }),
                    printing,
                )
            }
            Self::SampleCheck {
                left,
                right,
                tables,
                seed,
                printing,
            } => {
                let (left, right) = crate::inputs(left, right)?;
                (
                    QueryTool::SampleCheck(SampleCheckArgs {
                        left,
                        right,
                        tables: tables.into_declarations(),
                        seeds: seed,
                    }),
                    printing,
                )
            }
            Self::SampleData {
                sql,
                tables,
                seed,
                rows,
                null_rate,
                duplicate_rate,
                printing,
            } => (
                QueryTool::SampleData(SampleDataArgs {
                    sql: sql.map(crate::read_sql).transpose()?,
                    tables: tables.into_declarations(),
                    seed,
                    rows,
                    null_rate: FloatArg::from_f64(null_rate)?,
                    duplicate_rate: FloatArg::from_f64(duplicate_rate)?,
                }),
                printing,
            ),
            Self::ProveBackend {
                left,
                right,
                backend,
                tables,
                timeout,
                exact_arithmetic,
                extended_syntax,
                shared_choice,
                ties,
                ordered,
                ignore_names,
                search,
                printing,
            } => {
                let (left, right) = crate::inputs(left, right)?;
                (
                    QueryTool::ProveBackend(ProveBackendArgs {
                        left,
                        right,
                        tables: tables.into_declarations(),
                        backend: backend.into(),
                        timeout_seconds: timeout,
                        exact_arithmetic,
                        shared_choice: shared_choice.shared_choice,
                        same_tie_breaking: ties.same_tie_breaking,
                        ordered,
                        ignore_names,
                        extended_syntax,
                        search: search.bounds(),
                    }),
                    printing,
                )
            }
            Self::RewriteRules { printing } => (QueryTool::RewriteRules, printing),
        };
        Ok((Request::QueryTool(tool), printing.pretty))
    }
}
