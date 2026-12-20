//! The SQL behind `join_profile` and [`crate::key_check`].
//!
//! One query groups each side of a join by its key once (`lg`, `rg`) and reads every number from
//! those two small results: rows, rows with a NULL key, distinct keys, repeated rows, the most rows
//! per key, and what an inner join returns. `join_profile` reads it as a [`JoinProfile`];
//! `key-check` adds its own numbers to the same groups.
//!
//! Every builder here writes GoogleSQL text only; running it is the caller's [`Executor`], which
//! checks each query with [`kumosql_sql::validate_readonly_query`] before it runs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::data_profile::{Executor, ProfileError};

pub const MAX_KEYS: usize = 6;
pub const DEFAULT_TOP: usize = 5;
/// The order of the numbers in the summary row of the query.
pub const SUMMARY: [&str; 14] = [
    "lr", "ln", "lk", "ld", "lx", "rr", "rn", "rk", "rd", "rx", "mk", "lm", "rm", "jr",
];

fn invalid(text: impl Into<String>) -> ProfileError {
    ProfileError::Invalid(text.into())
}

/// A column name as a GoogleSQL identifier; a name that cannot be quoted safely is refused.
pub fn ident(name: &str) -> Result<String, ProfileError> {
    kumosql_sql::quote_backtick_ident_strict(name).map_err(|_| {
        invalid(format!(
            "a column name with a backtick, backslash or line break cannot be used: {name:?}"
        ))
    })
}

/// The text type of the engine (both engines here read GoogleSQL).
pub fn text_type(_dialect: &str) -> &'static str {
    "STRING"
}

// ------------------------------------------------------------------------ the SQL

/// `k0`, `k1`, ...: the key columns of either side, renamed so both sides line up.
pub fn key_aliases(count: usize) -> Vec<String> {
    (0..count).map(|i| format!("k{i}")).collect()
}

/// `l AS (SELECT key AS k0, ... FROM table)`: one side, reduced to its key columns (and `extra`).
pub fn side_cte(
    prefix: &str,
    table_sql: &str,
    columns: &[String],
    extra: &str,
) -> Result<String, ProfileError> {
    let select = columns
        .iter()
        .zip(key_aliases(columns.len()))
        .map(|(c, k)| Ok(format!("{} AS {k}", ident(c)?)))
        .collect::<Result<Vec<_>, ProfileError>>()?;
    Ok(format!(
        "{prefix} AS (SELECT {}{extra} FROM {table_sql})",
        select.join(", ")
    ))
}

/// `lg`: one row per key value with its row count `n`; `ok` is false for a key with a NULL in it.
pub fn grouped_cte(prefix: &str, count: usize) -> String {
    let ks = key_aliases(count);
    let ok = ks
        .iter()
        .map(|k| format!("{k} IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let group = ks.join(", ");
    format!(
        "{prefix}g AS (SELECT {group}, COUNT(*) AS n, ({ok}) AS ok FROM {prefix} GROUP BY {group})"
    )
}

/// `ls`: rows, rows with a NULL key, distinct keys, repeated rows and the most rows per key, read
/// from `lg`.
pub fn stats_cte(prefix: &str, extra: &[String]) -> String {
    let more: String = extra.iter().map(|item| format!(", {item}")).collect();
    format!(
        "{prefix}s AS (SELECT SUM(n) AS r, SUM(CASE WHEN ok THEN 0 ELSE n END) AS nu, SUM(CASE WHEN ok THEN 1 ELSE 0 END) AS k, \
SUM(CASE WHEN ok THEN n - 1 ELSE 0 END) AS d, MAX(CASE WHEN ok THEN n ELSE 0 END) AS x{more} FROM {prefix}g)"
    )
}

/// `j`: the key values both sides have (`a` is the left group, `b` the right), and the rows an
/// inner join returns.
pub fn join_cte(count: usize, extra: &[String]) -> String {
    let on = key_aliases(count)
        .iter()
        .map(|k| format!("a.{k} = b.{k}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let more: String = extra.iter().map(|item| format!(", {item}")).collect();
    format!("j AS (SELECT COUNT(*) AS mk, SUM(a.n) AS lm, SUM(b.n) AS rm, SUM(a.n * b.n) AS jr{more} FROM lg a JOIN rg b ON {on})")
}

/// The select list of the summary row, named as [`SUMMARY`].
pub fn summary_numbers() -> Vec<String> {
    let names = [("r", "r"), ("nu", "n"), ("k", "k"), ("d", "d"), ("x", "x")];
    let mut numbers: Vec<String> = names
        .iter()
        .map(|(c, n)| format!("ls.{c} AS l{n}"))
        .collect();
    numbers.extend(names.iter().map(|(c, n)| format!("rs.{c} AS r{n}")));
    numbers.extend(
        ["mk", "lm", "rm", "jr"]
            .iter()
            .map(|c| format!("j.{c} AS {c}")),
    );
    numbers
}

/// A column to count unmatched rows by: `("left" | "right", column)`.
pub type Split = (String, String);

/// The one query as its pieces: one common table expression per line, then the final select.
///
/// Each side is grouped by its key once; everything else reads those two small results.
pub fn build_sql_lines(
    left_sql: &str,
    right_sql: &str,
    pairs: &[(String, String)],
    dialect: &str,
    split: Option<&Split>,
    top: usize,
) -> Result<Vec<String>, ProfileError> {
    if pairs.is_empty() {
        return Err(invalid("a join needs at least one key column"));
    }
    let ks = key_aliases(pairs.len());
    let side = |prefix: &str, table: &str, columns: Vec<String>| -> Result<String, ProfileError> {
        let which = if prefix == "l" { "left" } else { "right" };
        let extra = match split {
            Some((s, column)) if s == which => format!(", {} AS s", ident(column)?),
            _ => String::new(),
        };
        side_cte(prefix, table, &columns, &extra)
    };
    let mut parts = vec![
        side("l", left_sql, pairs.iter().map(|p| p.0.clone()).collect())?,
        side("r", right_sql, pairs.iter().map(|p| p.1.clone()).collect())?,
        grouped_cte("l", ks.len()),
        grouped_cte("r", ks.len()),
        stats_cte("l", &[]),
        stats_cte("r", &[]),
        join_cte(ks.len(), &[]),
    ];
    let mut last = format!(
        "SELECT 'summary' AS kind, '' AS v, {} FROM ls, rs, j",
        summary_numbers().join(", ")
    );
    if let Some((which, _)) = split {
        let (mine, other) = if which == "left" {
            ("l", "rg")
        } else {
            ("r", "lg")
        };
        let on = ks
            .iter()
            .map(|k| format!("x.{k} = o.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        parts.push(format!(
            "sp AS (SELECT CAST(s_key AS {}) AS v, t, u FROM \
(SELECT x.s AS s_key, COUNT(*) AS t, SUM(CASE WHEN o.n IS NULL THEN 1 ELSE 0 END) AS u \
FROM {mine} x LEFT JOIN {other} o ON {on} GROUP BY x.s ORDER BY u DESC, s_key LIMIT {top}) AS sp_raw)",
            text_type(dialect)
        ));
        last.push_str(&format!(
            " UNION ALL SELECT 'split', v, t, u{} FROM sp",
            ", NULL".repeat(SUMMARY.len() - 2)
        ));
    }
    let n = parts.len();
    let mut lines = Vec::with_capacity(n + 1);
    for (i, part) in parts.into_iter().enumerate() {
        lines.push(match i {
            0 => format!("WITH {part},"),
            i if i + 1 == n => part,
            _ => format!("{part},"),
        });
    }
    lines.push(last);
    Ok(lines)
}

/// The one query (see [`build_sql_lines`]) as one line of text.
pub fn build_sql(
    left_sql: &str,
    right_sql: &str,
    pairs: &[(String, String)],
    dialect: &str,
    split: Option<&Split>,
    top: usize,
) -> Result<String, ProfileError> {
    let lines = build_sql_lines(left_sql, right_sql, pairs, dialect, split, top)?;
    let (last, ctes) = lines.split_last().expect("a final select");
    let body: Vec<String> = ctes
        .iter()
        .map(|l| {
            l.trim_start_matches("WITH ")
                .trim_end_matches(',')
                .to_string()
        })
        .collect();
    Ok(format!("WITH {} {last}", body.join(", ")))
}

// --------------------------------------------------------------------- the result

/// One side of a profiled join.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinSide {
    pub rows: u64,
    pub null_key_rows: u64,
    pub distinct_keys: u64,
    pub duplicate_rows: u64,
    pub max_rows_per_key: u64,
    pub matched_rows: u64,
    pub match_rate: Option<f64>,
    pub null_key_rate: Option<f64>,
}

impl JoinSide {
    pub fn to_json(&self) -> Json {
        json!({
            "rows": self.rows, "null_key_rows": self.null_key_rows, "distinct_keys": self.distinct_keys,
            "duplicate_rows": self.duplicate_rows, "max_rows_per_key": self.max_rows_per_key,
            "matched_rows": self.matched_rows, "match_rate": self.match_rate, "null_key_rate": self.null_key_rate,
        })
    }
}

/// What joining two tables on their keys does, read from [`build_sql`]'s result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinProfile {
    pub left: String,
    pub right: String,
    pub keys: Vec<(String, String)>,
    pub dialect: String,
    pub generated_at: String,
    pub left_side: JoinSide,
    pub right_side: JoinSide,
    pub matched_keys: u64,
    pub join_rows: u64,
    pub split_by: Option<Split>,
    pub unmatched_by: Vec<Json>,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
}

impl JoinProfile {
    /// `1:1`, `1:N` (a left row can match several right rows), `N:1` (several left rows share a
    /// key; the right is unique), `N:M` or `unknown`. Judged on whole tables: a side is unique
    /// when no non-null key value repeats on it.
    pub fn cardinality(&self) -> &'static str {
        let (left, right) = (&self.left_side, &self.right_side);
        if left.distinct_keys == 0 || right.distinct_keys == 0 {
            return "unknown";
        }
        match (left.duplicate_rows == 0, right.duplicate_rows == 0) {
            (true, true) => "1:1",
            (true, false) => "1:N",
            (false, true) => "N:1",
            (false, false) => "N:M",
        }
    }

    pub fn to_json(&self) -> Json {
        json!({
            "left": self.left, "right": self.right,
            "keys": self.keys.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "dialect": self.dialect, "generated_at": self.generated_at,
            "sides": {"left": self.left_side.to_json(), "right": self.right_side.to_json()},
            "matched_keys": self.matched_keys, "join_rows": self.join_rows, "cardinality": self.cardinality(),
            "split_by": self.split_by.as_ref().map(|(s, c)| json!([s, c])),
            "unmatched_by": self.unmatched_by,
            "estimated_bytes": self.estimated_bytes, "bytes_billed": self.bytes_billed,
        })
    }
}

/// A count from a result cell: a number or a numeric string; anything else (NULL included) is 0.
pub fn count(value: Option<&Json>) -> u64 {
    match value {
        Some(Json::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().map(|i| i.max(0) as u64))
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Some(Json::String(s)) => s
            .trim()
            .parse::<u64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        _ => 0,
    }
}

/// `1234567` as `1,234,567`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn rate(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| (part as f64 / whole as f64 * 1e6).round() / 1e6)
}

fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The result rows of [`build_sql`] as a [`JoinProfile`].
pub fn read_rows(
    rows: &[BTreeMap<String, Json>],
    left: &str,
    right: &str,
    pairs: &[(String, String)],
    dialect: &str,
    split: Option<&Split>,
    top: usize,
) -> Result<JoinProfile, ProfileError> {
    let summary = rows
        .iter()
        .find(|r| r.get("kind").and_then(Json::as_str) == Some("summary"))
        .ok_or_else(|| invalid("the join profile query returned no summary row"))?;
    let n: BTreeMap<&str, u64> = SUMMARY
        .iter()
        .map(|name| (*name, count(summary.get(*name))))
        .collect();
    let side = |p: &str, matched: u64| {
        let rows = n[format!("{p}r").as_str()];
        let nulls = n[format!("{p}n").as_str()];
        JoinSide {
            rows,
            null_key_rows: nulls,
            distinct_keys: n[format!("{p}k").as_str()],
            duplicate_rows: n[format!("{p}d").as_str()],
            max_rows_per_key: n[format!("{p}x").as_str()],
            matched_rows: matched,
            match_rate: rate(matched, rows),
            null_key_rate: rate(nulls, rows),
        }
    };
    let mut found: Vec<(Json, u64, u64)> = rows
        .iter()
        .filter(|r| r.get("kind").and_then(Json::as_str) == Some("split"))
        .map(|r| {
            (
                r.get("v").cloned().unwrap_or(Json::Null),
                count(r.get("lr")),
                count(r.get("ln")),
            )
        })
        .filter(|(_, _, unmatched)| *unmatched > 0)
        .collect();
    let text = |v: &Json| match v {
        Json::String(s) => s.clone(),
        other => other.to_string(),
    };
    found.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| text(&a.0).cmp(&text(&b.0))));
    found.truncate(top);
    Ok(JoinProfile {
        left: left.into(),
        right: right.into(),
        keys: pairs.to_vec(),
        dialect: dialect.into(),
        generated_at: now(),
        left_side: side("l", n["lm"]),
        right_side: side("r", n["rm"]),
        matched_keys: n["mk"],
        join_rows: n["jr"],
        split_by: split.cloned(),
        unmatched_by: found
            .into_iter()
            .map(|(value, rows, unmatched)| json!({"value": value, "rows": rows, "unmatched": unmatched}))
            .collect(),
        estimated_bytes: None,
        bytes_billed: None,
    })
}

/// Run the one query with `executor` and read it.
pub fn profile_join(
    left: &str,
    right: &str,
    pairs: &[(String, String)],
    executor: &mut dyn Executor,
    split: Option<&Split>,
    top: usize,
) -> Result<JoinProfile, ProfileError> {
    if pairs.len() > MAX_KEYS {
        return Err(invalid(format!(
            "a join takes at most {MAX_KEYS} key columns"
        )));
    }
    let sql = build_sql(
        &executor.table_sql(left)?,
        &executor.table_sql(right)?,
        pairs,
        executor.dialect(),
        split,
        top,
    )?;
    kumosql_sql::validate_readonly_query(&sql).map_err(|e| invalid(e.to_string()))?;
    let dialect = executor.dialect().to_string();
    let rows = executor.run(&sql)?;
    let mut result = read_rows(&rows, left, right, pairs, &dialect, split, top)?;
    result.estimated_bytes = executor.estimated_bytes();
    result.bytes_billed = executor.bytes_billed();
    Ok(result)
}
