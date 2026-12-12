//! `join_profile`: what does joining these two tables on these keys do?
//!
//! One query answers what took several rounds of hand-written SQL: the rows of each side, whether
//! the keys are unique on each side (the cardinality class `1:1`, `1:N`, `N:1`, `N:M`), how many
//! rows find a partner each way, how many keys are NULL, and with `split_by` where the unmatched
//! rows are. Each side is grouped by its key once and the whole population is counted (no `LIMIT`,
//! no sample), so the same call gives the same numbers. It follows the gate of `profile_table`:
//! planned only without `project`, a free dry run with it, a capped run only with `run=true`, and a
//! completed BigQuery run is saved outside the project so `check_query` can judge joins from it.
//! Two local files inside the project folder (`left_file`, `right_file`) run at once, free; so do two
//! tables of a DuckDB database file inside the project folder (`duckdb`), read-only, through the
//! optional `duckdb` command-line program. A pair of inline row arrays runs in memory without a
//! project, files or warehouse access.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use kumosql_analysis::data_profile::{self, Executor, LocalExecutor, ProfileError};
use regex::Regex;
use serde_json::{json, Value};

use crate::answer::{clip, Answer, Listing, ToolError};

use crate::project::Project;
use crate::registry::{boolean, integer, string, Args, Tool};
use crate::sqltext::{quoted, DATA_NOTE};
use crate::tools::profile::{duckdb_executor, local_executor, not_run, physical, refusal};
use crate::warehouse::{human, thousands};

const MAX_KEYS: usize = 6;
pub(crate) const MAX_INLINE_BYTES: u64 = 5_000_000;
const MAX_INLINE_ROWS: usize = 10_000;
const DEFAULT_TOP: i64 = 5;
const MAX_TOP: i64 = 20;
const SUMMARY: [&str; 14] = [
    "lr", "ln", "lk", "ld", "lx", "rr", "rn", "rk", "rd", "rx", "mk", "lm", "rm", "jr",
];

pub fn tool() -> Tool {
    let rows = |side: &str| {
        json!({
            "type": "array", "items": {"type": "object"}, "minItems": 1,
            "description": format!("Inline {side} rows. Pass both left_rows and right_rows, up to {MAX_INLINE_ROWS} rows and {MAX_INLINE_BYTES} compact JSON bytes combined. Use scalar keys and split values. Omit left, right, file, DuckDB and billing arguments.")
        })
    };
    Tool {
        name: "join_profile",
        title: "Profile a join of two tables",
        description: "What does joining these two tables on these keys do? One query returns the row counts, the cardinality class (1:1, 1:N, \
N:1, N:M), the share of rows that find a partner each way, the null-key share and, with split_by, where the unmatched rows are. The \
whole population is counted. Inline left_rows and right_rows run in memory without a project or saving. For warehouse tables, with project (and no run) BigQuery's free \
dry run reports the estimated scan against the byte cap; with project and run=true it runs under that cap and the result is saved \
outside the project, so check_query judges later joins of these tables from it. Two CSV/TSV/JSON files (left_file, right_file) or two \
tables of a DuckDB database (duckdb) inside the project folder are free and run at once (a DuckDB database needs the DuckDB command-line program).",
        properties: vec![
            ("left", string("The left table: a table of the project, project.dataset.table, or dataset.table (read in the project's default project).")),
            ("right", string("The right table, written the same way.")),
            ("left_rows", rows("left")),
            ("right_rows", rows("right")),
            ("keys", string("Join columns, comma separated: a name used on both sides, or left_column=right_column (customer_id=id).")),
            ("split_by", string("A column to count unmatched rows by (the left table's unless written right.column). Values are table data.")),
            ("top", integer(&format!("How many split_by values to show (1 to {MAX_TOP}, default {DEFAULT_TOP})."))),
            ("project", string("The BigQuery project to bill for the dry run or the profile. Never guessed.")),
            ("run", boolean("Actually run the query on BigQuery (needs project). Default false: dry run only.")),
            ("left_file", string("Instead of BigQuery: a CSV, TSV or JSON file inside the project folder holding the left table (free).")),
            ("right_file", string("With left_file: the file holding the right table.")),
            ("duckdb", string("Instead: a DuckDB database file inside the project folder; left and right are tables of it (free, read-only).")),
        ],
        required: &["keys"],
        open_world: true,
        run,
        assets: None,
    }
}

fn name_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("regex"))
}

/// `"a, b=c"` as `[("a", "a"), ("b", "c")]`.
pub fn parse_keys(text: &str) -> Result<Vec<(String, String)>, ToolError> {
    let mut pairs = Vec::new();
    for item in text.split(',') {
        if item.trim().is_empty() {
            continue;
        }
        let (left, right) = match item.split_once('=') {
            Some((l, r)) => (
                l.trim().trim_matches('`').to_string(),
                r.trim().trim_matches('`').to_string(),
            ),
            None => (
                item.trim().trim_matches('`').to_string(),
                item.trim().trim_matches('`').to_string(),
            ),
        };
        if !name_pattern().is_match(&left) || !name_pattern().is_match(&right) {
            return Err(ToolError::new(format!(
                "{:?} is not a column name (or left=right pair)",
                clip(item.trim(), 40)
            ))
            .with_next(
                "Pass plain column names: keys=order_id or keys=customer_id=id, comma separated.",
            ));
        }
        pairs.push((left, right));
    }
    if pairs.is_empty() {
        return Err(ToolError::new("keys names no column")
            .with_next("Pass keys=<column>, or keys=<left column>=<right column>; several separated by commas."));
    }
    if pairs.len() > MAX_KEYS {
        return Err(ToolError::new(format!("at most {MAX_KEYS} key columns")));
    }
    Ok(pairs)
}

/// `("left", "order_week")` for `split_by=order_week` or `left.order_week`.
pub fn parse_split(text: Option<&str>) -> Result<Option<(String, String)>, ToolError> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let (side, column) = match text.rsplit_once('.') {
        Some((s, c)) => (
            s.trim().to_lowercase(),
            c.trim().trim_matches('`').to_string(),
        ),
        None => ("left".to_string(), text.trim_matches('`').to_string()),
    };
    if !matches!(side.as_str(), "left" | "right") || !name_pattern().is_match(&column) {
        return Err(ToolError::new(
            "split_by is one column name, optionally left.column or right.column",
        )
        .with_next("Example: split_by=order_week (a column of the left table)."));
    }
    Ok(Some((side, column)))
}

fn ident(name: &str) -> String {
    format!("`{name}`")
}

fn keys_text(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(a, b)| {
            if a == b {
                a.clone()
            } else {
                format!("{a}={b}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn keys_argument(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(a, b)| {
            if a == b {
                a.clone()
            } else {
                format!("{a}={b}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The one query, as its pieces (one common table expression each, then the final select).
pub fn build_sql(
    left_sql: &str,
    right_sql: &str,
    pairs: &[(String, String)],
    split: Option<&(String, String)>,
    top: i64,
) -> Vec<String> {
    let ks: Vec<String> = (0..pairs.len()).map(|i| format!("k{i}")).collect();
    let side = |prefix: &str, table: &str, columns: Vec<&String>, which: &str| {
        let mut select: Vec<String> = columns
            .iter()
            .zip(&ks)
            .map(|(c, k)| format!("{} AS {k}", ident(c)))
            .collect();
        if let Some((s, column)) = split {
            if s == which {
                select.push(format!("{} AS s", ident(column)));
            }
        }
        format!("{prefix} AS (SELECT {} FROM {table})", select.join(", "))
    };
    let grouped = |prefix: &str| {
        let ok: Vec<String> = ks.iter().map(|k| format!("{k} IS NOT NULL")).collect();
        format!(
            "{prefix}g AS (SELECT {group}, COUNT(*) AS n, ({}) AS ok FROM {prefix} GROUP BY {group})",
            ok.join(" AND "),
            group = ks.join(", ")
        )
    };
    let stats = |prefix: &str| {
        format!(
            "{prefix}s AS (SELECT SUM(n) AS r, SUM(CASE WHEN ok THEN 0 ELSE n END) AS nu, SUM(CASE WHEN ok THEN 1 ELSE 0 END) AS k, \
SUM(CASE WHEN ok THEN n - 1 ELSE 0 END) AS d, MAX(CASE WHEN ok THEN n ELSE 0 END) AS x FROM {prefix}g)"
        )
    };
    let on: Vec<String> = ks.iter().map(|k| format!("a.{k} = b.{k}")).collect();
    let join = format!(
        "j AS (SELECT COUNT(*) AS mk, SUM(a.n) AS lm, SUM(b.n) AS rm, SUM(a.n * b.n) AS jr FROM lg a JOIN rg b ON {})",
        on.join(" AND ")
    );
    let mut parts = vec![
        side("l", left_sql, pairs.iter().map(|p| &p.0).collect(), "left"),
        side(
            "r",
            right_sql,
            pairs.iter().map(|p| &p.1).collect(),
            "right",
        ),
        grouped("l"),
        grouped("r"),
        stats("l"),
        stats("r"),
        join,
    ];
    let mut numbers: Vec<String> = Vec::new();
    for prefix in ["l", "r"] {
        for (column, name) in [("r", "r"), ("nu", "n"), ("k", "k"), ("d", "d"), ("x", "x")] {
            numbers.push(format!("{prefix}s.{column} AS {prefix}{name}"));
        }
    }
    for c in ["mk", "lm", "rm", "jr"] {
        numbers.push(format!("j.{c} AS {c}"));
    }
    let mut last = format!(
        "SELECT 'summary' AS kind, '' AS v, {} FROM ls, rs, j",
        numbers.join(", ")
    );
    if let Some((s, _)) = split {
        let (mine, other) = if s == "left" {
            ("l", "rg")
        } else {
            ("r", "lg")
        };
        let on: Vec<String> = ks.iter().map(|k| format!("x.{k} = o.{k}")).collect();
        parts.push(format!(
            "sp AS (SELECT CAST(x.s AS STRING) AS v, COUNT(*) AS t, SUM(CASE WHEN o.n IS NULL THEN 1 ELSE 0 END) AS u FROM {mine} x LEFT JOIN {other} o ON {} GROUP BY x.s ORDER BY u DESC, v LIMIT {top})",
            on.join(" AND ")
        ));
        let nulls = ", NULL".repeat(SUMMARY.len() - 2);
        last.push_str(&format!(
            " UNION ALL SELECT 'split', v, t, u{nulls} FROM sp"
        ));
    }
    let mut out = vec![format!("WITH {},", parts[0])];
    for part in &parts[1..parts.len() - 1] {
        out.push(format!("{part},"));
    }
    out.push(parts[parts.len() - 1].clone());
    out.push(last);
    out
}

fn int_of(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map(|f| f.max(0.0) as u64)
            .unwrap_or(0),
        _ => 0,
    }
}

fn rate(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| ((part as f64 / whole as f64) * 1e6).round() / 1e6)
}

/// The numbers of one join, read from the rows of [`build_sql`].
#[derive(Debug, Clone)]
pub struct JoinResult {
    pub left: String,
    pub right: String,
    pub keys: Vec<(String, String)>,
    pub sides: BTreeMap<&'static str, BTreeMap<&'static str, Option<f64>>>,
    pub matched_keys: u64,
    pub join_rows: u64,
    pub split_by: Option<(String, String)>,
    pub unmatched_by: Vec<(Value, u64, u64)>,
    pub generated_at: String,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
}

impl JoinResult {
    fn side(&self, side: &str, name: &str) -> u64 {
        self.sides
            .get(side)
            .and_then(|s| s.get(name))
            .copied()
            .flatten()
            .unwrap_or(0.0) as u64
    }

    fn rate_of(&self, side: &str, name: &str) -> Option<f64> {
        self.sides
            .get(side)
            .and_then(|s| s.get(name))
            .copied()
            .flatten()
    }

    /// `1:1`, `1:N`, `N:1`, `N:M` or `unknown`, judged on whole tables.
    pub fn cardinality(&self) -> &'static str {
        if self.side("left", "distinct_keys") == 0 || self.side("right", "distinct_keys") == 0 {
            return "unknown";
        }
        match (
            self.side("left", "duplicate_rows") == 0,
            self.side("right", "duplicate_rows") == 0,
        ) {
            (true, true) => "1:1",
            (true, false) => "1:N",
            (false, true) => "N:1",
            (false, false) => "N:M",
        }
    }

    /// The record saved under `join-profiles` (it also gives `check_query` its key measurements).
    pub fn record(&self) -> Value {
        let keys: Vec<Vec<String>> = self
            .keys
            .iter()
            .map(|(a, b)| vec![a.clone(), b.clone()])
            .collect();
        let name = data_profile::join_name(&self.left, &self.right, &keys);
        let side = |s: &str| {
            json!({
                "rows": self.side(s, "rows"), "null_key_rows": self.side(s, "null_key_rows"), "distinct_keys": self.side(s, "distinct_keys"),
                "duplicate_rows": self.side(s, "duplicate_rows"), "max_rows_per_key": self.side(s, "max_rows_per_key"),
                "matched_rows": self.side(s, "matched_rows"), "match_rate": self.rate_of(s, "match_rate"),
                "null_key_rate": self.rate_of(s, "null_key_rate"),
            })
        };
        json!({
            "name": name,
            "left": self.left, "right": self.right, "keys": keys,
            "left_columns": self.keys.iter().map(|k| k.0.clone()).collect::<Vec<_>>(),
            "right_columns": self.keys.iter().map(|k| k.1.clone()).collect::<Vec<_>>(),
            "left_rows": self.side("left", "rows"), "left_null_rows": self.side("left", "null_key_rows"),
            "left_duplicate_rows": self.side("left", "duplicate_rows"),
            "right_rows": self.side("right", "rows"), "right_null_rows": self.side("right", "null_key_rows"),
            "right_duplicate_rows": self.side("right", "duplicate_rows"),
            "generated_at": self.generated_at, "dialect": "bigquery",
            "sides": {"left": side("left"), "right": side("right")},
            "matched_keys": self.matched_keys, "join_rows": self.join_rows, "cardinality": self.cardinality(),
            "split_by": self.split_by.as_ref().map(|(s, c)| vec![s.clone(), c.clone()]),
            "unmatched_by": self.unmatched_by.iter().map(|(v, rows, unmatched)| json!({"value": v, "rows": rows, "unmatched": unmatched})).collect::<Vec<_>>(),
            "estimated_bytes": self.estimated_bytes, "bytes_billed": self.bytes_billed,
        })
    }
}

/// Read the result rows of [`build_sql`].
pub fn read_rows(
    rows: &[BTreeMap<String, Value>],
    left: &str,
    right: &str,
    pairs: &[(String, String)],
    split: Option<(String, String)>,
    top: i64,
) -> Result<JoinResult, String> {
    let summary = rows
        .iter()
        .find(|r| r.get("kind").and_then(Value::as_str) == Some("summary"))
        .ok_or("the join profile query returned no summary row")?;
    let n = |name: &str| int_of(summary.get(name));
    let mut sides = BTreeMap::new();
    for (side, p, matched) in [("left", "l", "lm"), ("right", "r", "rm")] {
        let rows_ = n(&format!("{p}r"));
        let matched = n(matched);
        let nulls = n(&format!("{p}n"));
        let mut s: BTreeMap<&'static str, Option<f64>> = BTreeMap::new();
        s.insert("rows", Some(rows_ as f64));
        s.insert("null_key_rows", Some(nulls as f64));
        s.insert("distinct_keys", Some(n(&format!("{p}k")) as f64));
        s.insert("duplicate_rows", Some(n(&format!("{p}d")) as f64));
        s.insert("max_rows_per_key", Some(n(&format!("{p}x")) as f64));
        s.insert("matched_rows", Some(matched as f64));
        s.insert("match_rate", rate(matched, rows_));
        s.insert("null_key_rate", rate(nulls, rows_));
        sides.insert(side, s);
    }
    let mut found: Vec<(Value, u64, u64)> = rows
        .iter()
        .filter(|r| r.get("kind").and_then(Value::as_str) == Some("split"))
        .map(|r| {
            (
                r.get("v").cloned().unwrap_or(Value::Null),
                int_of(r.get("lr")),
                int_of(r.get("ln")),
            )
        })
        .filter(|(_, _, u)| *u > 0)
        .collect();
    found.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
    });
    found.truncate(top.max(0) as usize);
    Ok(JoinResult {
        left: left.to_string(),
        right: right.to_string(),
        keys: pairs.to_vec(),
        sides,
        matched_keys: n("mk"),
        join_rows: n("jr"),
        split_by: split,
        unmatched_by: found,
        generated_at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        estimated_bytes: None,
        bytes_billed: None,
    })
}

fn pct(f: Option<f64>) -> String {
    match f {
        None => "?".into(),
        Some(f) if f > 0.0 && f < 0.0001 => data_profile::percent(f),
        Some(f) => format!("{:.1}%", f * 100.0),
    }
}

fn result_answer(result: &JoinResult, mode: &str, source: &str, saved: Option<String>) -> Answer {
    let short = crate::reasons::bare;
    let class = result.cardinality();
    let mut answer = Answer::new(format!(
        "{} to {} on {}: {class}; {} of {} rows and {} of {} rows find a partner; an inner join returns {} rows.",
        short(&result.left),
        short(&result.right),
        keys_text(&result.keys),
        pct(result.rate_of("left", "match_rate")),
        short(&result.left),
        pct(result.rate_of("right", "match_rate")),
        short(&result.right),
        thousands(result.join_rows)
    ));
    answer.field("mode", mode);
    answer.field("source", source);
    answer.field("cardinality", class);
    answer.field("join_rows", result.join_rows);
    for (label, table) in [("left", &result.left), ("right", &result.right)] {
        answer.field(
            label,
            crate::obj! {
                "table" => clip(table, 80),
                "rows" => result.side(label, "rows"),
                "unmatched_rows" => result.side(label, "rows").saturating_sub(result.side(label, "matched_rows")),
                "null_key_rate" => result.rate_of(label, "null_key_rate"),
                "distinct_keys" => result.side(label, "distinct_keys"),
                "duplicate_rows" => result.side(label, "duplicate_rows"),
                "max_rows_per_key" => result.side(label, "max_rows_per_key"),
                "match_rate" => result.rate_of(label, "match_rate"),
            },
        );
    }
    if result.estimated_bytes.is_some() || result.bytes_billed.is_some() {
        answer.field("scan", crate::obj! {"estimated_bytes" => result.estimated_bytes, "billed_bytes" => result.bytes_billed});
    }
    if let Some(uri) = &saved {
        answer.field("saved", uri.as_str());
    }
    if let Some((side, column)) = &result.split_by {
        let total = result
            .side(side, "rows")
            .saturating_sub(result.side(side, "matched_rows"));
        answer.field("split_by", format!("{side}.{column}"));
        answer.field("unmatched_rows", total);
        answer.field("note", DATA_NOTE);
        let lines: Vec<String> = result
            .unmatched_by
            .iter()
            .map(|(v, rows, unmatched)| {
                format!(
                    "{}: {} of {} unmatched ({})",
                    quoted(v),
                    thousands(*unmatched),
                    thousands(*rows),
                    pct(rate(*unmatched, *rows))
                )
            })
            .collect();
        answer.list("unmatched_by", Listing::new(lines).primary());
    }
    if matches!(class, "N:M" | "1:N") {
        answer.unknown(
            "which key values repeat",
            format!(
                "{} has {} repeated key rows (up to {} per key): a join repeats each matching {} row",
                short(&result.right),
                thousands(result.side("right", "duplicate_rows")),
                thousands(result.side("right", "max_rows_per_key")),
                short(&result.left)
            ),
        );
    }
    if class == "unknown" {
        answer.unknown("the cardinality class", "a side has no non-null key values");
    }
    if matches!(class, "N:1" | "N:M") && result.side("left", "duplicate_rows") > 0 {
        answer.unknown(
            "whether the left key is a grain",
            format!(
                "{} repeats its key on {} rows",
                short(&result.left),
                thousands(result.side("left", "duplicate_rows"))
            ),
        );
    }
    if saved.is_some() {
        answer.next("check_query now judges joins of these tables on these keys from this result (no extra call).");
    } else if source == "inline" {
        answer.next(
            "This profile applies only to the supplied rows. Repeat with new rows to refresh it.",
        );
    } else if mode == "profiled" {
        answer.next("This local run was not saved: a local copy need not hold the warehouse table's rows. Run it on BigQuery (project=..., run=true) to have check_query use it.");
    }
    if matches!(class, "N:M" | "1:N") {
        answer.next(format!(
            "Reduce {} to one row per ({}) before joining, or aggregate after the join knowing the rows repeat.",
            short(&result.right),
            keys_text(&result.keys)
        ));
    } else if result.split_by.is_none() && result.rate_of("left", "match_rate").unwrap_or(1.0) < 1.0
    {
        answer.next(format!(
            "Add split_by=<a column of {}> to see where its unmatched rows are.",
            short(&result.left)
        ));
    }
    answer
}

/// `project.dataset.table` for what the agent wrote: a project table, a full name, or
/// `dataset.table` read in the default project.
fn physical_join(p: &Project, text: &str) -> Result<String, ToolError> {
    let value = text.trim().trim_matches('`');
    let (key, _) = p.resolve(value);
    if key.is_none() && value.split('.').count() == 2 && !p.pipeline.default_project.is_empty() {
        return Ok(format!("{}.{value}", p.pipeline.default_project));
    }
    Ok(physical(p, value)?.0)
}

/// The join of two tables an executor holds, run at once.
fn local_join(
    executor: &mut dyn Executor,
    left: &str,
    right: &str,
    pairs: &[(String, String)],
    split: Option<(String, String)>,
    top: i64,
    source: &str,
) -> Result<Answer, ToolError> {
    let sql = build_sql(
        &executor
            .table_sql(left)
            .map_err(|e| ToolError::new(e.to_string()))?,
        &executor
            .table_sql(right)
            .map_err(|e| ToolError::new(e.to_string()))?,
        pairs,
        split.as_ref(),
        top,
    )
    .join(" ");
    let rows = executor.run(&sql).map_err(|e| {
        ToolError::new(format!(
            "could not profile the join: {}",
            clip(&e.to_string(), 200)
        ))
        .with_next("Check the table names and key columns.")
    })?;
    let result = read_rows(&rows, left, right, pairs, split, top).map_err(ToolError::new)?;
    Ok(result_answer(&result, "profiled", source, None))
}

/// Project only the requested columns before type inference. Sparse rows can otherwise
/// expand into a dense table with one column for every distinct field in the request.
fn add_inline_table(
    executor: &mut LocalExecutor,
    name: &str,
    rows: &[Value],
    mut columns: Vec<&str>,
) -> Result<(), ToolError> {
    columns.sort_unstable_by_key(|column| column.to_ascii_lowercase());
    columns.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let mut record = data_profile::Record::new();
        for (key, value) in row
            .as_object()
            .ok_or_else(|| ToolError::new("expected row objects"))?
        {
            let Some(&column) = columns.iter().find(|c| c.eq_ignore_ascii_case(key)) else {
                continue;
            };
            if value.is_array() || value.is_object() || (value.is_u64() && !value.is_i64()) {
                return Err(ToolError::new(
                    "inline keys and split_by need scalar values with integers in the INT64 range",
                ));
            }
            if record.insert(column.to_owned(), value.clone()).is_some() {
                return Err(ToolError::new("ambiguous column names in inline rows"));
            }
        }
        records.push(record);
    }
    if columns
        .iter()
        .any(|column| !records.iter().any(|r| r.contains_key(*column)))
    {
        return Err(ToolError::new(
            "a key or split_by column is missing from the inline rows",
        ));
    }
    let (nodes, table) = data_profile::table_from_records(&records);
    executor.add_table(name, nodes, table);
    Ok(())
}

pub(crate) fn inline_join(args: &Args) -> Result<Answer, ToolError> {
    let (Some(left), Some(right)) = (
        args.map.get("left_rows").and_then(Value::as_array),
        args.map.get("right_rows").and_then(Value::as_array),
    ) else {
        return Err(ToolError::new("left_rows and right_rows go together"));
    };
    if [
        "left",
        "right",
        "left_file",
        "right_file",
        "duckdb",
        "project",
        "run",
    ]
    .iter()
    .any(|key| args.has(key))
    {
        return Err(ToolError::new(
            "inline rows cannot be combined with table names, files, duckdb, project or run",
        ));
    }
    if left.is_empty() || right.is_empty() || left.len() + right.len() > MAX_INLINE_ROWS {
        return Err(ToolError::new(format!(
            "provide two nonempty arrays with at most {MAX_INLINE_ROWS} rows combined"
        )));
    }
    let pairs = parse_keys(args.str("keys").unwrap_or_default()).map_err(|_| {
        ToolError::new(format!(
            "use 1 to {MAX_KEYS} plain key columns or left=right pairs"
        ))
    })?;
    let split = parse_split(args.str("split_by"))?;
    let top = top_count(args)?;
    let mut left_columns: Vec<_> = pairs.iter().map(|p| p.0.as_str()).collect();
    let mut right_columns: Vec<_> = pairs.iter().map(|p| p.1.as_str()).collect();
    if let Some((side, column)) = &split {
        if side == "left" {
            left_columns.push(column);
        } else {
            right_columns.push(column);
        }
    }
    let mut executor = LocalExecutor::new();
    add_inline_table(&mut executor, "inline_left", left, left_columns)?;
    add_inline_table(&mut executor, "inline_right", right, right_columns)?;
    local_join(
        &mut executor,
        "inline_left",
        "inline_right",
        &pairs,
        split,
        top,
        "inline",
    )
    .map_err(|_| {
        ToolError::new("could not profile the inline join")
            .with_next("Check that key types are compatible and split_by is a scalar column.")
    })
}

fn top_count(args: &Args) -> Result<i64, ToolError> {
    let top = args.int("top").unwrap_or(DEFAULT_TOP);
    if !(1..=MAX_TOP).contains(&top) {
        return Err(ToolError::new(format!("top must be from 1 to {MAX_TOP}")));
    }
    Ok(top)
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    if args.has("left_rows") || args.has("right_rows") {
        return inline_join(args);
    }
    if args.str("left").is_none() || args.str("right").is_none() {
        return Err(ToolError::new(
            "left and right are required for table and file joins",
        ));
    }
    let pairs = parse_keys(args.str("keys").unwrap_or_default())?;
    let split = parse_split(args.str("split_by"))?;
    let top = top_count(args)?;
    let project = args.str("project").map(str::trim).unwrap_or("");
    let run_it = args.flag("run");
    let (left_file, right_file) = (args.str("left_file"), args.str("right_file"));
    let duck = args.str("duckdb");
    let local = left_file.is_some() || right_file.is_some() || duck.is_some();
    if duck.is_some() && (left_file.is_some() || right_file.is_some()) {
        return Err(
            ToolError::new("give left_file and right_file or duckdb, not both")
                .with_next("Pass one of them."),
        );
    }
    if duck.is_none() && local && (left_file.is_none() || right_file.is_none()) {
        return Err(ToolError::new("left_file and right_file go together")
            .with_next("Pass both files, or neither."));
    }
    if run_it && project.is_empty() && !local {
        return Err(ToolError::new("run=true needs an explicit project").with_next(
            "Pass project=<the BigQuery project to bill>; it is not guessed. Without run, a dry run reports the cost first.",
        ));
    }
    if local && (!project.is_empty() || run_it) {
        return Err(ToolError::new(
            "project and run are for BigQuery tables; local files and DuckDB databases are free and run at once",
        )
        .with_next("Leave project and run out."));
    }
    if let Some(database) = duck {
        let (left, right) = (
            args.str("left").unwrap_or_default().trim(),
            args.str("right").unwrap_or_default().trim(),
        );
        let mut executor = duckdb_executor(p, database)?;
        return local_join(
            &mut executor,
            left,
            right,
            &pairs,
            split,
            top,
            "local, free",
        );
    }
    if let (Some(lf), Some(rf)) = (left_file, right_file) {
        let mut executor = LocalExecutor::new();
        let left_name = local_executor(&mut executor, p, lf)?;
        let right_name = local_executor(&mut executor, p, rf)?;
        return local_join(
            &mut executor,
            &left_name,
            &right_name,
            &pairs,
            split,
            top,
            "local, free",
        );
    }
    let left = physical_join(p, args.str("left").unwrap_or_default())?;
    let right = physical_join(p, args.str("right").unwrap_or_default())?;
    if project.is_empty() {
        let sql = build_sql(&ident(&left), &ident(&right), &pairs, split.as_ref(), top);
        let mut answer = Answer::new(format!(
            "Planned only: one BigQuery query would profile joining {} to {} on {}; nothing was sent.",
            crate::reasons::bare(&left),
            crate::reasons::bare(&right),
            keys_text(&pairs)
        ));
        let mut returns = "per side: rows, null-key rate, repeated key rows, match rate; cardinality class; inner join rows".to_string();
        if let Some((s, c)) = &split {
            returns.push_str(&format!("; top {top} unmatched by {s}.{c}"));
        }
        answer.field("mode", "plan_only");
        answer.field("left", left.as_str());
        answer.field("right", right.as_str());
        answer.field("returns", returns);
        answer.list("sql", Listing::new(sql).primary());
        answer.unknown(
            "row counts and match rates",
            "nothing was run; the estimated scan needs a BigQuery dry run (free, reads no data): pass project=<the project to bill>",
        );
        if left.split('.').count() != 3 || right.split('.').count() != 3 {
            answer.unknown(
                "full table names",
                "the project gives no default project for a name written without one; BigQuery needs project.dataset.table to plan or run",
            );
        }
        answer.next(format!(
            "join_profile left={left} right={right} keys={} project=<your project> reports the estimated bytes against the byte cap; add run=true to run it.",
            keys_argument(&pairs)
        ));
        return Ok(answer);
    }
    let Some(warehouse) = p.settings.warehouse.as_ref() else {
        let mut answer = not_run(None, "not checked: this server has no BigQuery connection (built without the bigquery feature or started with --offline)");
        answer.field("left", left.as_str());
        return Ok(answer);
    };
    let quote =
        |t: &str| kumosql_sql::quote_table_path(t).map_err(|e| ToolError::new(e.to_string()));
    let sql = build_sql(&quote(&left)?, &quote(&right)?, &pairs, split.as_ref(), top).join(" ");
    let cap = warehouse.byte_cap;
    let estimate = match warehouse.dry_run(&sql, project) {
        Ok(r) if r.ok => r.total_bytes_processed,
        Ok(r) => {
            return Ok(not_run(
                None,
                &format!(
                    "not checked: BigQuery rejected the query: {}",
                    r.error_message.unwrap_or_default()
                ),
            ))
        }
        Err(e) => return Ok(not_run(None, &format!("not checked: {e}"))),
    };
    if let Some(bytes) = estimate.filter(|b| *b > cap) {
        return Ok(refusal(
            None,
            &format!(
                "the query would process about {} ({} bytes), over the {} byte cap",
                human(bytes),
                thousands(bytes),
                human(cap)
            ),
            Some(bytes),
            cap,
        ));
    }
    if !run_it {
        let about = estimate
            .map(|b| format!("about {}", human(b)))
            .unwrap_or_else(|| "an unknown number of bytes".into());
        let mut answer = Answer::new(format!(
            "Dry run: profiling the join of {} and {} would process {about} in one query (cap {}); nothing was run.",
            crate::reasons::bare(&left),
            crate::reasons::bare(&right),
            human(cap)
        ));
        answer.field("mode", "dry_run");
        answer.field("left", left.as_str());
        answer.field("right", right.as_str());
        answer.field(
            "scan",
            crate::obj! {"estimated_bytes" => estimate, "byte_cap" => cap},
        );
        if estimate.is_none() {
            answer.unknown("estimate", "BigQuery gave no estimate for the query");
        }
        answer.next(format!(
            "join_profile left={left} right={right} keys={} project={project} run=true runs it and saves the result.",
            keys_argument(&pairs)
        ));
        return Ok(answer);
    }
    let mut executor = warehouse.executor(project, BTreeMap::new());
    let rows = match executor.run(&sql) {
        Ok(rows) => rows,
        Err(ProfileError::ByteCapExceeded(reason)) => {
            return Ok(refusal(None, &reason, estimate, cap))
        }
        Err(e) => return Ok(not_run(None, &format!("not run: {e}"))),
    };
    let mut result = read_rows(&rows, &left, &right, &pairs, split, top).map_err(ToolError::new)?;
    result.estimated_bytes = executor.estimated_bytes().or(estimate);
    result.bytes_billed = executor.bytes_billed();
    let saved = p.profile_folder_outside_project().and_then(|folder| {
        data_profile::save_join(&result.record(), &folder)
            .ok()
            .and_then(|path| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| format!("join-profiles/{s}.json in the profile folder"))
            })
    });
    Ok(result_answer(
        &result,
        "profiled",
        "BigQuery, run under the byte cap",
        saved,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_split_parse() {
        assert_eq!(
            parse_keys("a, b=c").unwrap(),
            vec![
                ("a".to_string(), "a".to_string()),
                ("b".to_string(), "c".to_string())
            ]
        );
        assert!(parse_keys("a;drop").is_err());
        assert_eq!(
            parse_split(Some("right.week")).unwrap(),
            Some(("right".into(), "week".into()))
        );
        assert!(parse_split(Some("middle.week")).is_err());
    }

    #[test]
    fn the_sql_is_read_only_and_one_query() {
        let sql = build_sql(
            "`p.d.l`",
            "`p.d.r`",
            &[("id".into(), "id".into())],
            Some(&("left".into(), "week".into())),
            5,
        )
        .join(" ");
        kumosql_sql::validate_readonly_query(&sql).unwrap();
        assert!(sql.starts_with("WITH l AS"));
        assert!(sql.contains("UNION ALL SELECT 'split'"));
    }
}
