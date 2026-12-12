//! Check a key for duplicate groups, NULLs and, for a proposed join, its fan-out, in
//! one read-only query.
//!
//! Use [`plan_key_check`] to inspect the query or [`key_check`] to execute it. To choose the
//! input kinds explicitly, use [`plan_key_check_inputs`] or [`key_check_inputs`].
//!
//! It is `join_profile` plus duplicate groups: the same SQL ([`crate::join_sql`]) groups each side
//! by its key once (`lg`, `rg`) and reads every number from those groups, so each table is read
//! once. Key-check adds the repeating key values and how many rows they cover, the largest
//! groups, the NULLs per key column and, with a join, how far the join fans out.
//!
//! Inputs are read like reconcile's ([`crate::reconcile::resolve_input`]): a table, a `.sql` file
//! or a `SELECT`/`WITH` query, and the executors are reconcile's ([`ReconcileExecutor`]): BigQuery
//! reads the column lists with free dry runs and runs the one query in the billing project under
//! the byte cap. Key values are table data: the largest groups are listed by size only, and their
//! key values only with `include_samples`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::join_sql::{self as joins, thousands};
use crate::reconcile::{
    json_rows, keys_of, listed, readonly_with, refuse_complex_key, Column, Input, InputSpec,
    ReconcileError, ReconcileExecutor,
};

pub const DEFAULT_TOP: usize = 5;
pub const MAX_TOP: usize = 100;
pub const MAX_KEYS: usize = joins::MAX_KEYS;
const NARROW: &str = "Shorten the TABLE or --join SQL";

/// Added to the table's `ls`: key values that repeat, the rows they cover (NULL keys excluded;
/// they never join).
const GROUPS: [&str; 2] = [
    "SUM(CASE WHEN ok AND n > 1 THEN 1 ELSE 0 END) AS g",
    "SUM(CASE WHEN ok AND n > 1 THEN n ELSE 0 END) AS gr",
];
/// Added to `j`: matched keys with more than one row on the other side, the table rows they hold,
/// the most other rows per key.
const FAN_OUT: [&str; 3] = [
    "SUM(CASE WHEN b.n > 1 THEN 1 ELSE 0 END) AS fk",
    "SUM(CASE WHEN b.n > 1 THEN a.n ELSE 0 END) AS fr",
    "MAX(b.n) AS fx",
];

fn invalid(text: impl Into<String>) -> ReconcileError {
    ReconcileError::Invalid(text.into())
}

/// Options of [`plan_key_check`] and [`key_check`]. For [`plan_key_check_inputs`] and
/// [`key_check_inputs`], the join is an [`InputSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCheckOptions<J = String> {
    /// A proposed join: a table, a `.sql` file or a `SELECT`/`WITH` query.
    pub join: Option<J>,
    /// `"a=x,b=y"`: the `--join` columns of the key columns; a key column whose name is the same
    /// in the other table needs no entry.
    pub on: Vec<String>,
    /// Return the key values of the largest groups (off by default: key values are data).
    pub include_samples: bool,
    /// How many of the largest repeating groups to list.
    pub top: usize,
}

impl<J> Default for KeyCheckOptions<J> {
    fn default() -> Self {
        KeyCheckOptions {
            join: None,
            on: Vec::new(),
            include_samples: false,
            top: DEFAULT_TOP,
        }
    }
}

impl KeyCheckOptions {
    fn as_inputs(&self) -> KeyCheckOptions<InputSpec<'_>> {
        KeyCheckOptions {
            join: self.join.as_deref().map(InputSpec::from_legacy),
            on: self.on.clone(),
            include_samples: self.include_samples,
            top: self.top,
        }
    }
}

/// Everything resolved before the query runs, and the query itself (`sql`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyCheckPlan {
    pub table: Input,
    pub dialect: String,
    pub keys: Vec<String>,
    pub other: Option<Input>,
    pub on: Vec<(String, String)>,
    pub include_samples: bool,
    pub top: usize,
    pub notes: Vec<String>,
    pub sql: String,
}

/// Comma-separated names (or a list of them), trimmed of spaces and backticks, each once.
pub(crate) fn names(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in values.iter().flat_map(|v| v.split(',')) {
        let item = item.trim().trim_matches('`').to_string();
        if !item.is_empty() && !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn find<'c>(columns: &'c [Column], name: &str, place: &str) -> Result<&'c Column, ReconcileError> {
    let found = columns
        .iter()
        .find(|c| c.name.to_lowercase() == name.to_lowercase())
        .ok_or_else(|| {
            invalid(format!(
                "{place} has no column '{name}'; it has {}",
                listed(columns)
            ))
        })?;
    refuse_complex_key(found)?;
    Ok(found)
}

fn on_pairs(on: &[String]) -> Result<Vec<(String, String)>, ReconcileError> {
    let mut pairs = Vec::new();
    for item in names(on) {
        let (left, right) = item.split_once('=').unwrap_or((&item, ""));
        let (left, right) = (
            left.trim().trim_matches('`').to_string(),
            right.trim().trim_matches('`').to_string(),
        );
        if left.is_empty() || !item.contains('=') || right.is_empty() {
            return Err(invalid(format!(
                "--on '{item}': write key_column=other_column, comma separated"
            )));
        }
        pairs.push((left, right));
    }
    Ok(pairs)
}

/// `tg`: the sizes of the largest repeating groups and, with samples, their key values, in the
/// same order.
fn top_sql(names: &[String], top: usize, samples: bool) -> String {
    let aliases = joins::key_aliases(names.len());
    let mut order = vec!["n DESC".to_string()];
    order.extend(aliases.iter().cloned());
    let order = order.join(", ");
    let mut parts = vec![json_rows(
        "ok AND n > 1",
        &[("n".to_string(), "n".to_string())],
        &order,
        top,
        "tn",
    )];
    if samples {
        let fields: Vec<(String, String)> = names.iter().cloned().zip(aliases).collect();
        parts.push(json_rows("ok AND n > 1", &fields, &order, top, "tk"));
    }
    format!("tg AS (SELECT {} FROM lg)", parts.join(", "))
}

fn build_sql(plan: &KeyCheckPlan) -> Result<String, ReconcileError> {
    let count = plan.keys.len();
    let mut stats: Vec<String> = GROUPS.iter().map(|s| s.to_string()).collect();
    stats.extend(
        (0..count).map(|i| format!("SUM(CASE WHEN k{i} IS NULL THEN n ELSE 0 END) AS z{i}")),
    );
    let mut parts = vec![
        joins::side_cte(
            "l",
            &format!("{} AS kumo_src", plan.table.source),
            &plan.keys,
            "",
        )?,
        joins::grouped_cte("l", count),
        joins::stats_cte("l", &stats),
    ];
    let mut numbers: Vec<String> = [
        "ls.r AS lr",
        "ls.nu AS ln",
        "ls.k AS lk",
        "ls.d AS ld",
        "ls.x AS lx",
        "ls.g AS lgk",
        "ls.gr AS lgr",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    numbers.extend((0..count).map(|i| format!("ls.z{i} AS z{i}")));
    numbers.push("tg.tn AS tn".into());
    if plan.include_samples {
        numbers.push("tg.tk AS tk".into());
    }
    let mut sources = vec!["ls", "tg"];
    if let Some(other) = &plan.other {
        let columns: Vec<String> = plan.on.iter().map(|(_, b)| b.clone()).collect();
        let groups: Vec<String> = GROUPS.iter().map(|s| s.to_string()).collect();
        let fan: Vec<String> = FAN_OUT.iter().map(|s| s.to_string()).collect();
        parts.push(joins::side_cte(
            "r",
            &format!("{} AS kumo_src", other.source),
            &columns,
            "",
        )?);
        parts.push(joins::grouped_cte("r", count));
        parts.push(joins::stats_cte("r", &groups));
        parts.push(joins::join_cte(count, &fan));
        let mut all: Vec<String> = joins::summary_numbers()
            .into_iter()
            .filter(|n| !n.starts_with("ls."))
            .collect();
        all.extend(numbers);
        all.extend(
            ["rs.g AS rgk", "j.fk AS fk", "j.fr AS fr", "j.fx AS fx"]
                .iter()
                .map(|s| s.to_string()),
        );
        numbers = all;
        sources.extend(["rs", "j"]);
    }
    parts.push(top_sql(&plan.keys, plan.top, plan.include_samples));
    Ok(format!(
        "WITH {}\nSELECT 'summary' AS kind, {} FROM {}",
        parts.join(",\n"),
        numbers.join(", "),
        sources.join(", ")
    ))
}

/// Resolve the table, its key and the proposed join, and write the one query.
pub fn plan_key_check(
    table: &str,
    keys: &[String],
    executor: &mut dyn ReconcileExecutor,
    options: &KeyCheckOptions,
) -> Result<KeyCheckPlan, ReconcileError> {
    plan_key_check_inputs(
        InputSpec::from_legacy(table),
        keys,
        executor,
        &options.as_inputs(),
    )
}

/// Plan a key check with explicit input kinds for the table and optional join.
pub fn plan_key_check_inputs(
    table: InputSpec<'_>,
    keys: &[String],
    executor: &mut dyn ReconcileExecutor,
    options: &KeyCheckOptions<InputSpec<'_>>,
) -> Result<KeyCheckPlan, ReconcileError> {
    if !(1..=MAX_TOP).contains(&options.top) {
        return Err(invalid(format!(
            "--top must be a whole number from 1 to {MAX_TOP}"
        )));
    }
    let wanted = names(keys);
    if wanted.is_empty() {
        return Err(invalid("--key needs at least one column (a,b)"));
    }
    if wanted.iter().any(|n| n.contains('=')) {
        return Err(invalid(
            "--key names the table's own columns; map them to the other table's with --on a=x",
        ));
    }
    if wanted.len() > MAX_KEYS {
        return Err(invalid(format!("--key takes at most {MAX_KEYS} columns")));
    }
    let pairs = on_pairs(&options.on)?;
    if !pairs.is_empty() && options.join.is_none() {
        return Err(invalid(
            "--on maps the key to the columns of the --join table; give --join too",
        ));
    }
    let tin = table.resolve(executor.as_executor(), "TABLE")?;
    let tcols = executor.columns(&tin.source)?;
    let mut key_cols: Vec<Column> = Vec::new();
    for name in &wanted {
        key_cols.push(find(&tcols, name, "the table")?.clone());
    }
    let folded: std::collections::BTreeSet<String> =
        key_cols.iter().map(|c| c.name.to_lowercase()).collect();
    if folded.len() != key_cols.len() {
        return Err(invalid("--key names a column twice"));
    }
    let mut notes: Vec<String> = key_cols
        .iter()
        .filter(|c| c.is_float())
        .map(|c| {
            format!(
                "the key column {} is floating-point: a join on it matches only exactly equal values",
                c.name
            )
        })
        .collect();
    let mut plan = KeyCheckPlan {
        table: tin,
        dialect: executor.dialect().to_string(),
        keys: key_cols.iter().map(|c| c.name.clone()).collect(),
        other: None,
        on: Vec::new(),
        include_samples: options.include_samples,
        top: options.top,
        notes: Vec::new(),
        sql: String::new(),
    };
    if let Some(join) = options.join {
        let oin = join.resolve(executor.as_executor(), "--join")?;
        let ocols = executor.columns(&oin.source)?;
        let mut given: BTreeMap<String, String> = BTreeMap::new();
        for (left, right) in &pairs {
            if !folded.contains(&left.to_lowercase()) {
                return Err(invalid(format!(
                    "--on {left}={right}: {left} is not one of the --key columns ({})",
                    plan.keys.join(", ")
                )));
            }
            if given.contains_key(&left.to_lowercase()) {
                return Err(invalid(format!("--on maps {left} twice")));
            }
            given.insert(left.to_lowercase(), right.clone());
        }
        for column in &key_cols {
            let wanted = given
                .get(&column.name.to_lowercase())
                .cloned()
                .unwrap_or_else(|| column.name.clone());
            let other = find(&ocols, &wanted, "the --join table")?;
            if other.is_float() && !column.is_float() {
                notes.push(format!(
                    "the --join column {} is floating-point: the join matches only exactly equal values",
                    other.name
                ));
            }
            plan.on.push((column.name.clone(), other.name.clone()));
        }
        plan.other = Some(oin);
    }
    plan.notes = notes;
    plan.sql = build_sql(&plan)?;
    readonly_with(&plan.sql, "the key-check query", NARROW)?;
    Ok(plan)
}

/// The one read-only query [`key_check`] would run (nothing runs).
pub fn build_key_check_sql(
    table: &str,
    keys: &[String],
    executor: &mut dyn ReconcileExecutor,
    options: &KeyCheckOptions,
) -> Result<String, ReconcileError> {
    Ok(plan_key_check(table, keys, executor, options)?.sql)
}

// -------------------------------------------------------------------- results

/// What [`key_check`] found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyCheckResult {
    pub table: String,
    pub dialect: String,
    pub key: Vec<String>,
    pub rows: u64,
    pub distinct_keys: u64,
    pub duplicates: Json,
    pub nulls: Json,
    pub join: Option<Json>,
    pub samples_included: bool,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
    pub notes: Vec<String>,
}

impl KeyCheckResult {
    /// No non-NULL key value repeats.
    pub fn unique(&self) -> bool {
        self.duplicates["groups"].as_u64().unwrap_or(0) == 0
    }

    pub fn problems(&self) -> Vec<&'static str> {
        let mut found = Vec::new();
        if !self.unique() {
            found.push("duplicate_keys");
        }
        if self.nulls["rows"].as_u64().unwrap_or(0) > 0 {
            found.push("null_keys");
        }
        if self
            .join
            .as_ref()
            .is_some_and(|j| j["fan_out"]["keys_with_several_rows"].as_u64().unwrap_or(0) > 0)
        {
            found.push("join_fans_out");
        }
        found
    }

    /// The key is unique and never NULL, and a proposed join repeats no row of the table.
    pub fn ok(&self) -> bool {
        self.problems().is_empty()
    }

    pub fn to_json(&self) -> Json {
        json!({
            "table": self.table, "dialect": self.dialect, "key": self.key, "rows": self.rows,
            "distinct_keys": self.distinct_keys, "unique": self.unique(),
            "duplicates": self.duplicates, "nulls": self.nulls, "join": self.join,
            "ok": self.ok(), "problems": self.problems(), "samples_included": self.samples_included,
            "estimated_bytes": self.estimated_bytes, "bytes_billed": self.bytes_billed, "notes": self.notes,
        })
    }
}

fn groups(row: &BTreeMap<String, Json>, plan: &KeyCheckPlan) -> Vec<Json> {
    let sizes: Vec<u64> = keys_of(row.get("tn"))
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| joins::count(item.get("n")))
        .collect();
    if !plan.include_samples {
        return sizes.into_iter().map(|n| json!({"rows": n})).collect();
    }
    let values = keys_of(row.get("tk"))
        .as_array()
        .cloned()
        .unwrap_or_default();
    sizes
        .into_iter()
        .enumerate()
        .map(|(i, n)| {
            let key = values.get(i).filter(|v| v.is_object()).cloned();
            json!({"rows": n, "key": key})
        })
        .collect()
}

fn join_of(row: &BTreeMap<String, Json>, plan: &KeyCheckPlan) -> Result<Json, ReconcileError> {
    let other = plan.other.as_ref().expect("a join");
    let profile = joins::read_rows(
        std::slice::from_ref(row),
        &plan.table.spec,
        &other.spec,
        &plan.on,
        &plan.dialect,
        None,
        joins::DEFAULT_TOP,
    )?;
    let (mine, theirs) = (&profile.left_side, &profile.right_side);
    let n = |k: &str| joins::count(row.get(k));
    let unmatched = mine.rows.saturating_sub(mine.matched_rows);
    let left_join = profile.join_rows + unmatched;
    let on: serde_json::Map<String, Json> =
        plan.on.iter().map(|(a, b)| (a.clone(), json!(b))).collect();
    Ok(json!({
        "other": other.spec, "on": on, "cardinality": profile.cardinality(),
        "other_rows": theirs.rows, "other_null_key_rows": theirs.null_key_rows,
        "other_distinct_keys": theirs.distinct_keys, "other_duplicate_groups": n("rgk"),
        "other_max_rows_per_key": theirs.max_rows_per_key, "matched_keys": profile.matched_keys,
        "unmatched": {
            "rows": unmatched, "keys": mine.distinct_keys.saturating_sub(profile.matched_keys),
            "other_rows": theirs.rows.saturating_sub(theirs.matched_rows),
            "other_keys": theirs.distinct_keys.saturating_sub(profile.matched_keys),
        },
        "fan_out": {
            "max_rows_per_key": n("fx"), "keys_with_several_rows": n("fk"), "rows_multiplied": n("fr"),
            "inner_join_rows": profile.join_rows, "left_join_rows": left_join,
            "added_rows": left_join as i64 - mine.rows as i64,
        },
    }))
}

fn result_of(
    plan: &KeyCheckPlan,
    row: &BTreeMap<String, Json>,
    executor: &dyn ReconcileExecutor,
) -> Result<KeyCheckResult, ReconcileError> {
    let n = |k: &str| joins::count(row.get(k));
    let (rows, null_rows) = (n("lr"), n("ln"));
    let duplicates = json!({
        "groups": n("lgk"), "rows": n("lgr"), "extra_rows": n("ld"), "max_rows_per_key": n("lx"),
        "largest_groups": groups(row, plan),
    });
    let by_column: serde_json::Map<String, Json> = plan
        .keys
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), json!(n(&format!("z{i}")))))
        .collect();
    let nulls = json!({"rows": null_rows, "by_column": by_column});
    let mut notes = plan.notes.clone();
    if null_rows > 0 {
        notes.push(format!(
            "{} row(s) have a NULL in a key column: NULL never equals anything, so they never join and are not counted as duplicates",
            thousands(null_rows)
        ));
    }
    let join = plan
        .other
        .as_ref()
        .map(|_| join_of(row, plan))
        .transpose()?;
    if let Some(join) = &join {
        let other_nulls = join["other_null_key_rows"].as_u64().unwrap_or(0);
        if other_nulls > 0 {
            notes.push(format!(
                "{} row(s) of the --join table have a NULL in a key column and never join",
                thousands(other_nulls)
            ));
        }
        let several = join["fan_out"]["keys_with_several_rows"]
            .as_u64()
            .unwrap_or(0);
        if several > 0 {
            notes.push(format!(
                "{} matched key value(s) have more than one row in the --join table: a join repeats {} row(s) of the table and adds {}",
                thousands(several),
                thousands(join["fan_out"]["rows_multiplied"].as_u64().unwrap_or(0)),
                thousands(join["fan_out"]["added_rows"].as_i64().unwrap_or(0).max(0) as u64)
            ));
        }
    }
    let exec = executor.as_executor();
    Ok(KeyCheckResult {
        table: plan.table.spec.clone(),
        dialect: plan.dialect.clone(),
        key: plan.keys.clone(),
        rows,
        distinct_keys: n("lk"),
        duplicates,
        nulls,
        join,
        samples_included: plan.include_samples,
        estimated_bytes: exec.estimated_bytes(),
        bytes_billed: exec.bytes_billed(),
        notes,
    })
}

/// Check `keys` on `table` and, with a join, the proposed join, in one read-only query.
///
/// `table` and the join are table names, `.sql` files or inline `SELECT`/`WITH` queries. A
/// BigQuery executor refuses a query its dry run puts over the byte cap
/// ([`ReconcileError::ByteCapExceeded`]); nothing runs then.
pub fn key_check(
    table: &str,
    keys: &[String],
    executor: &mut dyn ReconcileExecutor,
    options: &KeyCheckOptions,
) -> Result<KeyCheckResult, ReconcileError> {
    key_check_inputs(
        InputSpec::from_legacy(table),
        keys,
        executor,
        &options.as_inputs(),
    )
}

/// Run [`key_check`] with explicit input kinds as in [`plan_key_check_inputs`].
pub fn key_check_inputs(
    table: InputSpec<'_>,
    keys: &[String],
    executor: &mut dyn ReconcileExecutor,
    options: &KeyCheckOptions<InputSpec<'_>>,
) -> Result<KeyCheckResult, ReconcileError> {
    let plan = plan_key_check_inputs(table, keys, executor, options)?;
    readonly_with(&plan.sql, "the key-check query", NARROW)?;
    let rows = executor.run(&plan.sql)?;
    let row = rows.into_iter().next().unwrap_or_default();
    result_of(&plan, &row, executor)
}
