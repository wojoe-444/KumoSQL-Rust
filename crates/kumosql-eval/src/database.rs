//! In-memory tables, the database a query reads, evaluation options and results.

use std::cmp::Ordering;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::{anal, unsup, EvalFailure};
use crate::value::{compare, group_key, value_matches_type, EvalType, Value};

/// A table: named, typed columns and rows of values (`Value::Null` for NULL).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Table {
    pub columns: Vec<(String, EvalType)>,
    pub rows: Vec<Vec<Value>>,
}

impl Table {
    pub fn new(columns: Vec<(String, EvalType)>, rows: Vec<Vec<Value>>) -> Table {
        Table { columns, rows }
    }

    /// A table whose columns are given as `(name, type text)` pairs (`("a", "INT64")`).
    pub fn with_types(
        columns: &[(&str, &str)],
        rows: Vec<Vec<Value>>,
    ) -> Result<Table, EvalFailure> {
        let mut cols = Vec::new();
        for (name, ty) in columns {
            let t = EvalType::parse(ty).ok_or_else(|| anal(format!("unknown type {ty}")))?;
            cols.push((name.to_string(), t));
        }
        Ok(Table::new(cols, rows))
    }

    /// Check that every row has one value per column and that each value fits its column's type.
    pub fn validate(&self) -> Result<(), EvalFailure> {
        for (i, row) in self.rows.iter().enumerate() {
            if row.len() != self.columns.len() {
                return Err(anal(format!(
                    "row {i} has {} values for {} columns",
                    row.len(),
                    self.columns.len()
                )));
            }
            for (v, (name, t)) in row.iter().zip(&self.columns) {
                if !value_matches_type(v, t) {
                    return Err(anal(format!(
                        "row {i}: value {v} does not fit column {name} of type {t}"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The tables a query reads, looked up case-insensitively by their full name (`project.dataset.table`) or, when
/// that is unambiguous, by a shorter or longer spelling of it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Database {
    tables: IndexMap<String, Table>,
    /// SQL table-valued functions (`CREATE TABLE FUNCTION`), by normalized name.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    table_functions: IndexMap<String, TableFunction>,
}

/// A SQL table-valued function: typed scalar parameters, an optional `RETURNS TABLE<...>`, and the body query
/// that reads the parameters by name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableFunction {
    pub params: Vec<(String, EvalType)>,
    pub returns: Option<Vec<(String, EvalType)>>,
    pub query: kumosql_sql::Query,
}

impl TableFunction {
    /// The function a `CREATE [TEMP] TABLE FUNCTION` statement defines, with its name. `ANY TYPE` and `TABLE`
    /// parameters are declined. SQLX wrappers and literal table references are accepted
    /// as in [`crate::evaluate`]. Tables are looked up when the function runs.
    pub fn from_sql(sql: &str) -> Result<(String, TableFunction), EvalFailure> {
        let statement = crate::sqlx::parse_statement(sql, "table function")?;
        let kumosql_sql::Statement::CreateTableFunction(def) = statement else {
            return Err(unsup("not a CREATE TABLE FUNCTION statement"));
        };
        let mut params = Vec::new();
        for p in &def.params {
            let ty = match &p.param_type {
                kumosql_sql::ParamType::Type(t) => EvalType::from_data_type(t)?,
                kumosql_sql::ParamType::AnyType => {
                    return Err(unsup("table function parameter of ANY TYPE"))
                }
                _ => return Err(unsup("table function parameter that is a table")),
            };
            params.push((p.name.value.clone(), ty));
        }
        let returns = match &def.returns {
            None => None,
            Some(fields) => {
                let mut out = Vec::new();
                for f in fields {
                    let Some(name) = &f.name else {
                        return Err(unsup("RETURNS TABLE column without a name"));
                    };
                    out.push((name.value.clone(), EvalType::from_data_type(&f.data_type)?));
                }
                Some(out)
            }
        };
        let name = def
            .name
            .0
            .iter()
            .map(|p| p.value.clone())
            .collect::<Vec<_>>()
            .join(".");
        Ok((
            name,
            TableFunction {
                params,
                returns,
                query: (*def.query).clone(),
            },
        ))
    }
}

impl Database {
    pub fn new() -> Database {
        Database::default()
    }

    pub fn with_tables<I, S>(tables: I) -> Database
    where
        I: IntoIterator<Item = (S, Table)>,
        S: AsRef<str>,
    {
        let mut db = Database::new();
        for (name, table) in tables {
            db.add(name.as_ref(), table);
        }
        db
    }

    pub fn add(&mut self, name: &str, table: Table) {
        self.tables.insert(normalize(name), table);
    }

    /// Register a table-valued function under `name`.
    pub fn add_table_function(&mut self, name: &str, function: TableFunction) {
        self.table_functions.insert(normalize(name), function);
    }

    /// Register a GoogleSQL or SQLX definition accepted by [`TableFunction::from_sql`].
    pub fn add_table_function_sql(&mut self, sql: &str) -> Result<(), EvalFailure> {
        let (name, function) = TableFunction::from_sql(sql)?;
        self.add_table_function(&name, function);
        Ok(())
    }

    /// The table-valued function a (possibly qualified) name calls, looked up as tables are.
    pub fn table_function(&self, name: &str) -> Result<Option<&TableFunction>, EvalFailure> {
        lookup_in(&self.table_functions, name, "table function")
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The table a (possibly qualified) name reads: the exact name first, then the one registered name that is a
    /// dotted suffix of it or of which it is a dotted suffix. Several candidates are declined.
    pub fn lookup(&self, name: &str) -> Result<Option<&Table>, EvalFailure> {
        lookup_in(&self.tables, name, "table")
    }

    pub fn table(&self, name: &str) -> Option<&Table> {
        self.lookup(name).ok().flatten()
    }
}

fn lookup_in<'a, T>(
    map: &'a IndexMap<String, T>,
    name: &str,
    what: &str,
) -> Result<Option<&'a T>, EvalFailure> {
    let key = normalize(name);
    if let Some(t) = map.get(&key) {
        return Ok(Some(t));
    }
    let suffix_of = |long: &str, short: &str| {
        long.len() > short.len()
            && long.ends_with(short)
            && long.as_bytes()[long.len() - short.len() - 1] == b'.'
    };
    let hits: Vec<&T> = map
        .iter()
        .filter(|(k, _)| suffix_of(k, &key) || suffix_of(&key, k))
        .map(|(_, t)| t)
        .collect();
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0])),
        _ => Err(unsup(format!("{what} name {name} matches several {what}s"))),
    }
}

fn normalize(name: &str) -> String {
    name.split('.')
        .map(|p| p.trim().trim_matches('`'))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(".")
        .to_lowercase()
}

/// Options of one evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalOptions {
    /// The session time zone (`UTC`, or a fixed offset such as `+05:30`).
    pub time_zone: String,
    /// Query parameters by name (without `@`): their type and value.
    pub params: IndexMap<String, (EvalType, Value)>,
    /// The instant `CURRENT_TIMESTAMP()` and friends read, in microseconds since the epoch (the clock if unset).
    pub now_micros: Option<i64>,
    /// Iteration limit of a recursive CTE (BigQuery: 500).
    pub max_recursion: usize,
}

impl Default for EvalOptions {
    fn default() -> Self {
        EvalOptions {
            time_zone: "UTC".into(),
            params: IndexMap::new(),
            now_micros: None,
            max_recursion: 500,
        }
    }
}

impl EvalOptions {
    pub fn with_param(mut self, name: &str, ty: EvalType, value: Value) -> Self {
        self.params
            .insert(name.trim_start_matches('@').to_lowercase(), (ty, value));
        self
    }

    pub fn with_time_zone(mut self, tz: &str) -> Self {
        self.time_zone = tz.to_string();
        self
    }
}

/// The rows a query returns and what can be relied on about them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalResult {
    /// Output columns: name (`None` for an anonymous column) and type.
    pub columns: Vec<(Option<String>, EvalType)>,
    pub rows: Vec<Vec<Value>>,
    /// The rows' order is part of the answer (an `ORDER BY` decides it).
    pub ordered: bool,
    /// No part of the result depends on a choice BigQuery leaves open (`ANY_VALUE`, `LIMIT` without a total order,
    /// the element order of `ARRAY_AGG` without `ORDER BY`...).
    pub deterministic: bool,
    /// Floating-point arithmetic whose last bits may differ between engines took part.
    pub inexact: bool,
    /// The query is a value table (`SELECT AS STRUCT` / `AS VALUE`).
    pub value_table: bool,
    /// Why the result is not deterministic (at most 8 reasons).
    pub reasons: Vec<String>,
}

impl EvalResult {
    pub fn column_names(&self) -> Vec<Option<&str>> {
        self.columns.iter().map(|(n, _)| n.as_deref()).collect()
    }

    pub fn types(&self) -> Vec<&EvalType> {
        self.columns.iter().map(|(_, t)| t).collect()
    }
}

/// Whether two results hold the same multiset of rows with the same column types (names and row order are not
/// compared). Values compare as GROUP BY does (NaN equals NaN); when either result is `inexact`, FLOAT64 values
/// may differ in their last bits (relative 1e-12).
pub fn results_bag_equal(a: &EvalResult, b: &EvalResult) -> bool {
    if a.columns.len() != b.columns.len() || a.rows.len() != b.rows.len() {
        return false;
    }
    if a.columns
        .iter()
        .zip(&b.columns)
        .any(|((_, x), (_, y))| x != y)
    {
        return false;
    }
    let approx = a.inexact || b.inexact;
    let mut ra: Vec<&Vec<Value>> = a.rows.iter().collect();
    let mut rb: Vec<&Vec<Value>> = b.rows.iter().collect();
    ra.sort_by(|x, y| row_order(x, y));
    rb.sort_by(|x, y| row_order(x, y));
    ra.iter().zip(&rb).all(|(x, y)| rows_equal(x, y, approx))
}

/// Like [`results_bag_equal`], and when both results are `ordered`, in the same order.
pub fn results_equal(a: &EvalResult, b: &EvalResult) -> bool {
    if !(a.ordered && b.ordered) {
        return results_bag_equal(a, b);
    }
    if a.columns.len() != b.columns.len() || a.rows.len() != b.rows.len() {
        return false;
    }
    if a.columns
        .iter()
        .zip(&b.columns)
        .any(|((_, x), (_, y))| x != y)
    {
        return false;
    }
    let approx = a.inexact || b.inexact;
    a.rows
        .iter()
        .zip(&b.rows)
        .all(|(x, y)| rows_equal(x, y, approx))
}

fn row_order(a: &[Value], b: &[Value]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let o = total_order(x, y);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

fn total_order(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                let o = total_order(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (Value::Struct(x), Value::Struct(y)) => {
            for ((_, p), (_, q)) in x.iter().zip(y) {
                let o = total_order(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (x, y) => compare(x, y).unwrap_or_else(|_| group_key(x).cmp(&group_key(y))),
    }
}

fn rows_equal(a: &[Value], b: &[Value], approx: bool) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| values_equal(x, y, approx))
}

fn values_equal(a: &Value, b: &Value, approx: bool) -> bool {
    match (a, b) {
        (Value::Float64(x), Value::Float64(y)) if approx => {
            if x.is_nan() || y.is_nan() {
                return x.is_nan() && y.is_nan();
            }
            if x == y {
                return true;
            }
            let scale = x.abs().max(y.abs());
            (x - y).abs() <= scale * 1e-12
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equal(p, q, approx))
        }
        (Value::Struct(x), Value::Struct(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((_, p), (_, q))| values_equal(p, q, approx))
        }
        (x, y) => group_key(x) == group_key(y),
    }
}
