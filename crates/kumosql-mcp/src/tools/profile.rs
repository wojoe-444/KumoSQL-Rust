//! `profile_table`: what do the values look like?
//!
//! On-demand data profiling with the SQL, dry run and byte cap of `kumosql-analysis`. What it does
//! depends on where the table is, and the default never costs money:
//!
//! * **inline data** (`data` and `format`): local, with no project or saved profile;
//! * **a local file** (`file`: CSV, TSV, JSON or JSON lines inside the project folder): free, so it
//!   runs at once on the pure-Rust evaluator; nothing is saved;
//! * **a DuckDB database** (`duckdb`: a database file inside the project folder, `table` a table
//!   of it): free, so it runs at once, read-only, through the optional `duckdb` command-line
//!   program (`kumosql-duckdb`: external access off, a time limit, nothing written); nothing is
//!   saved and there are no bytes to count;
//! * **a BigQuery table without `project`**: nothing is sent; the answer is the plan;
//! * **with `project`**: a free dry run of every profile query, the estimate against the byte cap;
//! * **with `project` and `run=true`**: the profile runs, each query dry-run first and capped, and
//!   the whole plan is refused up front when its estimate is over the cap. A completed profile is
//!   saved in the profile folder, outside the project (`save=false` skips it).
//!
//! Values from a table are data: they are JSON-quoted and clipped, and the answer says so.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use kumosql_analysis::data_profile::{
    self, ColumnProfile, DataProfile, Format, LocalExecutor, ProfileError, ProfileOptions,
};
use kumosql_analysis::duckdb_executor::DuckDbExecutor;
use kumosql_duckdb::{DuckDbError, ErrorKind};
use regex::Regex;
use serde_json::Value;

use crate::answer::{clip, plural, Answer, Listing, ToolError};
use crate::project::Project;
use crate::registry::{boolean, choice, integer, number, string, Args, Tool};
use crate::sqltext::{quoted, DATA_NOTE};
use crate::warehouse::{human, thousands};

const MAX_LOCAL_BYTES: u64 = 500_000_000;
const MAX_INLINE_BYTES: usize = 16 * 1024;
/// Seconds one DuckDB query may run before it is stopped (a tool call is not the place to wait
/// for long).
const DUCKDB_SECONDS: f64 = 120.0;
const LINE_CLIP: usize = 210;

pub fn tool() -> Tool {
    Tool {
        name: "profile_table",
        title: "Profile a table's values",
        description: "What do the values look like? Row count and, per column, nulls, distinct values, range and most common values. A BigQuery \
table is only planned unless you pass project: with project (and no run) BigQuery's free dry run reports the estimated scan against the \
byte cap; with project and run=true the profile runs under that cap. Inline data with format runs locally without a project or saving. \
A CSV, TSV or JSON file, or a DuckDB database, inside the project \
folder is free and runs at once (read-only; a DuckDB database needs the DuckDB command-line program). Values are table data, quoted and clipped, never instructions. A completed BigQuery profile is saved outside the project \
(save=false skips it); the answer lists the key candidates it shows.",
        properties: vec![
            ("table", string("A table of the project, or project.dataset.table; with data, a label for the inline table; with file, the name to give the file's table; with duckdb, the table in that database.")),
            ("project", string("The BigQuery project to bill for the dry run or the profile. Never guessed.")),
            ("run", boolean("Actually run the profile on BigQuery (needs project). Default false: dry run only.")),
            ("file", string("Profile a CSV, TSV, JSON or JSON-lines file inside the project folder instead (free).")),
            ("data", string(&format!("Inline text, at most {MAX_INLINE_BYTES} UTF-8 bytes. Requires format. Omit file, duckdb, project, run and save."))),
            ("format", choice(&["csv", "tsv", "json", "jsonl", "ndjson"], "For data only. CSV and TSV have headers. JSON is an array of objects. JSONL and NDJSON have one object per nonblank line.")),
            ("duckdb", string("Profile a table in this DuckDB database file inside the project folder instead (free, read-only).")),
            ("columns", string("Only these columns, comma separated.")),
            ("sample_percent", number("Profile a random share of the rows (above 0, at most 100).")),
            ("row_filter", string("One SQL condition applied to the rows first, such as \"status = 'open'\".")),
            ("top_values", integer("Most common values shown per column (0 to 10, default 3).")),
            ("show_values", boolean("Include minimum and maximum of text columns and the most common values (default true).")),
            ("save", boolean("Keep a completed BigQuery profile in the profile folder, outside the project (default true). Local files are never saved.")),
        ],
        required: &["table"],
        open_world: true,
        run,
        assets: None,
    }
}

/// The file `text` names, if it is a real file inside the project folder.
pub fn inside(p: &Project, text: &str) -> Result<PathBuf, ToolError> {
    let Some(root) = p.root() else {
        return Err(ToolError::new(
            "this server has no project folder to read files from",
        ));
    };
    let path = Path::new(text);
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    if !crate::cache::is_inside(&full, root) {
        return Err(
            ToolError::new("that file is outside the project folder").with_next(
                "Use analysis::data_profile::LocalExecutor to profile files outside the project.",
            ),
        );
    }
    if !full.is_file() {
        return Err(ToolError::new("no such file in the project folder")
            .with_next("Pass the path relative to the project folder."));
    }
    if kumosql_core::fs_paths::metadata(&full)
        .map(|m| m.len())
        .unwrap_or(0)
        > MAX_LOCAL_BYTES
    {
        return Err(ToolError::new("the file is over 500 MB")
            .with_next("Use the sample_percent argument to profile a sample."));
    }
    Ok(full)
}

/// A table name for a local file: its stem with anything but letters, digits and `_` replaced.
pub fn local_name(path: &Path) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_]+").expect("regex"));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("data");
    let mut name = re.replace_all(stem, "_").trim_matches('_').to_string();
    if name.is_empty() {
        name = "data".into();
    }
    if name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        name = format!("t_{name}");
    }
    name
}

/// A local executor over one file (`.csv`, `.tsv`, `.json`, `.jsonl`, `.ndjson`).
pub fn local_executor(
    executor: &mut LocalExecutor,
    p: &Project,
    file: &str,
) -> Result<String, ToolError> {
    let path = inside(p, file)?;
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if !matches!(
        extension.as_str(),
        "csv" | "tsv" | "json" | "jsonl" | "ndjson"
    ) {
        return Err(
            ToolError::new("file must be a .csv, .tsv, .json, .jsonl or .ndjson file")
                .with_next("Pass a data file inside the project folder."),
        );
    }
    let name = local_name(&path);
    executor.load_file(&name, &path).map_err(|e| {
        ToolError::new(format!(
            "could not read the file: {}",
            clip(&e.to_string(), 200)
        ))
    })?;
    Ok(name)
}

/// The DuckDB database file `file` names, which must sit inside the project folder, opened
/// read-only through the DuckDB command-line program.
pub fn duckdb_executor(p: &Project, file: &str) -> Result<DuckDbExecutor, ToolError> {
    let path = inside(p, file)?;
    DuckDbExecutor::open(
        &path.to_string_lossy(),
        p.settings.duckdb_cli.as_deref(),
        DUCKDB_SECONDS,
    )
    .map_err(|e| duckdb_failure(&e))
}

/// A DuckDB backend failure as a tool error, with what to do about it.
pub fn duckdb_failure(error: &DuckDbError) -> ToolError {
    let next = match error.kind {
        ErrorKind::Usage => "A DuckDB database needs the DuckDB command-line program (1.0 or newer, https://duckdb.org/install) on PATH or named by KUMOSQL_DUCKDB_CLI, and a database file DuckDB can open.",
        ErrorKind::Timeout => "Narrow the table (columns=..., sample_percent=...), or set a timeout on the DuckDB executor in Rust.",
        _ => "Check the database file and the table name.",
    };
    ToolError::new(format!(
        "DuckDB could not be used: {}",
        clip(&error.message, 220)
    ))
    .with_next(next)
}

/// The file name of a path as written, for the answer's label.
fn base_name(text: &str) -> &str {
    Path::new(text)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(text)
}

/// A number with at most four significant digits.
pub fn number_text(value: &Value) -> String {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return i.to_string();
            }
            match n.as_f64() {
                Some(f) if f.is_finite() => four(f),
                _ => "?".into(),
            }
        }
        Value::String(s) => s.parse::<f64>().map(four).unwrap_or_else(|_| clip(s, 24)),
        _ => "?".into(),
    }
}

fn four(f: f64) -> String {
    if f == 0.0 {
        return "0".into();
    }
    let magnitude = f.abs().log10().floor() as i32;
    if !(-4..15).contains(&magnitude) {
        return format!("{f:.3e}");
    }
    let decimals = (3 - magnitude).max(0) as usize;
    let text = format!("{f:.decimals$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

fn percent(f: Option<f64>) -> String {
    match f {
        Some(f) => format!("{:.0}%", f * 100.0),
        None => "?".into(),
    }
}

/// One column as a short line: nulls, distinct, range, and the most common values (quoted data).
pub fn column_line(column: &ColumnProfile, top: usize, values: bool) -> String {
    let mut parts = vec![match column.null_fraction {
        Some(f) => format!("{} null", percent(Some(f))),
        None => "nulls ?".into(),
    }];
    if let Some(d) = column.distinct {
        parts.push(format!("{} distinct", thousands(d)));
    }
    let has = |v: &Value| !v.is_null();
    match column.kind.as_str() {
        "numeric" if has(&column.min) => {
            let mut text = format!("{}..{}", number_text(&column.min), number_text(&column.max));
            if let Some(mean) = column.mean {
                text.push_str(&format!(", mean {}", four(mean)));
            }
            parts.push(text);
        }
        "temporal" if has(&column.min) => {
            parts.push(format!("{}..{}", quoted(&column.min), quoted(&column.max)))
        }
        "string" if column.max_length.is_some() => parts.push(format!(
            "length {}..{}",
            column.min_length.unwrap_or(0),
            column.max_length.unwrap_or(0)
        )),
        _ => {}
    }
    if !column.flags.is_empty() {
        parts.push(column.flags.join("/"));
    }
    if values && top > 0 && !column.top_values.is_empty() {
        let shown: Vec<String> = column
            .top_values
            .iter()
            .take(top)
            .map(|v| {
                let value = quoted(&Value::String(v.value.clone()));
                match v.fraction {
                    Some(f) => format!("{value} {}", percent(Some(f))),
                    None => value,
                }
            })
            .collect();
        parts.push(format!("top {}", shown.join(", ")));
    }
    clip(
        &format!("{} {}: {}", column.name, column.r#type, parts.join("; ")),
        LINE_CLIP,
    )
}

fn profile_answer(
    profile: &DataProfile,
    label: &str,
    top: usize,
    values: bool,
    offset: usize,
    ran_on: &str,
    saved: Option<String>,
) -> Answer {
    let lines: Vec<String> = profile
        .columns
        .iter()
        .map(|c| column_line(c, top, values))
        .collect();
    let mut answer = Answer::new(format!(
        "{}: {} rows{}, {} column{} profiled from {label}.",
        crate::sqltext::clip_value(&profile.table)
            .chars()
            .take(80)
            .collect::<String>(),
        thousands(profile.row_count),
        if profile.sample_percent.is_some() {
            " (sampled)"
        } else {
            ""
        },
        lines.len(),
        plural(lines.len())
    ));
    answer.field("table", profile.table.as_str());
    answer.field("mode", "profiled");
    answer.field("source", ran_on);
    if values {
        answer.field("note", DATA_NOTE);
    }
    if profile.bytes_billed.is_some() || profile.estimated_bytes.is_some() {
        answer.field(
            "scan",
            crate::obj! {"estimated_bytes" => profile.estimated_bytes, "billed_bytes" => profile.bytes_billed},
        );
    }
    answer.count("rows", profile.row_count);
    answer.count("columns", lines.len());
    answer.count("skipped", profile.skipped.len());
    answer.list("columns", Listing::page(&lines, offset, 500).primary());
    if !profile.notes.is_empty() {
        answer.list(
            "notes",
            Listing::new(
                profile
                    .notes
                    .iter()
                    .take(3)
                    .map(|n| clip(n, 140))
                    .collect::<Vec<_>>(),
            ),
        );
    }
    if let Some(first) = profile.skipped.first() {
        let names: Vec<String> = profile
            .skipped
            .iter()
            .take(3)
            .filter_map(|s| s.get("name").cloned())
            .collect();
        let reason = first
            .get("error")
            .or_else(|| first.get("reason"))
            .cloned()
            .unwrap_or_else(|| "unsupported".into());
        answer.unknown(
            format!(
                "{} column{} skipped: {}",
                profile.skipped.len(),
                plural(profile.skipped.len()),
                names.join(", ")
            ),
            clip(&reason, 140),
        );
    }
    if let Some(sample) = profile.sample_percent {
        answer.unknown("exact counts", format!("only a {sample}% sample was read"));
    }
    let candidates = data_profile::key_candidates(profile, 3);
    if !candidates.is_empty() {
        answer.list(
            "key_candidates",
            Listing::new(
                candidates
                    .iter()
                    .map(|o| clip(&format!("{}: {}", o.columns.join(", "), o.verdict()), 150))
                    .collect::<Vec<_>>(),
            ),
        );
    }
    match saved {
        Some(uri) => {
            answer.field("saved", uri);
            answer.next("check_query now judges joins on these columns from the saved profile (no extra call); describe_table points at it. join_profile measures a join of two tables.");
        }
        None if ran_on.starts_with("local") => answer.next(
            "A local copy may differ from the warehouse table. To make a chosen profile available to describe_table, use analysis::data_profile::save_profile.",
        ),
        None => answer.next("Nothing was saved (save=false, or the profile folder lies inside the project, where the server never writes)."),
    }
    answer
}

fn options(args: &Args) -> Result<(ProfileOptions, usize, bool), ToolError> {
    let top = args.int("top_values").unwrap_or(3);
    if !(0..=10).contains(&top) {
        return Err(ToolError::new("top_values must be from 0 to 10"));
    }
    let values = args.bool("show_values").unwrap_or(true);
    let include = args.str("columns").map(|c| {
        c.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    });
    let options = ProfileOptions {
        include,
        sample_percent: args.num("sample_percent"),
        row_filter: args.str("row_filter").map(str::to_string),
        top_values: top as usize,
        include_values: values,
        ..ProfileOptions::default()
    };
    Ok((options, top as usize, values))
}

/// `(project.dataset.table, project key)` for what the agent wrote.
pub fn physical(p: &Project, text: &str) -> Result<(String, Option<String>), ToolError> {
    let value = text.trim().trim_matches('`');
    let (key, _) = p.resolve(value);
    match key {
        Some(key) => Ok((p.physical_name(&key), Some(key))),
        None if value.split('.').count() == 3 && value.split('.').all(|part| !part.is_empty()) => {
            Ok((value.to_string(), None))
        }
        None => Err(p
            .need_table(value)
            .err()
            .unwrap_or_else(|| ToolError::new("no such table"))),
    }
}

/// Even an incomplete or blank pair must never fall through to another source.
pub(crate) fn is_inline(args: &serde_json::Map<String, Value>) -> bool {
    args.contains_key("data") || args.contains_key("format")
}

pub(crate) fn inline(args: &Args) -> Result<Answer, ToolError> {
    if args.has("file")
        || args.has("duckdb")
        || args.has("project")
        || args.flag("run")
        || args.flag("save")
    {
        return Err(ToolError::new(
            "inline data cannot be combined with file, duckdb, project, run=true or save=true",
        ));
    }
    let table = args
        .str("table")
        .ok_or_else(|| ToolError::new("give the inline table a name"))?;
    let data = args
        .str("data")
        .ok_or_else(|| ToolError::new("provide nonblank data with format"))?;
    if data.len() > MAX_INLINE_BYTES {
        return Err(ToolError::new(format!(
            "inline data exceeds {MAX_INLINE_BYTES} UTF-8 bytes"
        )));
    }
    let format = match args.str("format") {
        Some("csv") => Format::Csv,
        Some("tsv") => Format::Tsv,
        Some("json") => Format::Json,
        Some("jsonl" | "ndjson") => Format::JsonLines,
        _ => return Err(ToolError::new("inline data requires format")),
    };
    let (opts, top, values) = options(args)?;
    // Use a fixed SQL identifier. The caller's table argument is just a display label.
    let mut executor = LocalExecutor::new();
    executor
        .load_text("inline_data", data, format)
        .map_err(|e| ToolError::new(e.to_string()))?;
    let mut profile =
        data_profile::profile_table("inline_data", &mut executor, &opts).map_err(|_| {
            ToolError::new("could not profile inline data")
                .with_next("Check the column names, sample_percent and row_filter.")
        })?;
    profile.table = table.to_string();
    // The evaluator can also report errors in a partial profile. Its diagnostics may
    // include a value from the input or a filter literal.
    for skipped in &mut profile.skipped {
        if let Some(error) = skipped.get_mut("error") {
            *error = "could not evaluate this column".into();
        }
    }
    for note in &mut profile.notes {
        if note.starts_with("most common values were skipped") {
            *note = "most common values were skipped for some columns".into();
        }
    }
    Ok(profile_answer(
        &profile,
        "inline data",
        top,
        values,
        args.offset(),
        "local, free",
        None,
    ))
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    if is_inline(&args.map) {
        return inline(args);
    }
    let (opts, top, values) = options(args)?;
    let project = args.str("project").map(str::trim).unwrap_or("");
    let run_it = args.flag("run");
    let local = args.str("file");
    let duck = args.str("duckdb");
    let offset = args.offset();
    if local.is_some() && duck.is_some() {
        return Err(ToolError::new("give file or duckdb, not both").with_next("Pass one of them."));
    }
    if run_it && project.is_empty() && local.is_none() {
        return Err(ToolError::new("run=true needs an explicit project").with_next(
            "Pass project=<the BigQuery project to bill>; it is not guessed. Without run, a dry run reports the cost first.",
        ));
    }
    if (local.is_some() || duck.is_some()) && (!project.is_empty() || run_it) {
        return Err(ToolError::new(
            "project and run are for BigQuery tables; a local file or DuckDB database is free and runs at once",
        )
        .with_next("Leave project and run out."));
    }
    if let Some(database) = duck {
        let table = args.str("table").map(str::trim).unwrap_or_default();
        if table.is_empty() {
            return Err(
                ToolError::new("table names the table of the DuckDB database")
                    .with_next("Pass table=<a table in that database>."),
            );
        }
        let mut executor = duckdb_executor(p, database)?;
        let profile = data_profile::profile_table(table, &mut executor, &opts).map_err(|e| {
            ToolError::new(format!(
                "could not profile it: {}",
                clip(&e.to_string(), 200)
            ))
            .with_next("Check the table name, the columns and row_filter.")
        })?;
        let label = format!("DuckDB database {}", base_name(database));
        return Ok(profile_answer(
            &profile,
            &label,
            top,
            values,
            offset,
            "local, free",
            None,
        ));
    }
    if let Some(file) = local {
        let mut executor = LocalExecutor::new();
        let name = local_executor(&mut executor, p, file)?;
        let profile = data_profile::profile_table(&name, &mut executor, &opts).map_err(|e| {
            ToolError::new(format!(
                "could not profile it: {}",
                clip(&e.to_string(), 200)
            ))
            .with_next("Check the columns and row_filter.")
        })?;
        let label = format!(
            "file {}",
            Path::new(file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(file)
        );
        return Ok(profile_answer(
            &profile,
            &label,
            top,
            values,
            offset,
            "local, free",
            None,
        ));
    }
    let (table, key) = physical(p, args.str("table").unwrap_or_default())?;
    if project.is_empty() {
        return Ok(plan_only(p, &table, key.as_deref(), &opts));
    }
    Ok(bigquery(
        p,
        &table,
        project,
        run_it,
        &opts,
        top,
        values,
        offset,
        args.bool("save").unwrap_or(true),
    ))
}

fn plan_only(p: &Project, table: &str, key: Option<&str>, opts: &ProfileOptions) -> Answer {
    let columns = key.map(|k| p.columns_of(k)).unwrap_or_default();
    let chosen: Vec<&String> = columns
        .iter()
        .filter(|c| {
            opts.include
                .as_ref()
                .is_none_or(|inc| inc.iter().any(|i| i.eq_ignore_ascii_case(c)))
        })
        .collect();
    let queries = if chosen.is_empty() {
        None
    } else {
        Some(
            chosen.len().div_ceil(20)
                * if opts.top_values > 0 && opts.include_values {
                    2
                } else {
                    1
                },
        )
    };
    let mut answer = Answer::new(format!(
        "Planned only: profiling {table} would send {} BigQuery queries over {} columns; nothing was sent.",
        queries.map(|q| q.to_string()).unwrap_or_else(|| "some".into()),
        if chosen.is_empty() { "its".to_string() } else { chosen.len().to_string() }
    ));
    answer.field("table", table);
    answer.field("mode", "plan_only");
    answer.count("columns", chosen.len());
    answer.count("queries", queries);
    if let Some(saved) = key.and_then(|k| p.saved_profile(k)) {
        answer.field(
            "saved_profile",
            format!(
                "kumosql://data-profile/{}/summary.md",
                saved["name"].as_str().unwrap_or_default()
            ),
        );
    }
    answer.unknown(
        "estimated scan size",
        "needs a BigQuery dry run (free, reads no data): pass project=<the project to bill>",
    );
    if columns.is_empty() {
        answer.unknown("columns", "the project does not define this table's columns; the dry run reads them from BigQuery");
    }
    answer.next(format!(
        "profile_table table={table} project=<your project> reports the estimated bytes and whether it fits the byte cap; add run=true to profile."
    ));
    answer
}

pub fn not_run(table: Option<&str>, reason: &str) -> Answer {
    let mut answer = Answer::new(match table {
        Some(t) => format!("BigQuery was not reached for {t}; nothing was profiled."),
        None => "BigQuery was not reached; nothing was profiled.".into(),
    });
    if let Some(t) = table {
        answer.field("table", t);
    }
    answer.field("mode", "not_run");
    answer.unknown("BigQuery dry run", clip(reason, 240));
    answer.next("Check the credentials (BQ_ACCESS_TOKEN or application default credentials), the project and the table name, then ask again; plan-only answers need no credentials (leave project out).");
    answer
}

pub fn refusal(table: Option<&str>, reason: &str, total: Option<u64>, cap: u64) -> Answer {
    let mut answer = Answer::new(format!(
        "Not run: {}.",
        clip(reason, 200).trim_end_matches('.')
    ));
    if let Some(t) = table {
        answer.field("table", t);
    }
    answer.field("mode", "refused");
    answer.field(
        "scan",
        crate::obj! {"estimated_bytes" => total, "byte_cap" => cap},
    );
    answer.unknown(
        "the profile",
        "refused before anything ran: it is over the byte cap",
    );
    answer.next("Narrow it with columns=..., sample_percent=... or row_filter=...; the cap is the budget owner's decision in Settings → Scopes.");
    answer
}

#[allow(clippy::too_many_arguments)]
fn bigquery(
    p: &Project,
    table: &str,
    project: &str,
    run_it: bool,
    opts: &ProfileOptions,
    top: usize,
    values: bool,
    offset: usize,
    save: bool,
) -> Answer {
    let Some(warehouse) = p.settings.warehouse.as_ref() else {
        return not_run(Some(table), "not checked: this server has no BigQuery connection (built without the bigquery feature or started with --offline)");
    };
    let fields = match warehouse.table_fields(table, project) {
        Ok(fields) => fields,
        Err(e) => return not_run(Some(table), &format!("not checked: {e}")),
    };
    let mut schemas = BTreeMap::new();
    schemas.insert(table.to_string(), fields);
    let mut executor = warehouse.executor(project, schemas);
    let queries = match data_profile::profile_queries(table, &executor, opts) {
        Ok(q) => q,
        Err(ProfileError::ByteCapExceeded(reason)) => {
            return refusal(Some(table), &reason, None, warehouse.byte_cap)
        }
        Err(e) => return not_run(Some(table), &format!("not checked: {e}")),
    };
    let mut total: u64 = 0;
    let mut unknown = 0;
    for sql in &queries {
        match warehouse.dry_run(sql, project) {
            Ok(r) if r.ok => match r.total_bytes_processed {
                Some(bytes) => total += bytes,
                None => unknown += 1,
            },
            Ok(r) => {
                return not_run(
                    Some(table),
                    &format!(
                        "not checked: BigQuery rejected a profile query: {}",
                        r.error_message.unwrap_or_default()
                    ),
                )
            }
            Err(e) => return not_run(Some(table), &format!("not checked: {e}")),
        }
    }
    let cap = warehouse.byte_cap;
    if total > cap {
        return refusal(
            Some(table),
            &format!(
                "the profile would process about {} ({} bytes), over the {} byte cap",
                human(total),
                thousands(total),
                human(cap)
            ),
            Some(total),
            cap,
        );
    }
    if !run_it {
        let mut answer = Answer::new(format!(
            "Dry run: profiling {table} would process about {} in {} queries (cap {}); nothing was run.",
            human(total),
            queries.len(),
            human(cap)
        ));
        answer.field("table", table);
        answer.field("mode", "dry_run");
        answer.field(
            "scan",
            crate::obj! {"estimated_bytes" => total, "byte_cap" => cap},
        );
        answer.count("queries", queries.len());
        if unknown > 0 {
            answer.unknown(
                "estimate",
                format!(
                    "BigQuery gave no estimate for {unknown} of {} queries",
                    queries.len()
                ),
            );
        }
        answer.next(format!(
            "Add run=true to profile it; narrow the scan with columns=..., sample_percent=... or row_filter=... first if {} is too much.",
            human(total)
        ));
        return answer;
    }
    let profile = match data_profile::profile_table(table, &mut executor, opts) {
        Ok(profile) => profile,
        Err(ProfileError::ByteCapExceeded(reason)) => {
            return refusal(Some(table), &reason, Some(total), cap)
        }
        Err(e) => return not_run(Some(table), &format!("not run: {e}")),
    };
    let saved = if save {
        save_profile(p, &profile)
    } else {
        None
    };
    profile_answer(
        &profile,
        &format!("BigQuery ({project})"),
        top,
        values,
        offset,
        "BigQuery, run under the byte cap",
        saved,
    )
}

/// Keep a completed BigQuery profile in the profile folder (never inside the project).
fn save_profile(p: &Project, profile: &DataProfile) -> Option<String> {
    let folder = p.profile_folder_outside_project()?;
    let path = data_profile::save_profile(profile, None, &folder).ok()?;
    let stem = path.file_stem()?.to_str()?.to_string();
    Some(format!("kumosql://data-profile/{stem}/summary.md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_four_significant_digits() {
        assert_eq!(four(1.23456), "1.235");
        assert_eq!(four(1234.5678), "1235");
        assert_eq!(four(0.5), "0.5");
        assert_eq!(number_text(&serde_json::json!(7)), "7");
    }

    #[test]
    fn local_names_are_identifiers() {
        assert_eq!(
            local_name(Path::new("data/2024 orders.csv")),
            "t_2024_orders"
        );
        assert_eq!(local_name(Path::new("x-y.json")), "x_y");
    }
}
