//! Incremental-versus-full-refresh correctness for Dataform incremental tables.
//!
//! A Dataform incremental table runs its query in full the first time and later runs only the
//! `when(incremental(), ...)` form, appending (or merging on `uniqueKey`) into the existing table.
//! It is *correct* when, after every batch of source changes, the table equals what a full refresh
//! would produce.
//!
//! * [`parse_incremental_sqlx`] reads a SQLX incremental model into its full and incremental
//!   queries (`when(incremental(), ...)`, `${self()}`, `${ref()}`, `uniqueKey`, pre-operations).
//! * [`Simulation`] replays batches of source DML on the pure-Rust evaluator (`kumosql-eval`) and
//!   compares the incrementally maintained table with a full recompute after each one.
//! * [`check_incremental`] decides whether a model stays correct under a *contract* (the kinds of
//!   source change allowed). It answers `safe` only through a proof rule, `diverges` only with a
//!   minimised counterexample that replays in the simulator, `nondeterministic` only with a witness
//!   that the full refresh depends on row order, and `unknown` otherwise.
//!
//! BigQuery behaviour is explicit: `MERGE` fails when several source rows match one target row,
//! NULL keys never match, and `CURRENT_TIMESTAMP` is pinned to a per-run clock so audit columns
//! can be excluded by name.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use kumosql_eval::{evaluate, group_key, Database, EvalOptions, EvalType, Key, Table, Value};
use kumosql_pipeline::templates::{split_args, string_literal};
use kumosql_sql::ast::*;
use kumosql_sql::catalog::{is_volatile_function, volatility, Volatility};
use kumosql_sql::js::skip_js_braces;
use kumosql_sql::printer::{expr_to_sql, query_to_sql_compact};
use kumosql_sql::scripts::TokKind;
use kumosql_sql::sqlx::{parse_sqlx_config, split_sqlx_sections, SqlxSectionKind};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::sqlutil;

/// The model or workload is outside what the simulator can run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IncrementalError {
    #[error("{0}")]
    Unsupported(String),
    /// BigQuery MERGE would fail: a target row matches several source rows (the run fails).
    #[error("{0}")]
    MergeConflict(String),
}

fn unsupported(text: impl Into<String>) -> IncrementalError {
    IncrementalError::Unsupported(text.into())
}

/// Every kind of source change a contract can allow.
pub const CHANGE_KINDS: [&str; 9] = [
    "insert_new",
    "insert_late",
    "insert_boundary",
    "duplicate",
    "update",
    "update_touch",
    "delete",
    "null_key",
    "empty",
];

/// One incremental table: the SQL of its first/full run and of later runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IncrementalModel {
    pub target: String,
    pub full_sql: String,
    pub incremental_sql: String,
    pub unique_key: Vec<String>,
    /// Statements of `pre_operations` that run on incremental runs.
    pub pre_operations: Vec<String>,
    /// Output columns allowed to differ (audit columns such as a load timestamp).
    pub ignore_columns: Vec<String>,
    /// `bigquery.updatePartitionFilter`: a target row outside it is never matched.
    pub update_partition_filter: String,
    /// Settings that change what a run executes and are not modelled; with any of them no rule
    /// applies and the simulator refuses the model.
    pub unmodelled: Vec<String>,
    /// Statements of `pre_operations` that run on full builds (script variables only).
    pub full_pre_operations: Vec<String>,
}

/// A table the model reads. `time_column` is its event-time column, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceTable {
    /// column -> type (`INT64`, `FLOAT64`, `STRING`, `BOOL`, `DATE`, `TIMESTAMP`, ...).
    pub columns: Vec<(String, String)>,
    pub key: Vec<String>,
    pub time_column: Option<String>,
}

impl SourceTable {
    pub fn new(columns: &[(&str, &str)]) -> Self {
        SourceTable {
            columns: columns
                .iter()
                .map(|(c, t)| (c.to_string(), t.to_string()))
                .collect(),
            key: Vec::new(),
            time_column: None,
        }
    }

    pub fn with_key(mut self, key: &[&str]) -> Self {
        self.key = key.iter().map(|k| k.to_string()).collect();
        self
    }

    pub fn with_time(mut self, column: &str) -> Self {
        self.time_column = Some(column.into());
        self
    }
}

// ---------------------------------------------------------------------------
// SQLX
// ---------------------------------------------------------------------------

/// The value of a JavaScript string or template literal; any other text as written.
fn js_string(token: &str) -> String {
    let token = token.trim();
    string_literal(token).map_or_else(|| token.to_string(), |(value, _)| value)
}

fn evaluate_interpolation(expression: &str, target: &str, incremental: bool) -> String {
    let e = expression.trim();
    if e == "self()" {
        return table_text(target);
    }
    if let Some(args) = e.strip_prefix("ref(").and_then(|r| r.strip_suffix(')')) {
        let parts: Vec<String> = split_args(args).iter().map(|a| js_string(a)).collect();
        if let Some(obj) = parts.first().filter(|p| p.trim_start().starts_with('{')) {
            let name = Regex::new(r#"name\s*:\s*["'`]([^"'`]+)["'`]"#)
                .ok()
                .and_then(|re| re.captures(obj).map(|c| c[1].to_string()))
                .unwrap_or_default();
            return table_text(&name);
        }
        return table_text(&parts.join("."));
    }
    if let Some(args) = e.strip_prefix("when(").and_then(|r| r.strip_suffix(')')) {
        let parts = split_args(args);
        if parts.first().map(|p| p.trim()) == Some("incremental()") {
            let chosen = if incremental {
                parts.get(1)
            } else {
                parts.get(2)
            };
            return chosen
                .map(|c| resolve(&js_string(c), target, incremental))
                .unwrap_or_default();
        }
    }
    if let Some(rest) = e.strip_prefix("incremental()") {
        if let Some((yes, no)) = rest.trim_start().strip_prefix('?').and_then(|r| {
            let parts = split_args(&r.replace(':', ","));
            (parts.len() == 2).then(|| (parts[0].clone(), parts[1].clone()))
        }) {
            return resolve(
                &js_string(if incremental { &yes } else { &no }),
                target,
                incremental,
            );
        }
    }
    format!("${{{e}}}")
}

/// Resolve `${self()}`, `${ref(...)}`, `${when(incremental(), ...)}` and `${incremental() ? a : b}`.
pub fn resolve(text: &str, target: &str, incremental: bool) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(found) = text[cursor..].find("${") {
        let start = cursor + found;
        out.push_str(&text[cursor..start]);
        let Some(end) = skip_js_braces(text, start + 1) else {
            out.push_str(&text[start..]);
            return out;
        };
        out.push_str(&evaluate_interpolation(
            &text[start + 2..end - 1],
            target,
            incremental,
        ));
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Split a script at its semicolons; those inside strings, quoted names and comments do not
/// split. Line comments are dropped. Unlike [`kumosql_sql::scripts::split_statements`], blocks are
/// not opened: an `IF ... END IF` stays in pieces that no reader takes for plain statements.
pub fn split_statements(text: &str) -> Vec<String> {
    let line_comment = Regex::new(r"(?s)(/\*.*?(?:\*/|$))|(?:--|#)[^\n]*").expect("regex");
    let mut out = Vec::new();
    let mut current = String::new();
    let mut flush = |current: &mut String| {
        let statement = std::mem::take(current);
        if !statement.trim().is_empty() {
            out.push(statement.trim().to_string());
        }
    };
    // Between two tokens there is only space and comments.
    let mut done = 0;
    for token in kumosql_sql::scripts::lex(text) {
        current.push_str(&line_comment.replace_all(&text[done..token.start], "$1"));
        done = token.end;
        if token.kind == TokKind::Semicolon {
            flush(&mut current);
        } else {
            current.push_str(&token.text);
        }
    }
    current.push_str(&line_comment.replace_all(&text[done..], "$1"));
    flush(&mut current);
    out
}

/// Whether a statement cannot change rows (GRANT, REVOKE, `ALTER ... SET OPTIONS`).
pub fn neutral_statement(statement: &str) -> bool {
    let upper = statement.trim().to_uppercase();
    upper.starts_with("GRANT ")
        || upper.starts_with("REVOKE ")
        || (upper.starts_with("ALTER ") && upper.contains(" SET OPTIONS"))
}

/// A `DECLARE` or `SET` of script variables.
#[derive(Debug, Clone, PartialEq)]
pub struct VariableStatement {
    /// `declare` or `set`.
    pub verb: String,
    pub names: Vec<String>,
    pub kind: Option<String>,
    pub value: Option<Expr>,
}

/// Read a `DECLARE` or `SET` statement, or `None`.
pub fn variable_statement(statement: &str) -> Option<VariableStatement> {
    match kumosql_sql::parse_statement(statement).ok()? {
        Statement::Declare {
            names,
            data_type,
            default,
        } => Some(VariableStatement {
            verb: "declare".into(),
            names: names.iter().map(|n| n.value.to_lowercase()).collect(),
            kind: data_type
                .as_ref()
                .map(kumosql_sql::printer::data_type_to_sql),
            value: default.clone(),
        }),
        Statement::Set { targets, value } => Some(VariableStatement {
            verb: "set".into(),
            names: targets
                .iter()
                .filter_map(|n| sqlutil::column_parts(n).and_then(|p| p.last().cloned()))
                .map(|n| n.to_lowercase())
                .collect(),
            kind: None,
            value: Some(value.clone()),
        }),
        _ => None,
    }
}

fn string_re() -> &'static str {
    r#""(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`(?:[^`\\]|\\.)*`"#
}

/// Read a SQLX incremental model. `target` is what `${self()}` resolves to.
pub fn parse_incremental_sqlx(
    sqlx: &str,
    target: &str,
) -> Result<IncrementalModel, IncrementalError> {
    let sections =
        split_sqlx_sections(sqlx).map_err(|e| unsupported(format!("cannot read the SQLX: {e}")))?;
    let config = sections
        .iter()
        .find(|s| s.kind == SqlxSectionKind::Config)
        .map(|s| s.text.clone())
        .unwrap_or_default();
    let declared = parse_sqlx_config(&config)
        .map_err(|e| unsupported(format!("cannot read the SQLX config: {e}")))?;
    if !config.is_empty() && declared.action_type.as_deref() != Some("incremental") {
        return Err(unsupported("config type is not incremental"));
    }
    let body: String = sections
        .iter()
        .filter(|s| s.kind == SqlxSectionKind::Sql)
        .map(|s| s.text.as_str())
        .collect::<String>()
        .trim()
        .to_string();
    let mut pre = Vec::new();
    let mut full_pre = Vec::new();
    let mut unmodelled: Vec<String> = Vec::new();
    for block in sections
        .iter()
        .filter(|s| s.kind == SqlxSectionKind::PreOperations)
    {
        let inner = block.body();
        pre.extend(
            split_statements(&resolve(inner, target, true))
                .into_iter()
                .filter(|s| !neutral_statement(s)),
        );
        for statement in split_statements(&resolve(inner, target, false)) {
            if neutral_statement(&statement) {
                continue;
            }
            if variable_statement(&statement).is_none() {
                unmodelled.push("pre_operations that change data on full builds".into());
                break;
            }
            full_pre.push(statement);
        }
    }
    for block in sections
        .iter()
        .filter(|s| s.kind == SqlxSectionKind::PostOperations)
    {
        let inner = block.body();
        let mut statements = split_statements(&resolve(inner, target, true));
        statements.extend(split_statements(&resolve(inner, target, false)));
        if statements
            .iter()
            .any(|s| !neutral_statement(s) && variable_statement(s).is_none())
        {
            unmodelled.push("post_operations that change data".into());
        }
    }
    // Only the top-level `uniqueKey` is the merge key; `assertions.uniqueKey` is a check.
    let written = declared.raw.get("uniqueKey");
    let mut unique_key = declared.unique_key.clone();
    unique_key.retain(|k| !k.is_empty());
    if written.is_some_and(|v| v.as_array().is_none()) {
        unique_key.clear();
    }
    if unique_key.is_empty() && written.is_some() {
        unmodelled.push("a uniqueKey that is not a literal list of names".into());
    }
    let mut partition_filter = String::new();
    if Regex::new(r"\bupdatePartitionFilter\s*:")
        .expect("regex")
        .is_match(&config)
    {
        match &declared.bigquery.update_partition_filter {
            None => unmodelled.push("an updatePartitionFilter that is not a plain string".into()),
            Some(filter) if !unique_key.is_empty() => partition_filter = filter.trim().to_string(),
            Some(_) => {}
        }
    }
    let strategy = Regex::new(&format!(
        r"\b(?:incrementalStrategy|strategy)\s*:\s*({})?",
        string_re()
    ))
    .expect("regex");
    if let Some(c) = strategy.captures(&config) {
        let value = c
            .get(1)
            .map(|m| js_string(m.as_str()).trim().to_lowercase())
            .unwrap_or_default();
        if !((value == "merge" && !unique_key.is_empty())
            || (value == "append" && unique_key.is_empty()))
        {
            unmodelled.push(format!(
                "incremental strategy {}",
                if value.is_empty() {
                    "(not a plain string)"
                } else {
                    &value
                }
            ));
        }
    }
    if Regex::new(r"\bincrementalPredicates?\s*:")
        .expect("regex")
        .is_match(&config)
    {
        unmodelled.push("incrementalPredicates".into());
    }
    let mut seen = BTreeSet::new();
    unmodelled.retain(|u| seen.insert(u.clone()));
    let strip = |s: String| s.trim().trim_end_matches(';').trim().to_string();
    let (full_sql, incremental_sql) = (
        strip(resolve(&body, target, false)),
        strip(resolve(&body, target, true)),
    );
    if full_sql.contains("${")
        || incremental_sql.contains("${")
        || pre.iter().any(|s| s.contains("${"))
    {
        return Err(unsupported("an interpolation that is not self(), ref(), when(incremental(), ...) or incremental() ? a : b"));
    }
    Ok(IncrementalModel {
        target: target.into(),
        full_sql,
        incremental_sql,
        unique_key,
        pre_operations: pre,
        ignore_columns: Vec::new(),
        update_partition_filter: partition_filter,
        unmodelled,
        full_pre_operations: full_pre,
    })
}

/// Whether the model is exactly what the proof rules read: no pre-operations, nothing unmodelled
/// and no partition filter on the merge.
pub fn modelled_exactly(model: &IncrementalModel) -> bool {
    model.unmodelled.is_empty()
        && model.pre_operations.is_empty()
        && model.full_pre_operations.is_empty()
        && model.update_partition_filter.is_empty()
}

// ---------------------------------------------------------------------------
// Simulation
// ---------------------------------------------------------------------------

fn eval_type(text: &str) -> EvalType {
    match text.trim().to_uppercase().as_str() {
        "INT64" | "INTEGER" | "INT" | "BIGINT" => EvalType::Int64,
        "FLOAT64" | "FLOAT" | "DOUBLE" => EvalType::Float64,
        "NUMERIC" | "DECIMAL" => EvalType::Numeric,
        "BOOL" | "BOOLEAN" => EvalType::Bool,
        "DATE" => EvalType::Date,
        "DATETIME" => EvalType::Datetime,
        "TIMESTAMP" => EvalType::Timestamp,
        "BYTES" => EvalType::Bytes,
        "JSON" => EvalType::Json,
        _ => EvalType::String,
    }
}

/// The outcome of one batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchResult {
    pub index: usize,
    /// `agree`, `diverge` or `error`.
    pub status: String,
    /// Up to five rows only the incremental table has.
    pub only_incremental: Vec<String>,
    /// Up to five rows only the full refresh has.
    pub only_full: Vec<String>,
    pub error: Option<String>,
}

impl BatchResult {
    fn agree(index: usize) -> Self {
        BatchResult {
            index,
            status: "agree".into(),
            only_incremental: Vec::new(),
            only_full: Vec::new(),
            error: None,
        }
    }
}

const EPOCH_MICROS: i64 = 1_577_836_800_000_000; // 2020-01-01 00:00:00 UTC
const HOUR: i64 = 3_600_000_000;
const CLOCK_START: i64 = 1_893_456_000_000_000; // 2030-01-01 00:00:00 UTC

/// Replays source changes and compares the incremental table with a full recompute.
pub struct Simulation<'m> {
    model: &'m IncrementalModel,
    db: Database,
    clock: i64,
    runs: usize,
    target: Option<Table>,
}

fn table_of(result: kumosql_eval::EvalResult) -> Table {
    let columns = result
        .columns
        .into_iter()
        .enumerate()
        .map(|(i, (n, t))| (n.unwrap_or_else(|| format!("_col{i}")), t))
        .collect();
    Table::new(columns, result.rows)
}

fn row_text(row: &[Value]) -> String {
    format!("{row:?}")
}

impl<'m> Simulation<'m> {
    pub fn new(
        model: &'m IncrementalModel,
        sources: &BTreeMap<String, SourceTable>,
        initial: &[String],
    ) -> Result<Self, IncrementalError> {
        if !model.unmodelled.is_empty() {
            return Err(unsupported(format!(
                "the simulator does not model {}",
                model.unmodelled.join(", ")
            )));
        }
        let mut db = Database::new();
        for (name, table) in sources {
            let columns = table
                .columns
                .iter()
                .map(|(c, t)| (c.clone(), eval_type(t)))
                .collect();
            db.add(name, Table::new(columns, Vec::new()));
        }
        let names: BTreeSet<String> = model
            .pre_operations
            .iter()
            .chain(model.full_pre_operations.iter())
            .filter_map(|s| variable_statement(s))
            .flat_map(|v| v.names)
            .collect();
        let columns: BTreeSet<String> = sources
            .values()
            .flat_map(|t| t.columns.iter().map(|(c, _)| c.to_lowercase()))
            .collect();
        if let Some(clash) = names.intersection(&columns).next() {
            return Err(unsupported(format!(
                "a script variable shares its name with a column: {clash}"
            )));
        }
        let mut sim = Simulation {
            model,
            db,
            clock: CLOCK_START,
            runs: 0,
            target: None,
        };
        for statement in initial {
            sim.dml(statement)?;
        }
        Ok(sim)
    }

    fn options(&self) -> EvalOptions {
        EvalOptions {
            now_micros: Some(self.clock),
            ..EvalOptions::default()
        }
    }

    fn eval(&self, sql: &str) -> Result<kumosql_eval::EvalResult, IncrementalError> {
        let mut db = self.db.clone();
        if let Some(t) = &self.target {
            db.add(&self.model.target, t.clone());
        }
        evaluate(sql, &db, &self.options())
            .map_err(|e| unsupported(format!("cannot run the model: {e}")))
    }

    fn table_mut(&mut self, name: &str) -> Result<(bool, Table), IncrementalError> {
        if name.eq_ignore_ascii_case(&self.model.target)
            || name.rsplit('.').next() == self.model.target.rsplit('.').next()
                && self.db.table(name).is_none()
        {
            let t = self
                .target
                .clone()
                .ok_or_else(|| unsupported("the table is not built yet"))?;
            return Ok((true, t));
        }
        let t = self
            .db
            .lookup(name)
            .ok()
            .flatten()
            .cloned()
            .ok_or_else(|| unsupported(format!("unknown table {name}")))?;
        Ok((false, t))
    }

    fn store(&mut self, name: &str, is_target: bool, table: Table) {
        if is_target {
            self.target = Some(table);
        } else {
            let key = self
                .db
                .names()
                .find(|n| {
                    n.eq_ignore_ascii_case(name)
                        || n.ends_with(&format!(".{}", name.to_lowercase()))
                })
                .map(str::to_string)
                .unwrap_or_else(|| name.to_string());
            self.db.add(&key, table);
        }
    }

    /// Run one DML statement (INSERT VALUES / INSERT SELECT, UPDATE, DELETE).
    pub fn dml(&mut self, statement: &str) -> Result<(), IncrementalError> {
        let parsed = kumosql_sql::parse_statement(statement)
            .map_err(|e| unsupported(format!("source statement failed: {e}")))?;
        match parsed {
            Statement::Insert(insert) => {
                let name = insert.table.parts().join(".");
                let (is_target, mut table) = self.table_mut(&name)?;
                let query = match &insert.source {
                    InsertSource::Values(rows) => {
                        let selects: Vec<String> = rows
                            .iter()
                            .map(|r| {
                                format!(
                                    "SELECT {}",
                                    r.iter().map(expr_to_sql).collect::<Vec<_>>().join(", ")
                                )
                            })
                            .collect();
                        selects.join(" UNION ALL ")
                    }
                    InsertSource::Query(q) => query_to_sql_compact(q),
                };
                let result = self.eval(&query)?;
                let columns: Vec<String> = if insert.columns.is_empty() {
                    table.columns.iter().map(|(c, _)| c.clone()).collect()
                } else {
                    insert.columns.iter().map(|c| c.value.clone()).collect()
                };
                for row in result.rows {
                    let mut full = vec![Value::Null; table.columns.len()];
                    for (value, column) in row.into_iter().zip(columns.iter()) {
                        let index = table
                            .columns
                            .iter()
                            .position(|(c, _)| c.eq_ignore_ascii_case(column))
                            .ok_or_else(|| unsupported(format!("unknown column {column}")))?;
                        full[index] = coerce(value, &table.columns[index].1);
                    }
                    table.rows.push(full);
                }
                self.store(&name, is_target, table);
                Ok(())
            }
            Statement::Delete(delete) => {
                let name = delete.table.parts().join(".");
                let (is_target, table) = self.table_mut(&name)?;
                let keep = match &delete.selection {
                    None => Vec::new(),
                    Some(p) => {
                        let flags = self.flags(&name, is_target, &table, p)?;
                        table
                            .rows
                            .iter()
                            .zip(flags)
                            .filter(|(_, f)| !f)
                            .map(|(r, _)| r.clone())
                            .collect()
                    }
                };
                self.store(&name, is_target, Table::new(table.columns.clone(), keep));
                Ok(())
            }
            Statement::Update(update) => {
                let name = update.table.parts().join(".");
                let (is_target, mut table) = self.table_mut(&name)?;
                let flags = match &update.selection {
                    Some(p) => self.flags(&name, is_target, &table, p)?,
                    None => vec![true; table.rows.len()],
                };
                let mut new_values: Vec<(usize, Vec<Value>)> = Vec::new();
                for assignment in &update.assignments {
                    let column = assignment
                        .target
                        .last()
                        .map(|i| i.value.clone())
                        .unwrap_or_default();
                    let index = table
                        .columns
                        .iter()
                        .position(|(c, _)| c.eq_ignore_ascii_case(&column))
                        .ok_or_else(|| unsupported(format!("unknown column {column}")))?;
                    let values = self.per_row(&name, is_target, &table, &assignment.value)?;
                    new_values.push((index, values));
                }
                for (r, flag) in flags.iter().enumerate() {
                    if *flag {
                        for (index, values) in &new_values {
                            table.rows[r][*index] =
                                coerce(values[r].clone(), &table.columns[*index].1);
                        }
                    }
                }
                self.store(&name, is_target, table);
                Ok(())
            }
            other if variable_statement(&kumosql_sql::to_sql_compact(&other)).is_some() => Ok(()),
            _ => Err(unsupported(
                "source statement failed: only INSERT, UPDATE and DELETE are modelled",
            )),
        }
    }

    fn scratch_table(&self, table: &Table) -> (Database, String) {
        let mut db = self.db.clone();
        if let Some(t) = &self.target {
            db.add(&self.model.target, t.clone());
        }
        let name = "__kumo_rows".to_string();
        let mut columns = table.columns.clone();
        columns.push(("__kumo_row".into(), EvalType::Int64));
        let rows = table
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let mut r = r.clone();
                r.push(Value::Int64(i as i64));
                r
            })
            .collect();
        db.add(&name, Table::new(columns, rows));
        (db, name)
    }

    fn per_row(
        &self,
        _name: &str,
        _is_target: bool,
        table: &Table,
        e: &Expr,
    ) -> Result<Vec<Value>, IncrementalError> {
        let (db, scratch) = self.scratch_table(table);
        let sql = format!("SELECT __kumo_row, {} FROM {scratch}", expr_to_sql(e));
        let result = evaluate(&sql, &db, &self.options())
            .map_err(|e| unsupported(format!("source statement failed: {e}")))?;
        let mut out = vec![Value::Null; table.rows.len()];
        for row in result.rows {
            if let (Value::Int64(i), Some(v)) = (&row[0], row.get(1)) {
                out[*i as usize] = v.clone();
            }
        }
        Ok(out)
    }

    fn flags(
        &self,
        name: &str,
        is_target: bool,
        table: &Table,
        p: &Expr,
    ) -> Result<Vec<bool>, IncrementalError> {
        Ok(self
            .per_row(name, is_target, table, p)?
            .into_iter()
            .map(|v| matches!(v, Value::Bool(true)))
            .collect())
    }

    /// Run the pre-operations of one run in order and return its query with variables bound.
    fn run_script(
        &mut self,
        statements: &[String],
        query: &str,
    ) -> Result<String, IncrementalError> {
        let mut bound: BTreeMap<String, Value> = BTreeMap::new();
        for statement in statements {
            match variable_statement(statement) {
                None => {
                    let bound_sql = bind_variables_sql(statement, &bound)?;
                    self.dml(&bound_sql)?;
                }
                Some(v) => {
                    let value = match &v.value {
                        None => Value::Null,
                        Some(e) => {
                            let sql =
                                bind_variables_sql(&format!("SELECT {}", expr_to_sql(e)), &bound)?;
                            self.eval(&sql)?
                                .rows
                                .into_iter()
                                .next()
                                .and_then(|r| r.into_iter().next())
                                .unwrap_or(Value::Null)
                        }
                    };
                    for name in v.names {
                        bound.insert(name, value.clone());
                    }
                }
            }
        }
        bind_variables_sql(query, &bound)
    }

    fn full_table(&mut self) -> Result<Table, IncrementalError> {
        let full_pre = self.model.full_pre_operations.clone();
        let sql = self.run_script(&full_pre, &self.model.full_sql.clone())?;
        Ok(table_of(self.eval(&sql)?))
    }

    /// First run: full build. Later runs: Dataform's append or merge.
    pub fn run_incremental(&mut self) -> Result<(), IncrementalError> {
        self.clock += HOUR;
        if self.runs == 0 {
            let full = self.full_table()?;
            self.target = Some(full);
            self.runs += 1;
            return Ok(());
        }
        self.runs += 1;
        let pre = self.model.pre_operations.clone();
        let sql = self.run_script(&pre, &self.model.incremental_sql.clone())?;
        let increment = table_of(self.eval(&sql)?);
        let mut target = self
            .target
            .clone()
            .ok_or_else(|| unsupported("the table is not built"))?;
        let names: Vec<String> = target
            .columns
            .iter()
            .map(|(c, _)| c.to_lowercase())
            .collect();
        let positions: Vec<Option<usize>> = names
            .iter()
            .map(|n| {
                increment
                    .columns
                    .iter()
                    .position(|(c, _)| c.eq_ignore_ascii_case(n))
            })
            .collect();
        let project = |row: &Vec<Value>| -> Vec<Value> {
            positions
                .iter()
                .map(|p| p.map(|i| row[i].clone()).unwrap_or(Value::Null))
                .collect()
        };
        if self.model.unique_key.is_empty() {
            for row in &increment.rows {
                target.rows.push(project(row));
            }
            self.target = Some(target);
            return Ok(());
        }
        let key_index: Vec<usize> = self
            .model
            .unique_key
            .iter()
            .map(|k| {
                names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(k))
                    .ok_or_else(|| unsupported(format!("uniqueKey column {k} is not in the table")))
            })
            .collect::<Result<_, _>>()?;
        let eligible: Vec<bool> = if self.model.update_partition_filter.is_empty() {
            vec![true; target.rows.len()]
        } else {
            let condition = kumosql_sql::parse_expr(&self.model.update_partition_filter)
                .map_err(|e| unsupported(format!("cannot parse updatePartitionFilter: {e}")))?;
            self.flags(&self.model.target.clone(), true, &target, &condition)?
        };
        let key_of = |row: &[Value]| -> Option<Vec<Key>> {
            let values: Vec<&Value> = key_index.iter().map(|i| &row[*i]).collect();
            if values.iter().any(|v| v.is_null()) {
                return None;
            }
            Some(values.into_iter().map(group_key).collect())
        };
        let source_rows: Vec<Vec<Value>> = increment.rows.iter().map(project).collect();
        let mut by_key: HashMap<Vec<Key>, Vec<usize>> = HashMap::new();
        for (i, row) in source_rows.iter().enumerate() {
            if let Some(k) = key_of(row) {
                by_key.entry(k).or_default().push(i);
            }
        }
        let mut matched_sources: BTreeSet<usize> = BTreeSet::new();
        let mut updated = target.rows.clone();
        for (t, row) in target.rows.iter().enumerate() {
            if !eligible[t] {
                continue;
            }
            let Some(k) = key_of(row) else { continue };
            if let Some(matches) = by_key.get(&k) {
                if matches.len() > 1 {
                    return Err(IncrementalError::MergeConflict(
                        "MERGE: a target row matches more than one source row".into(),
                    ));
                }
                updated[t] = source_rows[matches[0]].clone();
                matched_sources.insert(matches[0]);
            }
        }
        for (i, row) in source_rows.into_iter().enumerate() {
            if !matched_sources.contains(&i) {
                updated.push(row);
            }
        }
        target.rows = updated;
        self.target = Some(target);
        Ok(())
    }

    /// Compare the table with a full recompute.
    pub fn compare(&mut self, index: usize) -> Result<BatchResult, IncrementalError> {
        let full = self.full_table()?;
        let target = self
            .target
            .clone()
            .ok_or_else(|| unsupported("the table is not built"))?;
        let ignore: BTreeSet<String> = self
            .model
            .ignore_columns
            .iter()
            .map(|c| c.to_lowercase())
            .collect();
        let keep = |t: &Table| -> Vec<usize> {
            t.columns
                .iter()
                .enumerate()
                .filter(|(_, (c, _))| !ignore.contains(&c.to_lowercase()))
                .map(|(i, _)| i)
                .collect()
        };
        let (kf, kt) = (keep(&full), keep(&target));
        if kf.len() != kt.len() {
            return Ok(BatchResult {
                status: "diverge".into(),
                error: Some("column counts differ".into()),
                ..BatchResult::agree(index)
            });
        }
        let bag = |t: &Table, k: &[usize]| -> BTreeMap<Vec<Key>, (usize, Vec<Value>)> {
            let mut out: BTreeMap<Vec<Key>, (usize, Vec<Value>)> = BTreeMap::new();
            for row in &t.rows {
                let values: Vec<Value> = k.iter().map(|i| row[*i].clone()).collect();
                let key: Vec<Key> = values.iter().map(group_key).collect();
                out.entry(key).or_insert((0, values)).0 += 1;
            }
            out
        };
        let (a, b) = (bag(&target, &kt), bag(&full, &kf));
        let diff = |x: &BTreeMap<Vec<Key>, (usize, Vec<Value>)>,
                    y: &BTreeMap<Vec<Key>, (usize, Vec<Value>)>|
         -> Vec<String> {
            let mut out = Vec::new();
            for (k, (n, row)) in x {
                let m = y.get(k).map_or(0, |e| e.0);
                for _ in m..*n {
                    out.push(row_text(row));
                }
            }
            out.truncate(5);
            out
        };
        let (extra, missing) = (diff(&a, &b), diff(&b, &a));
        if extra.is_empty() && missing.is_empty() {
            return Ok(BatchResult::agree(index));
        }
        Ok(BatchResult {
            index,
            status: "diverge".into(),
            only_incremental: extra,
            only_full: missing,
            error: None,
        })
    }

    /// Apply one batch of source DML, run the incremental table, compare.
    pub fn step(
        &mut self,
        statements: &[String],
        index: usize,
    ) -> Result<BatchResult, IncrementalError> {
        for s in statements {
            self.dml(s)?;
        }
        match self.run_incremental() {
            Ok(()) => self.compare(index),
            Err(IncrementalError::MergeConflict(e)) => Ok(BatchResult {
                status: "error".into(),
                error: Some(e),
                ..BatchResult::agree(index)
            }),
            Err(e) => Err(e),
        }
    }

    /// The source tables' current rows (for witnesses).
    pub fn database(&self) -> &Database {
        &self.db
    }
}

fn coerce(value: Value, ty: &EvalType) -> Value {
    match (value, ty) {
        (Value::Int64(i), EvalType::Float64) => Value::Float64(i as f64),
        (v, _) => v,
    }
}

fn value_literal(v: &Value) -> Result<Expr, IncrementalError> {
    let text = match v {
        Value::Null => return Ok(Expr::null()),
        Value::Bool(b) => return Ok(Expr::Literal(Literal::Bool(*b))),
        Value::Int64(i) => return Ok(Expr::Literal(Literal::Int(i.to_string()))),
        Value::Float64(f) => return Ok(Expr::Literal(Literal::Float(format!("{f:?}")))),
        Value::String(s) => return Ok(Expr::Literal(Literal::string(s.clone()))),
        Value::Numeric(d) => return Ok(Expr::Literal(Literal::Numeric(d.to_string()))),
        Value::Date(d) => {
            return Ok(Expr::Literal(Literal::Date(
                d.format("%Y-%m-%d").to_string(),
            )))
        }
        Value::Datetime(d) => {
            return Ok(Expr::Literal(Literal::Datetime(
                d.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
            )))
        }
        Value::Timestamp(micros) => {
            let dt = chrono::DateTime::from_timestamp_micros(*micros)
                .ok_or_else(|| unsupported("timestamp out of range"))?;
            dt.format("%Y-%m-%d %H:%M:%S%.f+00").to_string()
        }
        other => {
            return Err(unsupported(format!(
                "a script variable of an unmodelled type: {other:?}"
            )))
        }
    };
    Ok(Expr::Literal(Literal::Timestamp(text)))
}

/// `sql` with script variables replaced by their values.
fn bind_variables_sql(
    sql: &str,
    bound: &BTreeMap<String, Value>,
) -> Result<String, IncrementalError> {
    if bound.is_empty() {
        return Ok(sql.to_string());
    }
    let mut statement =
        kumosql_sql::parse_statement(sql).map_err(|e| unsupported(format!("cannot parse: {e}")))?;
    let mut failure = None;
    kumosql_sql::ast::walk_statement_exprs_mut(&mut statement, &mut |x| {
        if let Expr::Identifier(i) = x {
            if let Some(v) = bound.get(&i.value.to_lowercase()) {
                match value_literal(v) {
                    Ok(e) => *x = e,
                    Err(e) => failure = Some(e),
                }
            }
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(kumosql_sql::to_sql_compact(&statement))
}

/// Run every batch; the first diverging or failing batch ends the replay.
pub fn replay(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    initial: &[String],
    batches: &[Vec<String>],
) -> Result<Vec<BatchResult>, IncrementalError> {
    let mut sim = Simulation::new(model, sources, initial)?;
    let first = sim.step(&[], 0)?;
    let mut results = vec![first.clone()];
    if first.status != "agree" {
        return Ok(results);
    }
    for (i, batch) in batches.iter().enumerate() {
        let result = sim.step(batch, i + 1)?;
        let stop = result.status != "agree";
        results.push(result);
        if stop {
            break;
        }
    }
    Ok(results)
}

/// The first batch that did not agree.
pub fn first_divergence(results: &[BatchResult]) -> Option<BatchResult> {
    results.iter().find(|r| r.status != "agree").cloned()
}

// ---------------------------------------------------------------------------
// Random source changes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Gen {
    Null,
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Date(i64),
    Ts(i64),
}

impl Gen {
    fn literal(&self) -> String {
        match self {
            Gen::Null => "NULL".into(),
            Gen::Int(i) => i.to_string(),
            Gen::Float(f) => format!("{f:?}"),
            Gen::Str(s) => kumosql_sql::quote_string_literal(s),
            Gen::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
            Gen::Date(days) => {
                let d = chrono::DateTime::from_timestamp_micros(EPOCH_MICROS + days * 24 * HOUR)
                    .expect("date")
                    .date_naive();
                format!("DATE '{}'", d.format("%Y-%m-%d"))
            }
            Gen::Ts(hours) => {
                let t = chrono::DateTime::from_timestamp_micros(EPOCH_MICROS + hours * HOUR)
                    .expect("timestamp");
                format!("TIMESTAMP '{}'", t.format("%Y-%m-%d %H:%M:%S"))
            }
        }
    }
}

fn random_value(rng: &mut StdRng, ty: &str) -> Gen {
    match ty.to_uppercase().as_str() {
        "INT64" | "INTEGER" => Gen::Int(rng.gen_range(0..=3)),
        "FLOAT64" | "NUMERIC" => Gen::Float(rng.gen_range(0..=3) as f64),
        "STRING" => Gen::Str(["a", "b", "c"][rng.gen_range(0..3)].to_string()),
        "BOOL" => Gen::Bool(rng.gen_bool(0.5)),
        "DATE" => Gen::Date(rng.gen_range(0..=3)),
        _ => Gen::Ts(rng.gen_range(0..=3)),
    }
}

/// The `n`th value of a key column.
fn key_value(rng: &mut StdRng, ty: &str, n: i64) -> Gen {
    match ty.to_uppercase().as_str() {
        "FLOAT64" | "NUMERIC" => Gen::Float(n as f64),
        "STRING" => Gen::Str(format!("k{n}")),
        "DATE" => Gen::Date(n),
        "TIMESTAMP" | "DATETIME" => Gen::Ts(n),
        "BOOL" => random_value(rng, ty),
        _ => Gen::Int(n),
    }
}

type Row = Vec<(String, Gen)>;

fn where_of(row: &Row) -> String {
    row.iter()
        .map(|(c, v)| {
            if *v == Gen::Null {
                format!("`{c}` IS NULL")
            } else {
                format!("`{c}` = {}", v.literal())
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn insert_of(name: &str, row: &Row) -> String {
    format!(
        "INSERT INTO `{name}` ({}) VALUES ({})",
        row.iter()
            .map(|(c, _)| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", "),
        row.iter()
            .map(|(_, v)| v.literal())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

struct Generator<'s> {
    sources: &'s BTreeMap<String, SourceTable>,
    tables: Vec<String>,
    kinds: Vec<String>,
    rng: StdRng,
    gap_rng: StdRng,
    gap_rate: f64,
    rows: BTreeMap<String, Vec<Row>>,
    next_key: BTreeMap<String, i64>,
    next_hour: i64,
}

/// Share of `insert_new` rows that jump ahead of the previous newest event time, and by how much.
pub const GAP_RATE: f64 = 0.2;
pub const GAP_HOURS: (i64, i64) = (3, 30);

impl<'s> Generator<'s> {
    fn fresh(&mut self, name: &str, hour: Option<i64>) -> Row {
        let table = &self.sources[name];
        let mut row = Vec::new();
        for (column, ty) in &table.columns {
            let is_time = Some(column) == table.time_column.as_ref();
            let value = if table.key.contains(column) && !(is_time && table.key.len() > 1) {
                let k = self.next_key.entry(name.to_string()).or_insert(0);
                let v = *k;
                *k += 1;
                key_value(&mut self.rng, ty, v)
            } else if Some(column) == table.time_column.as_ref() {
                let h = hour.unwrap_or(self.next_hour);
                if ty.to_uppercase() == "DATE" {
                    Gen::Date(h / 24)
                } else {
                    Gen::Ts(h)
                }
            } else {
                random_value(&mut self.rng, ty)
            };
            row.push((column.clone(), value));
        }
        row
    }

    fn newest(&self, name: &str) -> Option<i64> {
        let tc = self.sources[name].time_column.as_ref()?;
        self.rows[name]
            .iter()
            .filter_map(|r| r.iter().find(|(c, _)| c == tc).map(|(_, v)| v.clone()))
            .filter_map(|v| match v {
                Gen::Ts(h) => Some(h),
                Gen::Date(d) => Some(d * 24),
                _ => None,
            })
            .max()
    }

    fn batch(&mut self) -> Vec<String> {
        let mut statements = Vec::new();
        let count = self.rng.gen_range(1..=2);
        for _ in 0..count {
            let op = self.kinds[self.rng.gen_range(0..self.kinds.len())].clone();
            if op == "empty" {
                continue;
            }
            let name = self.tables[self.rng.gen_range(0..self.tables.len())].clone();
            let table = self.sources[&name].clone();
            let newest = self.newest(&name);
            let row = match op.as_str() {
                "insert_new" | "null_key" => {
                    self.next_hour = newest.map_or(0, |n| n + 1);
                    if op == "insert_new" && self.gap_rate > 0.0 {
                        if let Some(n) = newest {
                            if self.gap_rng.gen_bool(self.gap_rate) {
                                self.next_hour =
                                    n + self.gap_rng.gen_range(GAP_HOURS.0..=GAP_HOURS.1);
                            }
                        }
                    }
                    let mut row = self.fresh(&name, None);
                    if op == "null_key" {
                        for (c, v) in row.iter_mut() {
                            if table.key.contains(c) {
                                *v = Gen::Null;
                            }
                        }
                    }
                    row
                }
                "insert_boundary" => {
                    let Some(n) = newest else { continue };
                    self.fresh(&name, Some(n))
                }
                "insert_late" => {
                    let Some(n) = newest.filter(|n| *n > 0) else {
                        continue;
                    };
                    let h = self.rng.gen_range(0..n);
                    self.fresh(&name, Some(h))
                }
                "duplicate" => {
                    let rows = &self.rows[&name];
                    if rows.is_empty() {
                        continue;
                    }
                    rows[self.rng.gen_range(0..rows.len())].clone()
                }
                "update" | "update_touch" => {
                    let rows = self.rows[&name].clone();
                    if rows.is_empty() {
                        continue;
                    }
                    let old = rows[self.rng.gen_range(0..rows.len())].clone();
                    let mut new = old.clone();
                    for (c, v) in new.iter_mut() {
                        if table.key.contains(c) || Some(&*c) == table.time_column.as_ref() {
                            continue;
                        }
                        let ty = table
                            .columns
                            .iter()
                            .find(|(x, _)| x == c)
                            .map(|(_, t)| t.clone())
                            .unwrap_or_default();
                        *v = random_value(&mut self.rng, &ty);
                    }
                    if op == "update_touch" {
                        if let Some(tc) = &table.time_column {
                            let ty = table
                                .columns
                                .iter()
                                .find(|(x, _)| x == tc)
                                .map(|(_, t)| t.to_uppercase())
                                .unwrap_or_default();
                            let h = newest.unwrap_or(0) + 1;
                            for (c, v) in new.iter_mut() {
                                if c == tc {
                                    *v = if ty == "DATE" {
                                        Gen::Date(h / 24 + 1)
                                    } else {
                                        Gen::Ts(h)
                                    };
                                }
                            }
                        }
                    }
                    if new == old {
                        continue;
                    }
                    let assignments: Vec<String> = new
                        .iter()
                        .zip(old.iter())
                        .filter(|(n, o)| n.1 != o.1)
                        .map(|(n, _)| format!("`{}` = {}", n.0, n.1.literal()))
                        .collect();
                    statements.push(format!(
                        "UPDATE `{name}` SET {} WHERE {}",
                        assignments.join(", "),
                        where_of(&old)
                    ));
                    for r in self.rows.get_mut(&name).expect("table").iter_mut() {
                        if *r == old {
                            *r = new.clone();
                        }
                    }
                    continue;
                }
                "delete" => {
                    let rows = &self.rows[&name];
                    if rows.is_empty() {
                        continue;
                    }
                    let old = rows[self.rng.gen_range(0..rows.len())].clone();
                    statements.push(format!("DELETE FROM `{name}` WHERE {}", where_of(&old)));
                    self.rows
                        .get_mut(&name)
                        .expect("table")
                        .retain(|r| *r != old);
                    continue;
                }
                _ => continue,
            };
            statements.push(insert_of(&name, &row));
            self.rows.get_mut(&name).expect("table").push(row);
        }
        statements
    }
}

/// A random initial load and `batches` batches of source DML allowed by `kinds`.
pub fn random_sequence(
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
    seed: u64,
    batches: usize,
    tables: Option<&[String]>,
    gap_rate: f64,
) -> (Vec<String>, Vec<Vec<String>>) {
    let mut rng = StdRng::seed_from_u64(seed);
    let gap_rng = StdRng::seed_from_u64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let tables: Vec<String> = match tables {
        Some(t) if !t.is_empty() => t.to_vec(),
        _ => sources.keys().cloned().collect(),
    };
    let mut initial = Vec::new();
    let mut generator = Generator {
        sources,
        tables,
        kinds: kinds.iter().cloned().collect(),
        rng: StdRng::seed_from_u64(seed.wrapping_add(1)),
        gap_rng,
        gap_rate,
        rows: sources.keys().map(|k| (k.clone(), Vec::new())).collect(),
        next_key: BTreeMap::new(),
        next_hour: 0,
    };
    for name in sources.keys() {
        for _ in 0..rng.gen_range(0..=2) {
            generator.next_hour = rng.gen_range(0..=2);
            let row = generator.fresh(name, None);
            initial.push(insert_of(name, &row));
            generator.rows.get_mut(name).expect("table").push(row);
        }
    }
    let plan = (0..batches).map(|_| generator.batch()).collect();
    (initial, plan)
}

/// A replayable source-change sequence on which the model diverges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Counterexample {
    pub initial: Vec<String>,
    pub batches: Vec<Vec<String>>,
    pub batch_index: usize,
    pub status: String,
    pub detail: String,
}

impl Counterexample {
    pub fn size(&self) -> usize {
        self.initial.len() + self.batches.iter().map(Vec::len).sum::<usize>()
    }
}

fn diverges(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    initial: &[String],
    batches: &[Vec<String>],
) -> Option<BatchResult> {
    replay(model, sources, initial, batches)
        .ok()
        .and_then(|r| first_divergence(&r))
}

/// Greedy shrink: drop whole batches, then single statements, while it still diverges.
pub fn minimize(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    initial: &[String],
    batches: &[Vec<String>],
) -> (Vec<String>, Vec<Vec<String>>) {
    let mut initial = initial.to_vec();
    let mut batches = batches.to_vec();
    let still = |i: &[String], b: &[Vec<String>]| diverges(model, sources, i, b).is_some();
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..batches.len()).rev() {
            let mut trial = batches.clone();
            trial.remove(i);
            if still(&initial, &trial) {
                batches = trial;
                changed = true;
            }
        }
        for i in (0..initial.len()).rev() {
            let mut trial = initial.clone();
            trial.remove(i);
            if still(&trial, &batches) {
                initial = trial;
                changed = true;
            }
        }
        'outer: for bi in 0..batches.len() {
            for si in (0..batches[bi].len()).rev() {
                let mut trial = batches.clone();
                trial[bi].remove(si);
                if still(&initial, &trial) {
                    batches = trial;
                    changed = true;
                    break 'outer;
                }
            }
        }
    }
    if let Some(r) = diverges(model, sources, &initial, &batches) {
        batches.truncate(r.index);
    }
    (initial, batches)
}

/// Look for a source-change sequence allowed by `kinds` that makes the model diverge.
pub fn search_divergence(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
    search: &SearchOptions,
) -> Result<Option<Counterexample>, IncrementalError> {
    if let Some(bad) = kinds.iter().find(|k| !CHANGE_KINDS.contains(&k.as_str())) {
        return Err(unsupported(format!("unknown change kinds: [{bad}]")));
    }
    let deadline = search.time_limit.map(|d| Instant::now() + d);
    for s in 0..search.seeds {
        if deadline.is_some_and(|d| Instant::now() > d) {
            return Err(unsupported(format!(
                "timeout: counterexample search ran out of time after {s} of {} random sequences",
                search.seeds
            )));
        }
        let (initial, plan) = random_sequence(
            sources,
            kinds,
            search.seed * 100_003 + s,
            search.batches,
            search.tables.as_deref(),
            GAP_RATE,
        );
        let Ok(results) = replay(model, sources, &initial, &plan) else {
            continue;
        };
        if first_divergence(&results).is_some() {
            let (small_i, small_b) = minimize(model, sources, &initial, &plan);
            let Some(last) = diverges(model, sources, &small_i, &small_b) else {
                continue;
            };
            let detail = last.error.clone().unwrap_or_else(|| {
                format!(
                    "incremental has {} extra and {} missing rows",
                    last.only_incremental.len(),
                    last.only_full.len()
                )
            });
            return Ok(Some(Counterexample {
                initial: small_i,
                batches: small_b,
                batch_index: last.index,
                status: last.status,
                detail,
            }));
        }
    }
    Ok(None)
}

/// Search settings of [`check_incremental`].
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub seeds: u64,
    pub batches: usize,
    pub seed: u64,
    /// Source tables the changes may touch (default: all), by any spelling of their name. A model
    /// that reads none of them is checked with batches that change nothing.
    pub tables: Option<Vec<String>>,
    pub time_limit: Option<Duration>,
    /// What a scan is told about the source tables and the output.
    pub stated: StatedFacts,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            seeds: 60,
            batches: 4,
            seed: 0,
            tables: None,
            time_limit: Some(Duration::from_secs(30)),
            stated: StatedFacts::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Static proof rules
// ---------------------------------------------------------------------------

/// A decision about a model under a contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    /// `safe`, `diverges`, `nondeterministic`, `unknown`, `unsupported` or `timeout`.
    pub outcome: String,
    pub rule: String,
    pub detail: String,
    pub counterexample: Option<Counterexample>,
}

impl Verdict {
    pub fn new(outcome: &str, rule: &str, detail: impl Into<String>) -> Self {
        Verdict {
            outcome: outcome.into(),
            rule: rule.into(),
            detail: detail.into(),
            counterexample: None,
        }
    }
}

/// `sql` when it is one `SELECT`.
pub(crate) fn parse_select(sql: &str) -> Option<Query> {
    let q = kumosql_sql::parse_query(sql).ok()?;
    sqlutil::single_select(&q)?;
    Some(q)
}

fn select_of(q: &Query) -> &Select {
    sqlutil::single_select(q).expect("single select")
}

fn is_old_date(e: &Expr) -> bool {
    let mut literals = Vec::new();
    let mut other = false;
    sqlutil::walk(e, &mut |n| match n {
        Expr::Literal(Literal::String(s)) => literals.push(s.value.clone()),
        Expr::Literal(Literal::Date(s))
        | Expr::Literal(Literal::Timestamp(s))
        | Expr::Literal(Literal::Datetime(s)) => literals.push(s.clone()),
        Expr::Function(f)
            if matches!(f.upper_name().as_str(), "TIMESTAMP" | "DATE" | "DATETIME") => {}
        Expr::Cast { .. } | Expr::Nested(_) => {}
        _ => other = true,
    });
    if literals.len() != 1 || other {
        return false;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(\d{4})-\d{2}-\d{2}(?:[ T][0-9:.]+)?(?:[+-]\d{2}(?::?\d{2})?|Z| UTC)?$")
            .expect("regex")
    });
    re.captures(literals[0].trim())
        .and_then(|c| c[1].parse::<i32>().ok())
        .is_some_and(|y| y <= 2000)
}

fn column_name(e: &Expr) -> Option<String> {
    sqlutil::column_parts(e.unnested())
        .and_then(|p| p.last().cloned())
        .map(|s| s.to_lowercase())
}

/// `ts >[=] [TIMESTAMP_SUB(]COALESCE((SELECT MAX(col) FROM self), <old date>)[, ...)]`:
/// returns `>` or `>=` (a lookback only lowers the boundary, so it reads `>=`).
fn watermark_predicate(
    conjunct: &Expr,
    target: &str,
    source_column: &str,
    target_column: &str,
) -> Option<&'static str> {
    let Expr::BinaryOp { left, op, right } = conjunct.unnested() else {
        return None;
    };
    let strict = match op {
        BinaryOperator::Gt => true,
        BinaryOperator::GtEq => false,
        _ => return None,
    };
    if column_name(left)? != source_column.to_lowercase() || !sqlutil::is_column(left.unnested()) {
        return None;
    }
    let mut right = right.unnested();
    let mut lookback = false;
    if let Expr::Function(f) = right {
        if matches!(
            f.upper_name().as_str(),
            "TIMESTAMP_SUB" | "DATETIME_SUB" | "DATE_SUB"
        ) {
            let amount = match f.args.get(1) {
                Some(FunctionArg::Expr(Expr::Literal(Literal::Interval(i)))) => {
                    i.value.unnested().clone()
                }
                _ => return None,
            };
            let ok = match &amount {
                Expr::Literal(Literal::Int(t)) | Expr::Literal(Literal::Float(t)) => {
                    t.parse::<f64>().is_ok_and(|v| v >= 0.0)
                }
                _ => false,
            };
            if !ok {
                return None;
            }
            right = match f.args.first() {
                Some(FunctionArg::Expr(e)) => e.unnested(),
                _ => return None,
            };
            lookback = true;
        }
    }
    let Expr::Function(coalesce) = right else {
        return None;
    };
    if coalesce.upper_name() != "COALESCE" || coalesce.args.len() != 2 {
        return None;
    }
    let (Some(FunctionArg::Expr(first)), Some(FunctionArg::Expr(default))) =
        (coalesce.args.first(), coalesce.args.get(1))
    else {
        return None;
    };
    if !is_old_date(default) {
        return None;
    }
    let Expr::Subquery(sub) = first.unnested() else {
        return None;
    };
    if sub.with.is_some() || sub.limit.is_some() || !sub.order_by.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &sub.body else {
        return None;
    };
    if s.projection.len() != 1
        || s.where_clause.is_some()
        || s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || s.distinct
        || s.from.len() != 1
        || !s.from[0].joins.is_empty()
    {
        return None;
    }
    let SelectItem::Expr { expr: agg, .. } = &s.projection[0] else {
        return None;
    };
    let Expr::Function(max) = agg.unnested() else {
        return None;
    };
    if max.upper_name() != "MAX" || max.distinct || max.args.len() != 1 || max.over.is_some() {
        return None;
    }
    let Some(FunctionArg::Expr(inner)) = max.args.first() else {
        return None;
    };
    if column_name(inner)? != target_column.to_lowercase() {
        return None;
    }
    let TableFactor::Table {
        name,
        system_time: None,
        sample: None,
        alias,
    } = &s.from[0].relation
    else {
        return None;
    };
    let table = name.parts().join(".");
    if !table.eq_ignore_ascii_case(target) {
        return None;
    }
    if let Some(parts) = sqlutil::column_parts(inner.unnested()) {
        if parts.len() == 2 {
            let own = alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default());
            if !parts[0].eq_ignore_ascii_case(&own) {
                return None;
            }
        }
    }
    Some(if !strict || lookback { ">=" } else { ">" })
}

/// A single-table select-project-filter with no state across rows; the clock only as an
/// ignored audit column.
fn row_wise(q: &Query, ignore: &BTreeSet<String>) -> bool {
    if q.with.is_some() || q.limit.is_some() || !q.order_by.is_empty() {
        return false;
    }
    let Some(s) = sqlutil::single_select(q) else {
        return false;
    };
    if s.from.len() != 1
        || !s.from[0].joins.is_empty()
        || s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || s.distinct
        || !s.window.is_empty()
    {
        return false;
    }
    if !matches!(s.from[0].relation, TableFactor::Table { .. }) {
        return false;
    }
    let banned = |e: &Expr| -> bool {
        let mut bad =
            sqlutil::has_aggregate(e) || sqlutil::has_window(e) || sqlutil::has_subquery(e);
        sqlutil::walk(e, &mut |n| {
            if let Expr::Function(f) = n {
                let name = f.upper_name();
                if name == "UNNEST" || is_volatile_function(&name) {
                    bad = true;
                }
            }
        });
        bad
    };
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                // the run's clock or user
                let audit = matches!(expr.unnested(), Expr::Function(f) if matches!(
                    volatility(&f.upper_name()),
                    Some(Volatility::Clock | Volatility::User)
                )) && alias
                    .as_ref()
                    .is_some_and(|a| ignore.contains(&a.value.to_lowercase()));
                if !audit && banned(expr) {
                    return false;
                }
            }
            SelectItem::Wildcard(o) if o.replace.is_empty() => {}
            _ => return false,
        }
    }
    !s.where_clause.as_ref().is_some_and(banned)
}

fn without_conjuncts(q: &Query, drop: &dyn Fn(&Expr) -> bool) -> Query {
    let mut copy = q.clone();
    if let SetExpr::Select(s) = &mut copy.body {
        let kept: Vec<Expr> = sqlutil::split_and_opt(s.where_clause.as_ref())
            .into_iter()
            .filter(|c| !drop(c))
            .cloned()
            .collect();
        s.where_clause = sqlutil::and_all(kept);
    }
    copy
}

fn text(q: &Query) -> String {
    sqlutil::plain_query_sql(q)
}

/// The output name under which `column` is selected unchanged.
fn projected_as(s: &Select, column: &str) -> Option<String> {
    for item in &s.projection {
        match item {
            SelectItem::Wildcard(_) => return Some(column.to_string()),
            SelectItem::Expr { expr, alias }
                if column_name(expr).as_deref() == Some(&column.to_lowercase())
                    && sqlutil::is_column(expr.unnested()) =>
            {
                return Some(
                    alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| expr.implicit_name().unwrap_or_default()),
                );
            }
            _ => {}
        }
    }
    None
}

fn from_table(s: &Select) -> Option<String> {
    match &s.from.first()?.relation {
        TableFactor::Table { name, .. } => Some(name.parts().join(".")),
        _ => None,
    }
}

fn lookup_source<'a>(
    sources: &'a BTreeMap<String, SourceTable>,
    name: &str,
) -> Option<(&'a String, &'a SourceTable)> {
    sources.iter().find(|(k, _)| {
        k.eq_ignore_ascii_case(name)
            || name
                .to_lowercase()
                .ends_with(&format!(".{}", k.to_lowercase()))
    })
}

/// Whether two spellings can name one table: equal, or one is the other without its leading parts.
pub fn same_table(a: &str, b: &str) -> bool {
    let parts = |name: &str| -> Vec<String> {
        name.replace('`', "")
            .split('.')
            .map(|part| part.trim().to_lowercase())
            .collect()
    };
    let (a, b) = (parts(a), parts(b));
    a.iter().rev().zip(b.iter().rev()).all(|(x, y)| x == y)
}

struct Shape {
    full: Query,
    incremental: Query,
    conjunct: Expr,
    op: &'static str,
    table: SourceTable,
}

/// The watermark shape shared by R1-R3: the incremental query is the full query plus one
/// watermark conjunct on the source's event time.
fn watermark_shape(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    strip_qualify: bool,
) -> Option<Shape> {
    if !modelled_exactly(model) {
        return None;
    }
    let mut full = parse_select(&model.full_sql)?;
    let mut incremental = parse_select(&model.incremental_sql)?;
    if strip_qualify {
        for q in [&mut full, &mut incremental] {
            if let SetExpr::Select(s) = &mut q.body {
                s.qualify = None;
            }
        }
    }
    let ignore: BTreeSet<String> = model
        .ignore_columns
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    if !row_wise(&full, &ignore) {
        return None;
    }
    let (_, table) = lookup_source(sources, &from_table(select_of(&full))?)?;
    let tc = table.time_column.clone()?;
    let target_tc = projected_as(select_of(&full), &tc)?;
    let marks: Vec<(Expr, &'static str)> =
        sqlutil::split_and_opt(select_of(&incremental).where_clause.as_ref())
            .into_iter()
            .filter_map(|c| {
                watermark_predicate(c, &model.target, &tc, &target_tc).map(|op| (c.clone(), op))
            })
            .collect();
    if marks.len() != 1 {
        return None;
    }
    let (conjunct, op) = marks.into_iter().next()?;
    let tc_lower = tc.to_lowercase();
    let full = without_conjuncts(
        &full,
        &|c| matches!(c.unnested(), Expr::BinaryOp { left, op: BinaryOperator::Gt | BinaryOperator::GtEq, right } if column_name(left).as_deref() == Some(&tc_lower) && is_old_date(right)),
    );
    let stripped = without_conjuncts(&incremental, &|c| c == &conjunct);
    if text(&stripped) != text(&full) {
        return None;
    }
    Some(Shape {
        full,
        incremental,
        conjunct,
        op,
        table: table.clone(),
    })
}

fn subset(kinds: &BTreeSet<String>, allowed: &[&str]) -> bool {
    kinds.iter().all(|k| allowed.contains(&k.as_str()))
}

/// R1 (append-only strict watermark) and R2 (merge on a watermark) over a row-wise query.
pub fn prove_watermark(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
) -> Option<Verdict> {
    let shape = watermark_shape(model, sources, false)?;
    let _ = (&shape.incremental, &shape.conjunct);
    if model.unique_key.is_empty() {
        if shape.op == ">" && subset(kinds, &["insert_new", "empty"]) {
            return Some(Verdict::new(
                "safe",
                "R1 append-only strict watermark",
                "row-wise query, strict watermark on the table's own time column, in-order inserts only",
            ));
        }
        return None;
    }
    let key: BTreeSet<String> = model.unique_key.iter().map(|k| k.to_lowercase()).collect();
    let declared: BTreeSet<String> = shape.table.key.iter().map(|k| k.to_lowercase()).collect();
    if key != declared || declared.is_empty() {
        return None;
    }
    if shape.table.key.iter().any(|k| {
        projected_as(select_of(&shape.full), k).map(|p| p.to_lowercase()) != Some(k.to_lowercase())
    }) {
        return None;
    }
    let mut allowed = vec!["insert_new", "update_touch", "empty"];
    if shape.op == ">=" {
        allowed.push("insert_boundary");
    }
    if kinds.contains("update_touch") && select_of(&shape.full).where_clause.is_some() {
        return None;
    }
    subset(kinds, &allowed).then(|| {
        Verdict::new(
            "safe",
            "R2 merge on a watermark",
            "row-wise query, merge on the source's unique key, every change at or after the table's newest time",
        )
    })
}

/// R3: the R1/R2 query plus `QUALIFY ROW_NUMBER() OVER (PARTITION BY <source key> ...) = 1`:
/// exact re-deliveries are absorbed.
pub fn prove_key_dedup(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
) -> Option<Verdict> {
    let full = parse_select(&model.full_sql)?;
    let incremental = parse_select(&model.incremental_sql)?;
    let (_, table) = lookup_source(sources, &from_table(select_of(&full))?)?;
    if table.key.is_empty() {
        return None;
    }
    let key: BTreeSet<String> = table.key.iter().map(|k| k.to_lowercase()).collect();
    let dedup = |q: &Query| -> bool {
        let Some(qualify) = &select_of(q).qualify else {
            return false;
        };
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = qualify.unnested()
        else {
            return false;
        };
        if !matches!(right.unnested(), Expr::Literal(Literal::Int(t)) if t == "1") {
            return false;
        }
        let Expr::Function(f) = left.unnested() else {
            return false;
        };
        let Some(WindowType::Spec(spec)) = &f.over else {
            return false;
        };
        f.upper_name() == "ROW_NUMBER"
            && spec.base.is_none()
            && spec
                .partition_by
                .iter()
                .filter_map(column_name)
                .collect::<BTreeSet<_>>()
                == key
            && spec.partition_by.len() == key.len()
    };
    if !dedup(&full) || !dedup(&incremental) {
        return None;
    }
    let shape = watermark_shape(model, sources, true)?;
    let model_key: BTreeSet<String> = model.unique_key.iter().map(|k| k.to_lowercase()).collect();
    if model.unique_key.is_empty() {
        if shape.op == ">" && subset(kinds, &["insert_new", "duplicate", "empty"]) {
            return Some(Verdict::new(
                "safe",
                "R3 key de-duplication",
                "R1 append over a query that keeps one row per source key; re-deliveries are absorbed",
            ));
        }
        return None;
    }
    if model_key != key {
        return None;
    }
    let mut allowed = vec!["insert_new", "update_touch", "duplicate", "empty"];
    if shape.op == ">=" {
        allowed.push("insert_boundary");
    }
    if kinds.contains("update_touch") && select_of(&shape.full).where_clause.is_some() {
        return None;
    }
    subset(kinds, &allowed).then(|| {
        Verdict::new(
            "safe",
            "R3 key de-duplication",
            "R2 merge over a query that keeps one row per source key; re-deliveries are absorbed",
        )
    })
}

/// R6: an R1 append over a fact table joined (inner or left, fact first) to tables the contract
/// never changes.
pub fn prove_frozen_dimensions(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
    tables: Option<&[String]>,
) -> Option<Verdict> {
    if !modelled_exactly(model)
        || !model.unique_key.is_empty()
        || !subset(kinds, &["insert_new", "empty"])
    {
        return None;
    }
    let changing: Vec<String> = tables
        .map(|t| t.to_vec())
        .unwrap_or_else(|| sources.keys().cloned().collect());
    let full = parse_select(&model.full_sql)?;
    let incremental = parse_select(&model.incremental_sql)?;
    let s = select_of(&full);
    if s.from.len() != 1
        || s.from[0].joins.is_empty()
        || s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || s.distinct
    {
        return None;
    }
    let fact_name = from_table(s)?;
    let (fact_key, fact) = lookup_source(sources, &fact_name)?;
    let tc = fact.time_column.clone()?;
    for j in &s.from[0].joins {
        if !matches!(j.kind, JoinKind::Inner | JoinKind::Left) {
            return None;
        }
        let TableFactor::Table { name, .. } = &j.relation else {
            return None;
        };
        let (dim_key, _) = lookup_source(sources, &name.parts().join("."))?;
        if changing.contains(dim_key) {
            return None;
        }
    }
    if !changing.iter().all(|t| t == fact_key) {
        return None;
    }
    let banned = s.projection.iter().any(|i| match i {
        SelectItem::Expr { expr, .. } => {
            sqlutil::has_aggregate(expr) || sqlutil::has_window(expr) || sqlutil::has_subquery(expr)
        }
        _ => false,
    });
    if banned {
        return None;
    }
    let target_tc = projected_as(s, &tc)?;
    let marks: Vec<(Expr, &'static str)> =
        sqlutil::split_and_opt(select_of(&incremental).where_clause.as_ref())
            .into_iter()
            .filter_map(|c| {
                watermark_predicate(c, &model.target, &tc, &target_tc).map(|op| (c.clone(), op))
            })
            .collect();
    if marks.len() != 1 || marks[0].1 != ">" {
        return None;
    }
    let stripped = without_conjuncts(&incremental, &|c| c == &marks[0].0);
    (text(&stripped) == text(&full)).then(|| {
        Verdict::new(
            "safe",
            "R6 frozen dimensions",
            "append over a fact table joined to tables the contract never changes, strict watermark, in-order inserts",
        )
    })
}

/// R7: an incremental model that merges a full re-run of its query on a key that is unique,
/// never NULL and only ever gains values (see the module docs of the Python original). Read here
/// for a single-source select-project-filter (or `GROUP BY` the key) over a source whose declared
/// key is the model's key.
pub fn prove_full_rerun_merge(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
    tables: Option<&[String]>,
) -> Option<Verdict> {
    if !modelled_exactly(model) || model.unique_key.is_empty() {
        return None;
    }
    let full = parse_select(&model.full_sql)?;
    let incremental = parse_select(&model.incremental_sql)?;
    if text(&full) != text(&incremental) {
        return None;
    }
    let s = select_of(&full);
    if s.from.len() != 1
        || !s.from[0].joins.is_empty()
        || s.qualify.is_some()
        || full.limit.is_some()
    {
        return None;
    }
    let (source_key, table) = lookup_source(sources, &from_table(s)?)?;
    let changing: Vec<String> = tables
        .map(|t| t.to_vec())
        .unwrap_or_else(|| sources.keys().cloned().collect());
    let frozen = !changing.contains(source_key);
    let key: BTreeSet<String> = model.unique_key.iter().map(|k| k.to_lowercase()).collect();
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            let mut volatile = sqlutil::has_window(expr);
            sqlutil::walk(expr, &mut |n| {
                if let Expr::Function(f) = n {
                    if volatility(&f.upper_name()).is_some() {
                        volatile = true;
                    }
                }
            });
            if volatile
                && !model.ignore_columns.iter().any(|c| {
                    item.output_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case(c))
                })
            {
                return None;
            }
        }
    }
    let grows = subset(
        kinds,
        &[
            "insert_new",
            "insert_late",
            "insert_boundary",
            "update",
            "update_touch",
            "empty",
        ],
    );
    let declared: BTreeSet<String> = table.key.iter().map(|k| k.to_lowercase()).collect();
    let key_projected = model
        .unique_key
        .iter()
        .all(|k| projected_as(s, k).is_some_and(|p| p.eq_ignore_ascii_case(k)));
    let filter_ok = |e: Option<&Expr>| -> bool {
        e.is_none_or(|w| {
            !sqlutil::has_subquery(w)
                && sqlutil::columns_of(w)
                    .iter()
                    .all(|c| column_name(c).is_some_and(|n| key.contains(&n) || frozen))
        })
    };
    if !key_projected || !(grows || frozen) {
        return None;
    }
    match &s.group_by {
        None => {
            if declared != key || s.distinct || s.having.is_some() {
                return None;
            }
            if s.projection
                .iter()
                .any(|i| matches!(i, SelectItem::Expr { expr, .. } if sqlutil::has_aggregate(expr)))
            {
                return None;
            }
            if !filter_ok(s.where_clause.as_ref()) {
                return None;
            }
            if kinds.contains("duplicate") || kinds.contains("null_key") || kinds.contains("delete")
            {
                return None;
            }
        }
        Some(GroupBy::Items(items)) => {
            let groups: BTreeSet<String> = items
                .iter()
                .filter_map(|i| match i {
                    GroupByItem::Expr(e) if sqlutil::is_column(e.unnested()) => column_name(e),
                    _ => None,
                })
                .collect();
            if groups != key
                || items.len() != key.len()
                || s.having.is_some()
                || !filter_ok(s.where_clause.as_ref())
            {
                return None;
            }
            let key_never_null = key.is_subset(&declared) || kinds.iter().all(|k| k != "null_key");
            if !key_never_null || kinds.contains("delete") {
                return None;
            }
            if !(key.is_subset(&declared)
                || subset(
                    kinds,
                    &[
                        "insert_new",
                        "insert_late",
                        "insert_boundary",
                        "duplicate",
                        "empty",
                    ],
                )
                || frozen)
            {
                return None;
            }
        }
        Some(GroupBy::All) => return None,
    }
    Some(Verdict::new(
        "safe",
        "R7 merge of a full re-run",
        "the key is unique and never NULL in every reachable state, the query has a single result, and no key ever leaves it",
    ))
}

/// A `safe` verdict from the first proof rule that applies.
pub fn prove(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
    tables: Option<&[String]>,
) -> Option<Verdict> {
    prove_watermark(model, sources, kinds)
        .or_else(|| prove_key_dedup(model, sources, kinds))
        .or_else(|| prove_frozen_dimensions(model, sources, kinds, tables))
        .or_else(|| prove_full_rerun_merge(model, sources, kinds, tables))
}

// ---------------------------------------------------------------------------
// Ties
// ---------------------------------------------------------------------------

/// The constructs of the full query whose result can depend on how ties are broken.
pub fn tie_reasons(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
) -> Vec<String> {
    let keys: HashMap<String, Vec<Vec<String>>> = sources
        .iter()
        .filter(|(_, t)| !t.key.is_empty())
        .map(|(n, t)| {
            (
                n.to_lowercase(),
                vec![t.key.iter().map(|k| k.to_lowercase()).collect()],
            )
        })
        .collect();
    let report = kumosql_prover::check_tie_determinism(&model.full_sql, &keys);
    report
        .findings
        .iter()
        .map(|f| format!("{}: {}", f.function, f.detail))
        .collect()
}

/// Whether evaluating the full query on the same rows in reverse order gives another result.
pub fn differs_by_row_order(model: &IncrementalModel, db: &Database) -> Option<String> {
    let options = EvalOptions {
        now_micros: Some(CLOCK_START),
        ..EvalOptions::default()
    };
    let forward = evaluate(&model.full_sql, db, &options).ok()?;
    let mut reversed = Database::new();
    for name in db.names() {
        let table = db.table(name)?;
        let mut rows = table.rows.clone();
        rows.reverse();
        reversed.add(name, Table::new(table.columns.clone(), rows));
    }
    let backward = evaluate(&model.full_sql, &reversed, &options).ok()?;
    if kumosql_eval::results_bag_equal(&forward, &backward) {
        None
    } else {
        Some("the full refresh returns different rows when the same source rows are read in another order".into())
    }
}

/// A reachable source state on which the full query depends on row order, or `None`.
pub fn tie_witness(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &BTreeSet<String>,
    search: &SearchOptions,
) -> Option<Counterexample> {
    for s in 0..search.seeds {
        let (initial, plan) = random_sequence(
            sources,
            kinds,
            search.seed * 7919 + s,
            search.batches,
            search.tables.as_deref(),
            0.0,
        );
        let mut statements = initial.clone();
        let Ok(mut sim) = Simulation::new(model, sources, &[]) else {
            return None;
        };
        for (i, stmt) in initial.iter().chain(plan.iter().flatten()).enumerate() {
            if sim.dml(stmt).is_err() {
                break;
            }
            if i >= initial.len() {
                statements.push(stmt.clone());
            }
            if let Some(detail) = differs_by_row_order(model, sim.database()) {
                return Some(Counterexample {
                    initial: statements.clone(),
                    batches: Vec::new(),
                    batch_index: 0,
                    status: "nondeterministic".into(),
                    detail,
                });
            }
        }
    }
    None
}

/// Decide whether the model equals its full refresh under every change in `kinds`.
pub fn check_incremental(
    model: &IncrementalModel,
    sources: &BTreeMap<String, SourceTable>,
    kinds: &[&str],
    search: &SearchOptions,
) -> Verdict {
    let mut kinds: BTreeSet<String> = kinds.iter().map(|k| k.to_string()).collect();
    // the changing tables as this model spells them; none of them means nothing changes for it
    let mut own = search.clone();
    if let Some(tables) = &search.tables {
        let read: Vec<String> = sources
            .keys()
            .filter(|source| tables.iter().any(|table| same_table(source, table)))
            .cloned()
            .collect();
        if read.is_empty() {
            kinds = BTreeSet::from(["empty".to_string()]);
            own.tables = None;
        } else {
            own.tables = Some(read);
        }
    }
    if sources.is_empty() {
        // no source can change, so the only batches are runs of the model
        kinds = BTreeSet::from(["empty".to_string()]);
    }
    let search = &own;
    if !model.unmodelled.is_empty() {
        return Verdict::new(
            "unsupported",
            "configuration",
            format!("not modelled: {}", model.unmodelled.join(", ")),
        );
    }
    if let Some(proof) = prove(model, sources, &kinds, search.tables.as_deref()) {
        return proof;
    }
    let reasons = tie_reasons(model, sources);
    if !reasons.is_empty() {
        if let Some(witness) = tie_witness(model, sources, &kinds, search) {
            let mut v = Verdict::new("nondeterministic", "tie witness", witness.detail.clone());
            v.counterexample = Some(witness);
            return v;
        }
    }
    match search_divergence(model, sources, &kinds, search) {
        Err(IncrementalError::Unsupported(e)) if e.starts_with("timeout") => {
            Verdict::new("timeout", "counterexample search", e)
        }
        Err(e) => Verdict::new("unsupported", "simulator", e.to_string()),
        Ok(Some(found)) => {
            let mut v = Verdict::new("diverges", "counterexample search", found.detail.clone());
            v.counterexample = Some(found);
            v
        }
        Ok(None) => Verdict::new(
            "unknown",
            "counterexample search",
            format!(
                "no divergence in {} random sequences; no proof rule applies",
                search.seeds
            ),
        ),
    }
}

// ---------------------------------------------------------------------------
// Scanning a project
// ---------------------------------------------------------------------------

/// A type guessed from a column name.
pub fn guess_type(column: &str) -> &'static str {
    let c = column.to_lowercase();
    if c == "id"
        || c.ends_with("_id")
        || c.ends_with("_count")
        || c == "n"
        || c.ends_with("_n")
        || c == "qty"
        || c == "quantity"
    {
        "INT64"
    } else if c.ends_with("_at")
        || c == "ts"
        || c.ends_with("_ts")
        || c.ends_with("_time")
        || c == "timestamp"
    {
        "TIMESTAMP"
    } else if c.ends_with("_date") || c == "date" || c == "day" || c == "dt" {
        "DATE"
    } else if c.starts_with("is_") || c.starts_with("has_") {
        "BOOL"
    } else if c == "amount"
        || c == "price"
        || c.ends_with("_amount")
        || c == "value"
        || c == "total"
    {
        "FLOAT64"
    } else {
        "STRING"
    }
}

/// Source tables rebuilt from the columns a model's query reads: an `id` column is the key and a
/// `*_at` / `ts` column the event time. `overrides` replaces a guess with real columns.
pub fn infer_sources(
    model: &IncrementalModel,
    overrides: &BTreeMap<String, Vec<(String, String)>>,
) -> BTreeMap<String, SourceTable> {
    let mut out: BTreeMap<String, SourceTable> = BTreeMap::new();
    for sql in [&model.full_sql, &model.incremental_sql] {
        let Ok(q) = kumosql_sql::parse_query(sql) else {
            continue;
        };
        let tables: Vec<String> = q.referenced_tables().iter().map(|t| t.dotted()).collect();
        let mut columns: BTreeSet<String> = BTreeSet::new();
        q.walk_exprs(|e| {
            for c in sqlutil::columns_of(e) {
                if let Some(n) = column_name(c) {
                    columns.insert(n);
                }
            }
        });
        for t in tables {
            if t.eq_ignore_ascii_case(&model.target) {
                continue;
            }
            let entry = out.entry(t.clone()).or_default();
            if let Some(real) = overrides.get(&t) {
                entry.columns = real.clone();
            } else {
                for c in &columns {
                    if !entry.columns.iter().any(|(x, _)| x == c) {
                        entry.columns.push((c.clone(), guess_type(c).to_string()));
                    }
                }
            }
        }
    }
    let single = out.len() == 1;
    for table in out.values_mut() {
        if table.columns.iter().any(|(c, _)| c == "id") {
            table.key = vec!["id".into()];
        }
        table.time_column = table
            .columns
            .iter()
            .find(|(c, t)| (c.ends_with("_at") || c == "ts") && t == "TIMESTAMP")
            .map(|(c, _)| c.clone());
        let _ = single;
    }
    out
}

/// What the caller states about the tables, in place of what [`infer_sources`] reads from the names
/// of columns. A verdict rests on it: nothing here checks that it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatedFacts {
    /// A source table, by any spelling of its name, and the columns that identify its rows.
    pub keys: Vec<(String, Vec<String>)>,
    /// A source table and the column with the time of its rows.
    pub event_times: Vec<(String, String)>,
    /// Output columns that may differ from a full refresh, such as a load time.
    pub ignore_columns: Vec<String>,
}

/// Whether a column of type `ty` can hold an event time.
pub fn is_event_time_type(ty: &str) -> bool {
    ["DATE", "DATETIME", "TIMESTAMP"]
        .iter()
        .any(|t| ty.eq_ignore_ascii_case(t))
}

/// The tables `model` reads: [`infer_sources`] with the columns a schema has (see
/// [`known_source_columns`]) and the stated keys and event times. The model gets the stated
/// columns to ignore.
pub fn stated_sources(
    model: &mut IncrementalModel,
    columns: &BTreeMap<String, Vec<(String, String)>>,
    stated: &StatedFacts,
) -> BTreeMap<String, SourceTable> {
    let mut sources = infer_sources(model, &known_source_columns(model, columns));
    for (name, table) in &mut sources {
        for (_, key) in stated.keys.iter().filter(|(t, _)| same_table(t, name)) {
            table.key = key.iter().map(|c| c.to_lowercase()).collect();
            for column in &table.key {
                if !table.columns.iter().any(|(c, _)| c == column) {
                    let ty = guess_type(column).to_string();
                    table.columns.push((column.clone(), ty));
                }
            }
        }
        for (_, time) in stated
            .event_times
            .iter()
            .filter(|(t, _)| same_table(t, name))
        {
            let time = time.to_lowercase();
            match table.columns.iter_mut().find(|(c, _)| *c == time) {
                Some((_, ty)) if is_event_time_type(ty) => {}
                Some((_, ty)) => *ty = "TIMESTAMP".into(),
                None => table.columns.push((time.clone(), "TIMESTAMP".into())),
            }
            table.time_column = Some(time);
        }
    }
    model
        .ignore_columns
        .extend(stated.ignore_columns.iter().cloned());
    sources
}

/// The three contracts a project scan asks about.
pub const CONTRACTS: [(&str, &[&str]); 3] = [
    ("append_only", &["insert_new", "empty"]),
    (
        "late_and_duplicate",
        &["insert_new", "insert_late", "duplicate", "empty"],
    ),
    (
        "mutable",
        &[
            "insert_new",
            "insert_late",
            "duplicate",
            "update",
            "delete",
            "empty",
        ],
    ),
];

/// One model's verdicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanRow {
    pub model: String,
    pub verdicts: BTreeMap<String, Verdict>,
}

/// Whether a loaded statement still holds a Dataform expression the loader could not resolve.
fn masked_interpolation(text: &str) -> bool {
    text.contains("__sqlx_token_") || text.contains("${")
}

/// The [`IncrementalModel`] a loaded incremental table executes, read from
/// [`kumosql_pipeline::Model::incremental_execution`]: the full query and full-refresh operations,
/// the separate incremental query and operations, the merge `uniqueKey` (never an assertion key)
/// and `updatePartitionFilter`. SQLX projects and compiled graphs give the same model for the same
/// definition.
///
/// Settings the loader could not read become [`IncrementalModel::unmodelled`], so
/// [`check_incremental`] answers `unsupported` for them. A model with an unresolved Dataform
/// expression, or one built without an incremental execution and without a SQLX config to read
/// it from, is an error rather than a guess.
pub fn incremental_model_from_pipeline(
    model: &kumosql_pipeline::Model,
) -> Result<IncrementalModel, IncrementalError> {
    let key = model.key();
    if model.kind != kumosql_pipeline::ModelKind::Incremental {
        return Err(unsupported("not an incremental table"));
    }
    let Some(run) = &model.incremental_execution else {
        // A model built by hand: only its SQLX config says which key the merge matches on.
        let has_config = split_sqlx_sections(&model.raw_text).is_ok_and(|sections| {
            sections
                .iter()
                .any(|s| s.kind == SqlxSectionKind::Config && !s.text.trim().is_empty())
        });
        if has_config {
            return parse_incremental_sqlx(&model.raw_text, &key);
        }
        return Err(unsupported(
            "the model carries no incremental execution (incremental query, operations and merge key), so its incremental runs cannot be modelled",
        ));
    };
    let texts = std::iter::once(&model.sql)
        .chain(std::iter::once(&run.query))
        .chain(&model.pre_operations)
        .chain(&model.post_operations)
        .chain(&run.pre_operations)
        .chain(&run.post_operations);
    if texts.clone().any(|t| masked_interpolation(t)) {
        return Err(unsupported(
            "an interpolation that is not self(), ref(), when(incremental(), ...) or incremental() ? a : b",
        ));
    }
    let mut unmodelled: Vec<String> = run.unread.clone();
    let mut pre = Vec::new();
    for block in &run.pre_operations {
        pre.extend(
            split_statements(block)
                .into_iter()
                .filter(|s| !neutral_statement(s)),
        );
    }
    let mut full_pre = Vec::new();
    for block in &model.pre_operations {
        for statement in split_statements(block) {
            if neutral_statement(&statement) {
                continue;
            }
            if variable_statement(&statement).is_none() {
                unmodelled.push("pre_operations that change data on full builds".into());
                break;
            }
            full_pre.push(statement);
        }
    }
    if model
        .post_operations
        .iter()
        .chain(&run.post_operations)
        .flat_map(|block| split_statements(block))
        .any(|s| !neutral_statement(&s) && variable_statement(&s).is_none())
    {
        unmodelled.push("post_operations that change data".into());
    }
    let mut seen = BTreeSet::new();
    unmodelled.retain(|u| seen.insert(u.clone()));
    let strip = |s: &str| s.trim().trim_end_matches(';').trim().to_string();
    let keyed = !run.merge_key.is_empty();
    Ok(IncrementalModel {
        target: key,
        full_sql: strip(&model.sql),
        incremental_sql: strip(&run.query),
        unique_key: run.merge_key.clone(),
        pre_operations: pre,
        ignore_columns: Vec::new(),
        update_partition_filter: run
            .update_partition_filter
            .as_deref()
            .filter(|_| keyed)
            .map(|f| f.trim().to_string())
            .unwrap_or_default(),
        unmodelled,
        full_pre_operations: full_pre,
    })
}

/// Check every incremental model of a pipeline under the three contracts.
///
/// Each model is read with [`incremental_model_from_pipeline`], so the scan analyses the same
/// full query, incremental query, operations, merge key and update partition filter Dataform
/// runs, from a SQLX project or a compiled graph alike. A model whose execution cannot be read
/// gets an `unsupported` verdict under every contract (rule `execution`), never a verdict about a
/// substitute model.
pub fn scan_pipeline(
    pipeline: &kumosql_pipeline::Pipeline,
    search: &SearchOptions,
) -> Vec<ScanRow> {
    scan_pipeline_with(pipeline, search, &BTreeMap::new())
}

/// [`scan_pipeline`] with the columns `(name, type)` of source tables, by lower-case name. A table
/// that is not listed has the columns its model reads, with types guessed from their names.
pub fn scan_pipeline_with(
    pipeline: &kumosql_pipeline::Pipeline,
    search: &SearchOptions,
    columns: &BTreeMap<String, Vec<(String, String)>>,
) -> Vec<ScanRow> {
    let mut rows = Vec::new();
    for (key, m) in &pipeline.models {
        if m.kind != kumosql_pipeline::ModelKind::Incremental {
            continue;
        }
        let verdicts = match incremental_model_from_pipeline(m) {
            Ok(mut model) => {
                let sources = stated_sources(&mut model, columns, &search.stated);
                CONTRACTS
                    .iter()
                    .map(|(name, kinds)| {
                        (
                            name.to_string(),
                            check_incremental(&model, &sources, kinds, search),
                        )
                    })
                    .collect()
            }
            Err(error) => CONTRACTS
                .iter()
                .map(|(name, _)| {
                    (
                        name.to_string(),
                        Verdict::new("unsupported", "execution", error.to_string()),
                    )
                })
                .collect(),
        };
        rows.push(ScanRow {
            model: key.clone(),
            verdicts,
        });
    }
    rows
}

/// The columns [`infer_sources`] should give the tables `model` reads, from the columns
/// `(name, type)` a schema has, by lower-case table name. A column whose type the simulation has no
/// values for (a record, an array) stays as the query suggests, and is left out when the query
/// does not read it.
pub fn known_source_columns(
    model: &IncrementalModel,
    columns: &BTreeMap<String, Vec<(String, String)>>,
) -> BTreeMap<String, Vec<(String, String)>> {
    if columns.is_empty() {
        return BTreeMap::new();
    }
    let simulated = |ty: &str| -> Option<&'static str> {
        let ty = ty.to_ascii_uppercase();
        Some(match ty.split('(').next().unwrap_or("").trim() {
            "INT64" | "INTEGER" | "INT" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => "INT64",
            "FLOAT64" | "FLOAT" => "FLOAT64",
            "NUMERIC" | "BIGNUMERIC" | "DECIMAL" | "BIGDECIMAL" => "NUMERIC",
            "STRING" => "STRING",
            "BOOL" | "BOOLEAN" => "BOOL",
            "DATE" => "DATE",
            "TIMESTAMP" => "TIMESTAMP",
            "DATETIME" => "DATETIME",
            _ => return None,
        })
    };
    infer_sources(model, &BTreeMap::new())
        .into_iter()
        .filter_map(|(name, guessed)| {
            let exact = columns.get(&name.to_lowercase());
            let known = exact.or_else(|| {
                let mut like = columns.iter().filter(|(table, _)| same_table(table, &name));
                like.next()
                    .filter(|_| like.next().is_none())
                    .map(|(_, c)| c)
            })?;
            let own: Vec<(String, String)> = known
                .iter()
                .filter_map(|(column, ty)| match simulated(ty) {
                    Some(ty) => Some((column.to_lowercase(), ty.to_string())),
                    None => guessed
                        .columns
                        .iter()
                        .find(|(read, _)| read.eq_ignore_ascii_case(column))
                        .cloned(),
                })
                .collect();
            (!own.is_empty()).then_some((name, own))
        })
        .collect()
}

/// The source tables of every incremental model of a project, as its query spells them.
pub fn source_names(pipeline: &kumosql_pipeline::Pipeline) -> BTreeSet<String> {
    pipeline
        .models
        .values()
        .filter_map(|model| incremental_model_from_pipeline(model).ok())
        .flat_map(|model| infer_sources(&model, &BTreeMap::new()).into_keys())
        .collect()
}

/// Counts of outcomes per contract.
pub fn summarise(rows: &[ScanRow]) -> BTreeMap<String, BTreeMap<String, usize>> {
    let mut out: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for row in rows {
        for (contract, verdict) in &row.verdicts {
            *out.entry(contract.clone())
                .or_default()
                .entry(verdict.outcome.clone())
                .or_default() += 1;
        }
    }
    out
}

/// A table name as SQL: bare when every part is a plain word, else quoted.
fn table_text(name: &str) -> String {
    let plain = !name.is_empty()
        && name.split('.').all(|p| {
            let mut chars = p.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    if plain {
        name.to_string()
    } else {
        format!("`{name}`")
    }
}
