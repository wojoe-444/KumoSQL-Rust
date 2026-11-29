//! Commands over table data: `profile-table`, `reconcile`, `rules` and `key-check`.
//!
//! Local files (`--file`) run offline on the pure-Rust evaluator. A local DuckDB database
//! (`--duckdb PATH`) runs offline through the optional `duckdb` command-line program, read-only
//! (see `kumosql-duckdb`). BigQuery runs only with an explicit `--project`: one read-only query at a
//! time, dry-run first and refused over the byte cap (`--max-bytes`, else Settings).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use kumosql_analysis::data_profile::{self, LocalExecutor, ProfileError};
use kumosql_analysis::duckdb_executor::{self, DuckDbExecutor};
use kumosql_analysis::reconcile::{self, ReconcileError, ReconcileExecutor};
use serde_json::{json, Value};

use crate::common::{
    emit, emit_json, explicit_project, fail, json_text, pairs, positive_max_bytes, split_list,
    warehouse, Failure, OrFail, Outcome, GATE, OK,
};

fn profile_failure(e: ProfileError) -> Failure {
    match e {
        ProfileError::ByteCapExceeded(m) => Failure::new(GATE, m),
        ProfileError::Invalid(m) | ProfileError::Stopped(m) => fail(m),
    }
}

fn reconcile_failure(e: ReconcileError) -> Failure {
    match e {
        ReconcileError::ByteCapExceeded(m) => Failure::new(GATE, m),
        other => fail(other.to_string()),
    }
}

/// A table name from a file name: `daily-orders.csv` is `daily_orders`.
fn table_name_for(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("data")
        .to_string();
    let mut name: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    while name.contains("__") {
        name = name.replace("__", "_");
    }
    let name = name.trim_matches('_').to_string();
    let name = if name.is_empty() {
        "data".to_string()
    } else {
        name
    };
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("t_{name}")
    } else {
        name
    }
}

/// `--timeout`: seconds, above 0 and at most 6 hours.
fn parse_timeout(text: &str) -> Result<f64, String> {
    let seconds: f64 = text
        .trim()
        .parse()
        .map_err(|_| format!("--timeout must be a number of seconds, not {text:?}"))?;
    if !seconds.is_finite() || seconds <= 0.0 || seconds > 21_600.0 {
        return Err("--timeout must be above 0 and at most 21600 seconds".into());
    }
    Ok(seconds)
}

/// The DuckDB database of `--duckdb`, opened read-only through the command-line program.
fn open_duckdb(
    database: &str,
    cli: Option<&Path>,
    timeout: Option<f64>,
) -> Result<DuckDbExecutor, Failure> {
    DuckDbExecutor::open(
        database,
        cli,
        timeout.unwrap_or(duckdb_executor::DEFAULT_TIMEOUT),
    )
    .map_err(|e| fail(e.message))
}

fn local_file(executor: &mut LocalExecutor, name: &str, path: &Path) -> Result<(), Failure> {
    if !path.is_file() {
        return Err(fail(format!("{} is not a file", path.display())));
    }
    executor.load_file(name, path).map_err(profile_failure)
}

// ---------------------------------------------------------------------------------- profile-table

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ProfileFormat {
    Summary,
    Json,
}

#[derive(Args, Debug)]
pub struct ProfileArgs {
    /// project.dataset.table for BigQuery (with --project); a table of the database with --duckdb; ignored for --file.
    pub table: Option<String>,
    /// Profile a local .csv, .tsv, .json or .jsonl file offline with the pure-Rust evaluator.
    #[arg(long, value_name = "FILE", conflicts_with = "duckdb")]
    pub file: Option<PathBuf>,
    /// Profile TABLE in this DuckDB database file, opened read-only (offline; needs the DuckDB command-line program, 1.0 or newer). Nothing is billed: no byte estimate or cap applies.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["project", "max_bytes"])]
    pub duckdb: Option<String>,
    /// The DuckDB command-line program for --duckdb (default: KUMOSQL_DUCKDB_CLI, else duckdb on PATH).
    #[arg(long, value_name = "PATH", requires = "duckdb")]
    pub duckdb_cli: Option<PathBuf>,
    /// Seconds one --duckdb query may run before it is stopped (default 600, at most 21600).
    #[arg(long, value_name = "SECONDS", value_parser = parse_timeout, requires = "duckdb")]
    pub timeout: Option<f64>,
    /// The BigQuery billing project: the explicit opt-in to query BigQuery.
    #[arg(long)]
    pub project: Option<String>,
    /// BigQuery byte cap per query (default: Settings).
    #[arg(long, value_name = "BYTES", value_parser = positive_max_bytes, allow_negative_numbers = true)]
    pub max_bytes: Option<u64>,
    /// Profile a random share of the rows (above 0, at most 100).
    #[arg(long, value_name = "PERCENT")]
    pub sample_percent: Option<f64>,
    /// One SQL condition applied to the rows first, such as "status = 'open'".
    #[arg(long, value_name = "CONDITION")]
    pub row_filter: Option<String>,
    /// Only these columns, comma separated.
    #[arg(long)]
    pub columns: Option<String>,
    /// Leave out these columns, comma separated.
    #[arg(long)]
    pub exclude: Option<String>,
    /// Most common values kept per column, 0 for none.
    #[arg(long, default_value_t = data_profile::DEFAULT_TOP_VALUES)]
    pub top_values: usize,
    /// Leave out the most common values and the min and max of string columns.
    #[arg(long)]
    pub no_values: bool,
    /// Estimate distinct counts on BigQuery with APPROX_COUNT_DISTINCT (default: exact).
    #[arg(long)]
    pub approximate: bool,
    /// Print the queries (and BigQuery's byte estimate) and run nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// What to print.
    #[arg(long, value_enum, default_value = "summary")]
    pub format: ProfileFormat,
    /// Also write the printed text to this file.
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    /// Saved profile name (default: from the table name).
    #[arg(long)]
    pub name: Option<String>,
    /// Do not keep the profile in the data folder.
    #[arg(long)]
    pub no_save: bool,
    /// Folder of saved profiles (default: data-profiles in the KumoSQL data folder).
    #[arg(long, value_name = "DIR")]
    pub profiles: Option<PathBuf>,
}

fn profile_options(args: &ProfileArgs) -> data_profile::ProfileOptions {
    let include = split_list(args.columns.as_deref());
    data_profile::ProfileOptions {
        include: (!include.is_empty()).then_some(include),
        exclude: split_list(args.exclude.as_deref()),
        sample_percent: args.sample_percent,
        row_filter: args.row_filter.clone(),
        top_values: args.top_values,
        include_values: !args.no_values,
        approximate: args.approximate,
        ..data_profile::ProfileOptions::default()
    }
}

fn finish_profile(args: &ProfileArgs, profile: &data_profile::DataProfile) -> Outcome {
    let text = match args.format {
        ProfileFormat::Json => json_text(&profile.to_json()),
        ProfileFormat::Summary => data_profile::to_markdown(profile),
    };
    if let Some(path) = &args.output {
        emit(&text, Some(path))?;
    }
    emit(&text, None)?;
    if !args.no_save {
        let dir = args
            .profiles
            .clone()
            .unwrap_or_else(kumosql_mcp::default_profiles_dir);
        let saved = data_profile::save_profile(profile, args.name.as_deref(), &dir)
            .map_err(profile_failure)?;
        eprintln!("saved: {}", saved.display());
    }
    Ok(OK)
}

pub fn profile_table(args: &ProfileArgs) -> Outcome {
    let options = profile_options(args);
    if let Some(path) = &args.file {
        let table = table_name_for(path);
        let mut executor = LocalExecutor::new();
        local_file(&mut executor, &table, path)?;
        if args.dry_run {
            let queries = data_profile::profile_queries(&table, &executor, &options)
                .map_err(profile_failure)?;
            for (i, sql) in queries.iter().enumerate() {
                println!("-- query {} of {}\n{sql};\n", i + 1, queries.len());
            }
            println!("-- local evaluator: nothing was run");
            return Ok(OK);
        }
        let profile = data_profile::profile_table(&table, &mut executor, &options)
            .map_err(profile_failure)?;
        return finish_profile(args, &profile);
    }
    if let Some(database) = &args.duckdb {
        let table = args
            .table
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| fail("name the table of the DuckDB database to profile"))?;
        let mut executor = open_duckdb(database, args.duckdb_cli.as_deref(), args.timeout)?;
        if args.dry_run {
            let queries = data_profile::profile_queries(table, &executor, &options)
                .map_err(profile_failure)?;
            for (i, sql) in queries.iter().enumerate() {
                println!("-- query {} of {}\n{sql};\n", i + 1, queries.len());
            }
            println!("-- DuckDB: the queries are translated for DuckDB when run; nothing was run");
            return Ok(OK);
        }
        let profile =
            data_profile::profile_table(table, &mut executor, &options).map_err(profile_failure)?;
        return finish_profile(args, &profile);
    }
    let table = args
        .table
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| {
            fail("name the table to profile, or give --file for a local file or --duckdb for a DuckDB database")
        })?;
    let project = explicit_project(args.project.as_deref(), "profiling a BigQuery table")?;
    let w = warehouse(args.max_bytes)?;
    let fields = w.table_fields(table, &project).map_err(fail)?;
    let mut schemas = BTreeMap::new();
    schemas.insert(table.to_string(), fields);
    let mut executor = w.executor(&project, schemas);
    if args.dry_run {
        let queries =
            data_profile::profile_queries(table, &executor, &options).map_err(profile_failure)?;
        let mut total = 0u64;
        for (i, sql) in queries.iter().enumerate() {
            let estimate = w
                .dry_run(sql, &project)
                .ok()
                .and_then(|r| r.total_bytes_processed);
            total += estimate.unwrap_or(0);
            let size = estimate
                .map(|b| format!(" -- estimated bytes processed: {b}"))
                .unwrap_or_default();
            println!("-- query {} of {}{size}\n{sql};\n", i + 1, queries.len());
        }
        println!(
            "-- total estimated bytes processed: {total} (cap per query: {}); nothing was run",
            w.byte_cap
        );
        return Ok(OK);
    }
    let profile =
        data_profile::profile_table(table, &mut executor, &options).map_err(profile_failure)?;
    finish_profile(args, &profile)
}

// ---------------------------------------------------------------------------------- reconcile / rules

#[derive(Args, Debug, Clone)]
pub struct SidesArgs {
    /// The left side: a table, a .sql file, or a SELECT/WITH query.
    #[arg(long)]
    pub left: String,
    /// The right side, in the same forms as --left.
    #[arg(long)]
    pub right: String,
    /// The key columns, comma separated; write left_col=right_col when the names differ.
    #[arg(long)]
    pub key: String,
    /// Columns not to compare, comma separated.
    #[arg(long)]
    pub ignore: Option<String>,
    /// A .yml/.yaml/.json crosswalk of left to right column names, or `saved` for the saved entries that link the two tables: equal, differs and missing (kumosql equivalence list).
    #[arg(long, value_name = "FILE|saved")]
    pub map: Option<PathBuf>,
    /// Floating-point columns agree when they differ by at most this much (or by --float-relative, whichever is larger).
    #[arg(long, value_name = "ABS", default_value_t = reconcile::DEFAULT_FLOAT_ABSOLUTE)]
    pub float_tolerance: f64,
    /// ... or by this fraction of the larger of the two values; 0 and 0 compare floats exactly.
    #[arg(long, value_name = "REL", default_value_t = reconcile::DEFAULT_FLOAT_RELATIVE)]
    pub float_relative: f64,
    /// One column's own tolerance: col=0.01, col=0.01:1e-6 or col=exact. Comma separated or repeated.
    #[arg(long, value_name = "COL=ABS[:REL]")]
    pub tolerance: Vec<String>,
    #[command(flatten)]
    pub engine: EngineArgs,
}

#[derive(Args, Debug, Clone)]
pub struct EngineArgs {
    /// Run offline on local files: NAME=FILE (.csv, .tsv, .json, .jsonl) makes table NAME; repeatable.
    #[arg(long = "file", value_name = "NAME=FILE", conflicts_with = "duckdb")]
    pub files: Vec<String>,
    /// Run offline on this DuckDB database file, opened read-only (`:memory:` for none; the sides are its tables or queries). Needs the DuckDB command-line program, 1.0 or newer. Nothing is billed: no byte estimate or cap applies.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["project", "max_bytes"])]
    pub duckdb: Option<String>,
    /// The DuckDB command-line program for --duckdb (default: KUMOSQL_DUCKDB_CLI, else duckdb on PATH).
    #[arg(long, value_name = "PATH", requires = "duckdb")]
    pub duckdb_cli: Option<PathBuf>,
    /// Seconds the DuckDB query may run before it is stopped (default 600, at most 21600).
    #[arg(long, value_name = "SECONDS", value_parser = parse_timeout, requires = "duckdb")]
    pub timeout: Option<f64>,
    /// The BigQuery billing project: the explicit opt-in to query BigQuery (without --file or --duckdb).
    #[arg(long)]
    pub project: Option<String>,
    /// BigQuery byte cap for the query (default: Settings).
    #[arg(long, value_name = "BYTES", value_parser = positive_max_bytes, allow_negative_numbers = true)]
    pub max_bytes: Option<u64>,
    /// Print the query and BigQuery's byte estimate; run nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print the query and run nothing (column lists are still read: free dry runs on BigQuery).
    #[arg(long)]
    pub sql_only: bool,
    /// Also write the printed text to this file.
    #[arg(short, long)]
    pub output: Option<PathBuf>,
}

/// The executor the sides run on: local files, a DuckDB database, or BigQuery with an explicit
/// project.
enum Engine {
    Local(LocalExecutor),
    Duck(Box<DuckDbExecutor>),
    BigQuery(kumosql_mcp::Warehouse, String),
}

impl Engine {
    fn open(args: &EngineArgs) -> Result<Engine, Failure> {
        if let Some(database) = &args.duckdb {
            return Ok(Engine::Duck(Box::new(open_duckdb(
                database,
                args.duckdb_cli.as_deref(),
                args.timeout,
            )?)));
        }
        if !args.files.is_empty() {
            let mut executor = LocalExecutor::new();
            for (name, file) in pairs(&args.files, "--file")? {
                local_file(&mut executor, &name, Path::new(&file))?;
            }
            return Ok(Engine::Local(executor));
        }
        let project = explicit_project(
            args.project.as_deref(),
            "comparing BigQuery tables (or give --file NAME=FILE for local data)",
        )?;
        Ok(Engine::BigQuery(warehouse(args.max_bytes)?, project))
    }

    /// Run `f` with the executor.
    fn with<T>(
        &mut self,
        f: impl FnOnce(&mut dyn ReconcileExecutor) -> Result<T, ReconcileError>,
    ) -> Result<T, Failure> {
        match self {
            Engine::Local(executor) => f(executor).map_err(reconcile_failure),
            Engine::Duck(executor) => f(executor.as_mut()).map_err(reconcile_failure),
            Engine::BigQuery(w, project) => {
                let mut executor = w.executor(project, BTreeMap::new());
                f(&mut executor).map_err(reconcile_failure)
            }
        }
    }

    fn plan_text(&self, sql: &str, dry_run: bool) -> String {
        let mut text = format!("{sql};\n");
        if !dry_run {
            return text;
        }
        match self {
            Engine::Local(_) => text.push_str("-- local evaluator: nothing was run\n"),
            Engine::Duck(_) => text.push_str("-- DuckDB: nothing was run\n"),
            Engine::BigQuery(w, project) => {
                let size = w
                    .dry_run(sql, project)
                    .ok()
                    .and_then(|r| r.total_bytes_processed)
                    .map_or("unknown".to_string(), |b| b.to_string());
                text.push_str(&format!(
                    "-- estimated bytes processed: {size} (cap: {}); nothing was run\n",
                    w.byte_cap
                ));
            }
        }
        text
    }
}

fn reconcile_options(
    sides: &SidesArgs,
    rules: Option<&Path>,
) -> Result<reconcile::ReconcileOptions, Failure> {
    let crosswalk = match &sides.map {
        Some(path) => Some(reconcile::load_crosswalk(path, None, None).map_err(reconcile_failure)?),
        None => None,
    };
    let rules = match rules {
        Some(path) => kumosql_analysis::reconcile_rules::load_rules(path).or_fail("--rules")?,
        None => Vec::new(),
    };
    let tolerance = sides.tolerance.join(",");
    Ok(reconcile::ReconcileOptions {
        ignore: split_list(sides.ignore.as_deref()),
        crosswalk,
        rules,
        float_tolerance: sides.float_tolerance,
        float_relative: sides.float_relative,
        tolerance: (!tolerance.trim().is_empty()).then_some(tolerance),
        ..reconcile::ReconcileOptions::default()
    })
}

#[derive(Args, Debug)]
pub struct ReconcileArgs {
    #[command(flatten)]
    pub sides: SidesArgs,
    /// Known-difference rules (.yml/.yaml/.json), tried in the order listed.
    #[arg(long, value_name = "FILE")]
    pub rules: Option<PathBuf>,
    /// Also return a few keys of unexplained rows (off by default: key values can be sensitive).
    #[arg(long)]
    pub include_samples: bool,
    /// Keys per kind with --include-samples.
    #[arg(long, default_value_t = reconcile::DEFAULT_SAMPLE_LIMIT)]
    pub sample_limit: usize,
}

pub fn reconcile_cmd(args: &ReconcileArgs) -> Outcome {
    let mut options = reconcile_options(&args.sides, args.rules.as_deref())?;
    options.include_samples = args.include_samples;
    options.sample_limit = args.sample_limit;
    let engine_args = &args.sides.engine;
    let mut engine = Engine::open(engine_args)?;
    let (left, right, key) = (&args.sides.left, &args.sides.right, args.sides.key.as_str());
    if engine_args.dry_run || engine_args.sql_only {
        let plan = engine.with(|e| reconcile::plan_reconcile(left, right, &[key], e, &options))?;
        let text = engine.plan_text(&plan.sql, engine_args.dry_run && !engine_args.sql_only);
        write_both(&text, engine_args.output.as_deref())?;
        return Ok(OK);
    }
    let result = engine.with(|e| reconcile::reconcile(left, right, &[key], e, &options))?;
    write_both(&json_text(&result.to_json()), engine_args.output.as_deref())?;
    Ok(if result.ok() { OK } else { GATE })
}

fn write_both(text: &str, output: Option<&Path>) -> Result<(), Failure> {
    if let Some(path) = output {
        emit(text, Some(path))?;
    }
    emit(text, None)
}

#[derive(Args, Debug)]
pub struct RulesArgs {
    #[command(subcommand)]
    pub command: RulesCommand,
}

// Parsed once per process from the command line: boxing the larger variant would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum RulesCommand {
    /// Re-run the rules on current data in one query and flag stale ones (exit 3 when any is flagged).
    Check {
        /// The rules file (.yml/.yaml/.json).
        #[arg(long, value_name = "FILE")]
        rules: PathBuf,
        #[command(flatten)]
        sides: SidesArgs,
        /// Flag a rule that explains this many times its verified_count (a rule's max_growth_ratio overrides it).
        #[arg(long, default_value_t = reconcile::DEFAULT_GROWTH_FACTOR)]
        growth_factor: f64,
        /// ... and at least this many rows more.
        #[arg(long, default_value_t = reconcile::DEFAULT_MIN_GROWTH)]
        min_growth: u64,
    },
    /// Print the rules as JSON.
    List {
        /// The rules file (.yml/.yaml/.json).
        #[arg(long, value_name = "FILE")]
        rules: PathBuf,
    },
}

pub fn rules(args: &RulesArgs) -> Outcome {
    match &args.command {
        RulesCommand::List { rules } => {
            let rules = kumosql_analysis::reconcile_rules::load_rules(rules).or_fail("--rules")?;
            emit_json(
                &json!({"count": rules.len(), "rules": rules.iter().map(|r| r.to_json()).collect::<Vec<Value>>()}),
                None,
            )?;
            Ok(OK)
        }
        RulesCommand::Check {
            rules,
            sides,
            growth_factor,
            min_growth,
        } => {
            let options = reconcile_options(sides, Some(rules))?;
            let engine_args = &sides.engine;
            let mut engine = Engine::open(engine_args)?;
            let (left, right, key) = (&sides.left, &sides.right, sides.key.as_str());
            if engine_args.dry_run || engine_args.sql_only {
                let standalone = reconcile::ReconcileOptions {
                    standalone: true,
                    ..options.clone()
                };
                let plan = engine
                    .with(|e| reconcile::plan_reconcile(left, right, &[key], e, &standalone))?;
                let text =
                    engine.plan_text(&plan.sql, engine_args.dry_run && !engine_args.sql_only);
                write_both(&text, engine_args.output.as_deref())?;
                return Ok(OK);
            }
            let result = engine.with(|e| {
                reconcile::check_rules(
                    left,
                    right,
                    &[key],
                    e,
                    &options,
                    *growth_factor,
                    *min_growth,
                )
            })?;
            write_both(&json_text(&result.to_json()), engine_args.output.as_deref())?;
            Ok(if result.ok() { OK } else { GATE })
        }
    }
}

// ---------------------------------------------------------------------------------- key-check

#[derive(Args, Debug)]
pub struct KeyCheckArgs {
    /// project.dataset.table (or dataset.table in the billing project), a .sql file, or a SELECT/WITH query; with --file, a table NAME.
    pub table: String,
    /// The proposed key columns of TABLE, comma separated.
    #[arg(long)]
    pub key: String,
    /// The other table of a proposed join, in the same forms as TABLE.
    #[arg(long)]
    pub join: Option<String>,
    /// key_column=other_column pairs for --join, comma separated; a key column with the same name in the other table needs none.
    #[arg(long, requires = "join")]
    pub on: Option<String>,
    /// Also return the key values of the largest repeating groups (off by default: key values can be sensitive).
    #[arg(long)]
    pub include_samples: bool,
    /// How many of the largest repeating groups to list (at most 100).
    #[arg(long, default_value_t = kumosql_analysis::key_check::DEFAULT_TOP)]
    pub top: usize,
    #[command(flatten)]
    pub engine: EngineArgs,
}

/// `key-check`: is this a key? Duplicate groups, NULLs per key column and a proposed join's
/// fan-out in one read-only query: exit 0 when the key is unique and never NULL (and the join
/// repeats no row), 3 when it is not (or the query is over the byte cap).
pub fn key_check_cmd(args: &KeyCheckArgs) -> Outcome {
    use kumosql_analysis::key_check::{key_check, plan_key_check, KeyCheckOptions};
    let options = KeyCheckOptions {
        join: args.join.clone(),
        on: args.on.iter().cloned().collect(),
        include_samples: args.include_samples,
        top: args.top,
    };
    let keys = vec![args.key.clone()];
    let engine_args = &args.engine;
    let mut engine = Engine::open(engine_args)?;
    if engine_args.dry_run || engine_args.sql_only {
        let plan = engine.with(|e| plan_key_check(&args.table, &keys, e, &options))?;
        let text = engine.plan_text(&plan.sql, engine_args.dry_run && !engine_args.sql_only);
        write_both(&text, engine_args.output.as_deref())?;
        return Ok(OK);
    }
    let result = engine.with(|e| key_check(&args.table, &keys, e, &options))?;
    write_both(&json_text(&result.to_json()), engine_args.output.as_deref())?;
    Ok(if result.ok() { OK } else { GATE })
}

#[cfg(test)]
mod tests {
    use super::table_name_for;
    use std::path::Path;

    #[test]
    fn file_names_become_table_names() {
        assert_eq!(
            table_name_for(Path::new("daily-orders.csv")),
            "daily_orders"
        );
        assert_eq!(table_name_for(Path::new("2026 sales.json")), "t_2026_sales");
        assert_eq!(table_name_for(Path::new("---.csv")), "data");
    }
}
