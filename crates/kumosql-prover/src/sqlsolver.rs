//! The optional SQLSolver stage of `kumosql prove-sql-sqlsolver`.
//!
//! [SQLSolver](https://github.com/SJTU-IPADS/SQLSolver) (SIGMOD 2024, Apache-2.0) is a Java prover
//! that decides bag equivalence of SQL queries with linear integer arithmetic. It is an external
//! program: nothing in this crate links Java or downloads anything. [`prove_equivalent_sqlsolver`]
//! runs a standalone JAR that the user installed in a folder of their own, only when the SQLSolver
//! command asks for it, and every run is bounded by a timeout.
//!
//! It mirrors the Python reference (`kumo_sql_prover.sqlsolver_backend`, Kumo_SQL_Prover
//! `42b4cc40`), with these deliberate differences:
//!
//! * the translation to SQLSolver's Calcite SQL is a smaller, stricter port: a query that uses
//!   anything the port does not translate is refused (`cannot translate for SQLSolver: ...`)
//!   instead of being passed through, and `/` (BigQuery divides as floats, Calcite as integers),
//!   `LIMIT`, window functions, arrays, structs, subscripts, tuples, `SAFE_CAST`, dotted function
//!   names, set-operation modes and every non-deterministic call are refused, and so are
//!   `FLOAT64`, `NUMERIC` and `BIGNUMERIC` values, which linear integer arithmetic reads without
//!   fractions, rounding or NaN;
//! * the pure-Rust constraint prover stands in for the Python `algebraic` stage, and a pair that
//!   stage refutes is not sent to SQLSolver. The Python `z3` stage is the separate, opt-in
//!   [`crate::z3`] backend (an external `z3` executable, never required).
//!
//! The runtime is looked up in user space: `KUMOSQL_SQLSOLVER_HOME` (else
//! `%LOCALAPPDATA%\kumosql\sqlsolver` on Windows, `~/.local/share/kumosql/sqlsolver` elsewhere)
//! holding `sqlsolver.jar` and a `lib` folder with the Z3 native libraries, and Java from
//! `KUMOSQL_JAVA`, a `jre` folder inside that home, `JAVA_HOME` or `PATH`, in that order.
//!
//! SQLSolver answers `EQ` when it cannot read a query, so each query is also compared with an
//! always-empty wrapper of itself: a control that comes back `EQ` voids the proof. Only `EQ` on the
//! pair itself, with both controls not `EQ`, is a proof. `NEQ` carries no counterexample and is
//! reported as unknown.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use kumosql_sql::ast::*;
use kumosql_sql::printer::query_to_sql_compact;
use kumosql_sql::token::{tokenize, Punct, TokenKind};

use crate::schema::{ProverSchema, TableSchema};
use crate::smt::{SmtEquivalenceResult, SmtOptions, SmtStatus};

/// The file the runtime folder must hold.
pub const JAR_NAME: &str = "sqlsolver.jar";
/// SQLSolver's licence.
pub const SQLSOLVER_LICENSE: &str = "Apache-2.0";
/// The default bound on one SQLSolver run, in seconds.
pub const DEFAULT_TIMEOUT_S: f64 = 60.0;
/// The largest timeout accepted, in seconds.
pub const MAX_TIMEOUT_S: f64 = 3600.0;
/// What a SQLSolver proof rests on.
pub const SQLSOLVER_ASSUMPTIONS: [&str; 3] = [
    "proved by SQLSolver under bag semantics with the declared schema",
    "column types come from the schema; columns without a type are treated as INT",
    "runtime errors (division by zero, overflow, failed casts) are not modeled",
];

const LIMITED_WRAPPER_PREFIX: &str = "SELECT * FROM (";
const LIMITED_WRAPPER_SUFFIX: &str = ") AS kumosql_control WHERE 1 = 0";

/// The query cannot be expressed in the form SQLSolver accepts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TranslationError(pub String);

fn refuse<T>(message: impl Into<String>) -> Result<T, TranslationError> {
    Err(TranslationError(message.into()))
}

// ----------------------------------------------------------------------------- runtime

/// Where Java and SQLSolver live on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlSolverRuntime {
    pub java: PathBuf,
    pub jar: PathBuf,
    pub lib_dir: PathBuf,
}

impl SqlSolverRuntime {
    pub fn describe(&self) -> String {
        format!(
            "java={} jar={} lib={}",
            self.java.display(),
            self.jar.display(),
            self.lib_dir.display()
        )
    }
}

pub(crate) fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn user_home() -> PathBuf {
    env_nonempty(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .or_else(|| env_nonempty("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// `KUMOSQL_SQLSOLVER_HOME`, else the per-user data folder.
pub fn default_home() -> PathBuf {
    if let Some(over) = env_nonempty("KUMOSQL_SQLSOLVER_HOME") {
        return PathBuf::from(over);
    }
    if cfg!(windows) {
        let base = env_nonempty("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home().join("AppData").join("Local"));
        return base.join("kumosql").join("sqlsolver");
    }
    let base = env_nonempty("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join(".local").join("share"));
    base.join("kumosql").join("sqlsolver")
}

fn java_exe() -> &'static str {
    if cfg!(windows) {
        "java.exe"
    } else {
        "java"
    }
}

fn find_java(home: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(java) = env_nonempty("KUMOSQL_JAVA") {
        candidates.push(PathBuf::from(java));
    }
    candidates.push(home.join("jre").join("bin").join(java_exe()));
    if let Some(java_home) = env_nonempty("JAVA_HOME") {
        candidates.push(PathBuf::from(java_home).join("bin").join(java_exe()));
    }
    if let Some(found) = candidates.into_iter().find(|c| c.is_file()) {
        return Some(found);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(java_exe()))
        .find(|candidate| candidate.is_file())
}

/// The runtime under `home` (default: [`default_home`]), or a one-line reason it is unavailable.
pub fn locate_runtime(home: Option<&Path>) -> Result<SqlSolverRuntime, String> {
    let home = home.map(Path::to_path_buf).unwrap_or_else(default_home);
    let jar = home.join(JAR_NAME);
    if !jar.is_file() {
        return Err(format!(
            "{JAR_NAME} not found in {} (set KUMOSQL_SQLSOLVER_HOME)",
            home.display()
        ));
    }
    let lib_dir = home.join("lib");
    if !lib_dir.is_dir() {
        return Err(format!(
            "Z3 native libraries folder not found: {}",
            lib_dir.display()
        ));
    }
    let Some(java) = find_java(&home) else {
        return Err(
            "no Java found (set KUMOSQL_JAVA or put a JRE in the SQLSolver home's jre folder)"
                .to_string(),
        );
    };
    Ok(SqlSolverRuntime { java, jar, lib_dir })
}

// ----------------------------------------------------------------------------- schema

/// The declared tables for the SQLSolver stage: table name as written in the queries, then its
/// columns in order with an optional BigQuery type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqlSolverSchema {
    pub tables: IndexMap<String, Vec<(String, Option<String>)>>,
}

impl SqlSolverSchema {
    pub fn new() -> Self {
        SqlSolverSchema::default()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn add_table<N: AsRef<str>, T: AsRef<str>>(
        &mut self,
        table: &str,
        columns: impl IntoIterator<Item = (N, Option<T>)>,
    ) {
        self.tables.insert(
            table.to_string(),
            columns
                .into_iter()
                .map(|(n, t)| (n.as_ref().to_string(), t.map(|t| t.as_ref().to_string())))
                .collect(),
        );
    }

    /// Read the `--schema` JSON: `{"proj.ds.orders": [["id", "INT64"], "status"]}` (bare names or
    /// `[name, type]` pairs), `{"t": {"col": "TYPE"}}`, or either under a `"tables"` key (a table's
    /// `{"columns": [...], "types": {...}}` is read too).
    pub fn from_json(text: &str) -> Result<SqlSolverSchema, String> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
        let object = match value.get("tables").and_then(|t| t.as_object()) {
            Some(tables) => tables,
            None => value
                .as_object()
                .ok_or("must map table names to column lists")?,
        };
        let mut schema = SqlSolverSchema::new();
        for (table, columns) in object {
            schema
                .tables
                .insert(table.clone(), Self::columns_from_json(table, columns)?);
        }
        Ok(schema)
    }

    fn columns_from_json(
        table: &str,
        value: &serde_json::Value,
    ) -> Result<Vec<(String, Option<String>)>, String> {
        use serde_json::Value;
        let bad = || {
            format!("table {table:?}: columns must be names, [name, type] pairs or an object of column types")
        };
        match value {
            Value::Array(items) => items
                .iter()
                .map(|item| match item {
                    Value::String(name) => Ok((name.clone(), None)),
                    Value::Array(pair) if pair.len() == 2 => {
                        match (pair[0].as_str(), pair[1].as_str()) {
                            (Some(n), Some(t)) => Ok((n.to_string(), Some(t.to_string()))),
                            _ => Err(bad()),
                        }
                    }
                    _ => Err(bad()),
                })
                .collect(),
            Value::Object(map) if map.get("columns").is_some_and(Value::is_array) => {
                let types = map.get("types").and_then(Value::as_object);
                map["columns"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        let name = c.as_str().ok_or_else(bad)?;
                        let ty = types
                            .and_then(|t| {
                                t.iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                                    .map(|(_, v)| v)
                            })
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        Ok((name.to_string(), ty))
                    })
                    .collect()
            }
            Value::Object(map) => map
                .iter()
                .map(|(name, ty)| match ty {
                    Value::String(t) if !t.is_empty() => Ok((name.clone(), Some(t.clone()))),
                    Value::Null => Ok((name.clone(), None)),
                    _ => Err(bad()),
                })
                .collect(),
            _ => Err(bad()),
        }
    }

    /// Preserve declared column names and types. SQLSolver declares no keys or NOT NULL columns.
    pub fn to_prover_schema(&self) -> ProverSchema {
        let mut schema = ProverSchema::new();
        for (table, columns) in &self.tables {
            schema.add_table(
                table,
                TableSchema::new(columns.iter().map(|(n, _)| n)).with_types(
                    columns
                        .iter()
                        .filter_map(|(n, t)| t.as_ref().map(|ty| (n, ty))),
                ),
            );
        }
        schema
    }
}

/// `proj.ds.tbl` becomes `proj__ds__tbl` so Calcite sees one identifier.
pub fn flatten_table_name(name: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for c in name.trim_matches('`').chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            in_run = false;
            out.push(c.to_ascii_lowercase());
        } else if !in_run {
            in_run = true;
            out.push_str("__");
        }
    }
    out
}

fn plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn solver_type(type_name: &str) -> Option<&'static str> {
    let upper = type_name.to_ascii_uppercase();
    let base = upper.split(['<', '(']).next().unwrap_or("").trim();
    Some(match base {
        "INT64" | "INT" | "INTEGER" => "INT",
        "FLOAT64" | "FLOAT" => "DOUBLE",
        "NUMERIC" | "BIGNUMERIC" => "DECIMAL(38, 9)",
        "BOOL" | "BOOLEAN" => "BOOLEAN",
        "STRING" => "VARCHAR(1024)",
        "DATE" => "DATE",
        "DATETIME" | "TIMESTAMP" => "TIMESTAMP",
        "TIME" => "TIME",
        _ => return None,
    })
}

fn flat_tables(schema: &SqlSolverSchema) -> Result<IndexMap<String, &str>, TranslationError> {
    let mut flat: IndexMap<String, &str> = IndexMap::new();
    for table in schema.tables.keys() {
        let name = flatten_table_name(table);
        if !plain_identifier(&name) {
            return refuse(format!("table {table} has no plain SQL name"));
        }
        if let Some(other) = flat.insert(name.clone(), table) {
            return refuse(format!(
                "tables {other} and {table} would both be named {name} for SQLSolver"
            ));
        }
    }
    Ok(flat)
}

/// `CREATE TABLE` statements for SQLSolver's schema file.
pub fn schema_to_ddl(schema: &SqlSolverSchema) -> Result<String, TranslationError> {
    let flat = flat_tables(schema)?;
    let mut out = String::new();
    for (flat_name, table) in &flat {
        let mut seen = BTreeSet::new();
        let mut columns = Vec::new();
        for (name, type_name) in &schema.tables[*table] {
            let lower = name.to_ascii_lowercase();
            if !plain_identifier(&lower) {
                return refuse(format!("column {name} of {table} has no plain SQL name"));
            }
            if !seen.insert(lower.clone()) {
                return refuse(format!("column {name} is listed twice in {table}"));
            }
            let sql_type = match type_name {
                None => "INT",
                Some(t) => solver_type(t).ok_or_else(|| {
                    TranslationError(format!("column {name} has unsupported type {t}"))
                })?,
            };
            columns.push(format!("{lower} {sql_type}"));
        }
        if columns.is_empty() {
            return refuse(format!("table {table} lists no columns"));
        }
        out.push_str(&format!(
            "CREATE TABLE {flat_name} ({});\n",
            columns.join(", ")
        ));
    }
    Ok(out)
}

// ----------------------------------------------------------------------------- translation

/// What the port cannot express in SQLSolver's Calcite SQL.
#[derive(Default)]
struct Refusals(Vec<String>);

impl Refusals {
    fn add(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        if !self.0.contains(&reason) {
            self.0.push(reason);
        }
    }
}

impl Visitor for Refusals {
    fn visit_query(&mut self, query: &Query) {
        if query.is_pipe() {
            self.add("pipe syntax is not supported by SQLSolver");
        }
        if query.limit.is_some() {
            self.add("LIMIT/OFFSET is not translated for SQLSolver");
        }
        if query.with.as_ref().is_some_and(|w| w.recursive) {
            self.add("WITH RECURSIVE is not supported by SQLSolver");
        }
        if let SetExpr::SetOperation {
            mode,
            corresponding,
            ..
        } = &query.body
        {
            if mode.is_some() || corresponding.is_some() {
                self.add(
                    "set operations with a column matching mode are not supported by SQLSolver",
                );
            }
        }
    }

    fn visit_select(&mut self, select: &Select) {
        if select.select_as.is_some() {
            self.add("SELECT AS STRUCT/VALUE is not supported by SQLSolver");
        }
        if select.qualify.is_some() {
            self.add("QUALIFY is not supported by SQLSolver");
        }
        if !select.window.is_empty() {
            self.add("named windows are not supported by SQLSolver");
        }
        match &select.group_by {
            Some(GroupBy::All) => self.add("GROUP BY ALL is not supported by SQLSolver"),
            Some(GroupBy::Items(items))
                if items.iter().any(|i| !matches!(i, GroupByItem::Expr(_))) =>
            {
                self.add("ROLLUP, CUBE and GROUPING SETS are not supported by SQLSolver");
            }
            Some(GroupBy::Items(_)) | None => {}
        }
        for item in &select.projection {
            let options = match item {
                SelectItem::Expr { .. } => continue,
                SelectItem::Wildcard(o) => o,
                SelectItem::QualifiedWildcard { options, .. } => options,
            };
            if !options.except.is_empty() || !options.replace.is_empty() {
                self.add("SELECT * EXCEPT/REPLACE is not supported by SQLSolver");
            }
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        match factor {
            TableFactor::Table {
                system_time,
                sample,
                ..
            } => {
                if system_time.is_some() {
                    self.add("FOR SYSTEM_TIME AS OF is not supported by SQLSolver");
                }
                if sample.is_some() {
                    self.add("TableSample is not supported by SQLSolver");
                }
            }
            TableFactor::Derived { sample, .. } => {
                if sample.is_some() {
                    self.add("TableSample is not supported by SQLSolver");
                }
            }
            TableFactor::NestedJoin { .. } => {}
            TableFactor::Unnest { .. } => self.add("Unnest is not supported by SQLSolver"),
            TableFactor::Pivot { .. } | TableFactor::Unpivot { .. } => {
                self.add("Pivot is not supported by SQLSolver")
            }
            TableFactor::TableFunction { .. }
            | TableFactor::MatchRecognize { .. }
            | TableFactor::Align { .. } => {
                self.add("table functions are not supported by SQLSolver")
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Nested(_) => {}
            Expr::Literal(literal) => match literal {
                Literal::Null | Literal::Bool(_) | Literal::String(_) | Literal::Date(_) => {}
                Literal::Int(text) => {
                    if text.starts_with("0x") || text.starts_with("0X") {
                        self.add("hexadecimal literals are not translated for SQLSolver");
                    }
                }
                Literal::Float(_) => self.add(FRACTIONAL),
                Literal::Datetime(_) | Literal::Time(_) | Literal::Timestamp(_) => {}
                _ => self.add("this literal type is not translated for SQLSolver"),
            },
            Expr::BinaryOp { op, .. } => {
                if matches!(
                    op,
                    BinaryOperator::Divide
                        | BinaryOperator::BitOr
                        | BinaryOperator::BitXor
                        | BinaryOperator::BitAnd
                        | BinaryOperator::ShiftLeft
                        | BinaryOperator::ShiftRight
                ) {
                    self.add(format!(
                        "operator {} is not translated for SQLSolver (BigQuery `/` divides as floats, Calcite as integers)",
                        op.as_str()
                    ));
                }
            }
            Expr::UnaryOp { op, .. } => {
                if *op == UnaryOperator::BitNot {
                    self.add("operator ~ is not translated for SQLSolver");
                }
            }
            Expr::IsNull { .. }
            | Expr::IsBool { .. }
            | Expr::IsDistinctFrom { .. }
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::Case { .. }
            | Expr::Extract { .. }
            | Expr::Subquery(_)
            | Expr::Exists(_) => {}
            Expr::Cast {
                safe,
                format,
                time_zone,
                data_type,
                ..
            } => {
                if *safe {
                    self.add("SAFE_CAST is not supported by SQLSolver");
                }
                if format.is_some() || time_zone.is_some() {
                    self.add("CAST ... FORMAT is not supported by SQLSolver");
                }
                if fractional_type(data_type) {
                    self.add(FRACTIONAL);
                } else if cast_type(data_type).is_none() {
                    self.add("this CAST target type is not translated for SQLSolver");
                }
            }
            Expr::Function(function) => self.function(function),
            Expr::InUnnest { .. } | Expr::Array { .. } | Expr::ArraySubquery(_) => {
                self.add("Unnest/Array is not supported by SQLSolver")
            }
            Expr::Struct { .. } | Expr::Tuple(_) | Expr::FieldAccess { .. } => {
                self.add("Struct/tuple expressions are not translated for SQLSolver")
            }
            Expr::Subscript { .. } => self.add("subscripts are not supported by SQLSolver"),
            Expr::Parameter(_) => self.add("query parameters are not supported by SQLSolver"),
            Expr::LikeQuantified { .. }
            | Expr::ScalarWith { .. }
            | Expr::Lambda { .. }
            | Expr::NamedArg { .. }
            | Expr::Default => self.add("this expression is not translated for SQLSolver"),
        }
    }
}

impl Refusals {
    fn function(&mut self, f: &Function) {
        let name = f.upper_name();
        if FLOAT_FUNCTIONS.contains(&name.as_str()) || name.starts_with("ST_") {
            self.add(FRACTIONAL);
        }
        if f.over.is_some() {
            self.add("Window is not supported by SQLSolver");
        }
        if f.name.0.len() != 1 {
            self.add(format!(
                "function {} is not translated for SQLSolver",
                f.upper_name()
            ));
        }
        if f.no_parens {
            self.add(format!(
                "{} without parentheses is not translated for SQLSolver",
                f.upper_name()
            ));
        }
        if f.null_treatment.is_some()
            || f.having.is_some()
            || !f.order_by.is_empty()
            || f.limit.is_some()
        {
            self.add(format!(
                "{} with IGNORE NULLS/HAVING/ORDER BY/LIMIT is not supported by SQLSolver",
                f.upper_name()
            ));
        }
        if f.args
            .iter()
            .any(|a| matches!(a, FunctionArg::Table(_) | FunctionArg::Model(_)))
        {
            self.add("table and model arguments are not supported by SQLSolver");
        }
    }
}

/// Why a query that computes with FLOAT64, NUMERIC or BIGNUMERIC values is refused. SQLSolver
/// decides with linear integer arithmetic, which reads `n > 1 AND n < 2` as never TRUE and
/// `(f + 1) - 1` as `f`; Calcite also reads the FLOAT64 literal `0.1` as an exact DECIMAL. A column
/// of these types may still be carried by `*`, where only its identity matters.
const FRACTIONAL: &str = "FLOAT64, NUMERIC and BIGNUMERIC values are not translated for SQLSolver (it decides with linear integer arithmetic: no fractions, rounding or NaN)";

/// Built-in functions that return a FLOAT64 for INT64 arguments.
const FLOAT_FUNCTIONS: &[&str] = &[
    "AVG",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "CORR",
    "COVAR_POP",
    "COVAR_SAMP",
    "SQRT",
    "CBRT",
    "POW",
    "POWER",
    "EXP",
    "LN",
    "LOG",
    "LOG10",
    "IEEE_DIVIDE",
    "SAFE_DIVIDE",
    "CEIL",
    "CEILING",
    "FLOOR",
    "ROUND",
    "TRUNC",
    "SIN",
    "COS",
    "TAN",
    "COT",
    "SEC",
    "CSC",
    "ASIN",
    "ACOS",
    "ATAN",
    "ATAN2",
    "SINH",
    "COSH",
    "TANH",
    "COTH",
    "SECH",
    "CSCH",
    "ASINH",
    "ACOSH",
    "ATANH",
    "PARSE_NUMERIC",
    "PARSE_BIGNUMERIC",
];

fn fractional_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Float64 | DataType::Numeric(_) | DataType::BigNumeric(_)
    )
}

/// Whether a declared column type holds fractional values (see [`FRACTIONAL`]).
fn fractional_column(type_name: &str) -> bool {
    let upper = type_name.to_ascii_uppercase();
    let base = upper.split(['<', '(']).next().unwrap_or("").trim();
    matches!(
        base,
        "FLOAT64" | "FLOAT" | "DOUBLE" | "NUMERIC" | "BIGNUMERIC" | "DECIMAL" | "BIGDECIMAL"
    )
}

/// The Calcite spelling of a CAST target, for the scalar types SQLSolver reads.
fn cast_type(data_type: &DataType) -> Option<String> {
    Some(match data_type {
        DataType::Int64 => "INT".into(),
        DataType::Float64 => "DOUBLE".into(),
        DataType::Numeric(None) | DataType::BigNumeric(None) => "DECIMAL(38, 9)".into(),
        DataType::Numeric(Some((p, s))) | DataType::BigNumeric(Some((p, s))) => {
            format!("DECIMAL({p}, {})", s.unwrap_or(0))
        }
        DataType::Bool => "BOOLEAN".into(),
        DataType::String(_) => "VARCHAR".into(),
        DataType::Date => "DATE".into(),
        DataType::Datetime | DataType::Timestamp => "TIMESTAMP".into(),
        DataType::Time => "TIME".into(),
        _ => return None,
    })
}

/// Re-emit a BigQuery query as one line of Calcite-compatible SQL, or say why it cannot be.
pub fn translate_query(sql: &str, schema: &SqlSolverSchema) -> Result<String, TranslationError> {
    let input = crate::sqlx::Input::new(sql).map_err(TranslationError)?;
    let sql = input
        .concrete(|t| schema.tables.contains_key(t))
        .map_err(TranslationError)?;
    let mut query = kumosql_sql::parse_query(&sql).map_err(|e| TranslationError(e.to_string()))?;

    let mut refusals = Refusals::default();
    walk_query(&query, &mut refusals);
    let scan = crate::volatile::scan_query(&query);
    for call in scan
        .blocking()
        .into_iter()
        .chain(scan.stable.iter().map(|s| format!("volatile call {s}")))
        .chain(scan.routines.iter().map(|s| format!("call of routine {s}")))
    {
        refusals.add(format!("nondeterministic or unknown call: {call}"));
    }
    if let Some(first) = refusals.0.first() {
        return refuse(first.clone());
    }

    let known = flat_tables(schema)?;
    let mut missing: Vec<String> = Vec::new();
    let mut read: BTreeSet<String> = BTreeSet::new();
    query.visit_tables_mut(&mut |factor, cte_bound| {
        let TableFactor::Table { name, .. } = factor else {
            return;
        };
        if cte_bound && name.0.len() == 1 {
            return;
        }
        let original = name.dotted();
        let flat = flatten_table_name(&original);
        if known.get(&flat).is_some_and(|&table| table == original) {
            read.insert(original);
            *name = ObjectName::new([Ident::new(flat)]);
        } else {
            missing.push(original);
        }
    });
    if let Some(table) = missing.first() {
        return refuse(format!("table {table} is missing from the schema"));
    }
    // A name the query reads that is a fractional column of a table it reads. Matching by name
    // alone may refuse an unrelated alias of the same name, never accept a fractional read.
    let fractional: BTreeSet<String> = read
        .iter()
        .flat_map(|table| schema.tables[table.as_str()].iter())
        .filter(|(_, ty)| ty.as_deref().is_some_and(fractional_column))
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    let mut reads_fractional = false;
    query.walk_exprs(|e| {
        let parts: &[Ident] = match e {
            Expr::Identifier(id) => std::slice::from_ref(id),
            Expr::CompoundIdentifier(parts) => parts,
            _ => return,
        };
        if parts
            .iter()
            .any(|p| fractional.contains(&p.value.to_ascii_lowercase()))
        {
            reads_fractional = true;
        }
    });
    if reads_fractional {
        return refuse(FRACTIONAL);
    }

    walk_query_exprs_mut(&mut query, &mut |expr| {
        if let Expr::Cast { data_type, .. } = expr {
            if let Some(name) = cast_type(data_type) {
                *data_type = DataType::Other(name);
            }
        }
    });

    render_calcite(&query_to_sql_compact(&query))
}

/// The printed query as one line: unquoted lower-case names, plain string literals, `<>`.
fn render_calcite(printed: &str) -> Result<String, TranslationError> {
    let tokens = tokenize(printed).map_err(|e| TranslationError(e.to_string()))?;
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let text = match &token.kind {
            TokenKind::Word => token.text.to_ascii_lowercase(),
            TokenKind::QuotedIdentifier(name) => {
                let lower = name.to_ascii_lowercase();
                if !plain_identifier(&lower) {
                    return refuse(format!("name {name:?} is not a plain SQL identifier"));
                }
                lower
            }
            TokenKind::String { value, .. } => {
                if value.chars().any(|c| c.is_control()) {
                    return refuse("string literals with control characters are not translated");
                }
                format!("'{}'", value.replace('\'', "''"))
            }
            TokenKind::Bytes { .. } => return refuse("bytes literals are not translated"),
            TokenKind::Parameter(_) | TokenKind::SystemVariable(_) => {
                return refuse("query parameters are not supported by SQLSolver")
            }
            TokenKind::Punct(Punct::NotEq) => "<>".to_string(),
            TokenKind::Punct(
                Punct::Pipe
                | Punct::FatArrow
                | Punct::Arrow
                | Punct::DoubleColon
                | Punct::LBracket
                | Punct::RBracket
                | Punct::LBrace
                | Punct::RBrace
                | Punct::Question
                | Punct::Colon
                | Punct::Bang
                | Punct::Semicolon,
            ) => return refuse(format!("{:?} is not translated for SQLSolver", token.text)),
            _ => token.text.clone(),
        };
        out.push(text);
    }
    Ok(out.join(" "))
}

// ----------------------------------------------------------------------------- running

/// Runs translated pairs through SQLSolver: one verdict line (`EQ`, `NEQ`, `UNKNOWN`,
/// `TIMEOUT`) per pair, or why it could not.
pub trait SqlSolverRunner {
    fn run(
        &self,
        pairs: &[(String, String)],
        schema_ddl: &str,
        runtime: &SqlSolverRuntime,
        timeout: Duration,
    ) -> Result<Vec<String>, String>;
}

/// The real runner: one JVM per call, `java -jar sqlsolver.jar -sql1= -sql2= -schema= -output=`
/// in a private temporary folder, killed when `timeout` passes.
#[derive(Debug, Clone, Copy, Default)]
pub struct JavaRunner;

fn library_path_variable() -> &'static str {
    if cfg!(windows) {
        "PATH"
    } else if cfg!(target_os = "macos") {
        "DYLD_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    }
}

fn last_line_of(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

impl SqlSolverRunner for JavaRunner {
    fn run(
        &self,
        pairs: &[(String, String)],
        schema_ddl: &str,
        runtime: &SqlSolverRuntime,
        timeout: Duration,
    ) -> Result<Vec<String>, String> {
        let folder = tempfile::Builder::new()
            .prefix("kumosql-sqlsolver-")
            .tempdir()
            .map_err(|e| format!("could not create a temporary folder: {e}"))?;
        run_in_folder(folder.path(), pairs, schema_ddl, runtime, timeout)
    }
}

fn run_in_folder(
    folder: &Path,
    pairs: &[(String, String)],
    schema_ddl: &str,
    runtime: &SqlSolverRuntime,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let write = |name: &str, text: String| {
        std::fs::write(folder.join(name), text).map_err(|e| format!("could not write {name}: {e}"))
    };
    let lines = |pick: fn(&(String, String)) -> &String| {
        let mut text = pairs
            .iter()
            .map(|p| pick(p).as_str())
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text
    };
    write("left.sql", lines(|p| &p.0))?;
    write("right.sql", lines(|p| &p.1))?;
    write("schema.sql", schema_ddl.to_string())?;
    let out_path = folder.join("stdout.txt");
    let err_path = folder.join("stderr.txt");
    let open =
        |p: &Path| File::create(p).map_err(|e| format!("could not create {}: {e}", p.display()));
    let lib = runtime.lib_dir.to_string_lossy().into_owned();
    let variable = library_path_variable();
    let mut paths = vec![runtime.lib_dir.clone()];
    if let Some(existing) = std::env::var_os(variable) {
        paths.extend(std::env::split_paths(&existing));
    }
    let joined = std::env::join_paths(paths).map_err(|e| format!("bad library path: {e}"))?;
    let mut child = Command::new(&runtime.java)
        .arg(format!("-Djava.library.path={lib}"))
        .arg("-jar")
        .arg(&runtime.jar)
        .arg(format!("-sql1={}", folder.join("left.sql").display()))
        .arg(format!("-sql2={}", folder.join("right.sql").display()))
        .arg(format!("-schema={}", folder.join("schema.sql").display()))
        .arg(format!("-output={}", folder.join("result.txt").display()))
        .current_dir(folder)
        .env(variable, joined)
        .stdin(Stdio::null())
        .stdout(Stdio::from(open(&out_path)?))
        .stderr(Stdio::from(open(&err_path)?))
        .spawn()
        .map_err(|e| format!("could not start Java: {e}"))?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                // an earlier caller deadline also stops the JVM: its result would not be reported
                if started.elapsed() >= timeout || crate::deadline::expired() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(vec!["TIMEOUT".to_string(); pairs.len()]);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("could not wait for Java: {e}"));
            }
        }
    }

    let result_file = folder.join("result.txt");
    let Ok(text) = std::fs::read_to_string(&result_file) else {
        let tail = last_line_of(&err_path)
            .or_else(|| last_line_of(&out_path))
            .unwrap_or_else(|| "no output".to_string());
        return Err(format!("SQLSolver produced no result file ({tail})"));
    };
    let verdicts: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    if verdicts.len() != pairs.len() {
        return Err(format!(
            "SQLSolver returned {} results for {} pairs",
            verdicts.len(),
            pairs.len()
        ));
    }
    Ok(verdicts)
}

/// Ask SQLSolver whether two BigQuery queries return the same result bag.
///
/// Only `EQ` is a proof. `NEQ` carries no counterexample, so it is [`SmtStatus::Unknown`].
pub fn prove_equivalent_sqlsolver(
    left_sql: &str,
    right_sql: &str,
    schema: &SqlSolverSchema,
    runtime: Option<&SqlSolverRuntime>,
    timeout: Duration,
    runner: &dyn SqlSolverRunner,
) -> SmtEquivalenceResult {
    prove_equivalent_with_backend(
        left_sql,
        right_sql,
        Some(schema),
        Backend::Sqlsolver,
        timeout,
        runner,
        runtime,
    )
}

fn run_sqlsolver(
    left_sql: &str,
    right_sql: &str,
    schema: &SqlSolverSchema,
    runtime: Option<&SqlSolverRuntime>,
    timeout: Duration,
    runner: &dyn SqlSolverRunner,
) -> SmtEquivalenceResult {
    let located;
    let runtime = match runtime {
        Some(runtime) => runtime,
        None => match locate_runtime(None) {
            Ok(found) => {
                located = found;
                &located
            }
            Err(why) => {
                return SmtEquivalenceResult::unknown(format!("SQLSolver unavailable: {why}"))
            }
        },
    };
    let translated = translate_query(left_sql, schema).and_then(|left| {
        let right = translate_query(right_sql, schema)?;
        let ddl = schema_to_ddl(schema)?;
        Ok((left, right, ddl))
    });
    let (left, right, ddl) = match translated {
        Ok(t) => t,
        Err(e) => {
            return SmtEquivalenceResult::unknown(format!("cannot translate for SQLSolver: {e}"))
        }
    };
    let control = |sql: &str| format!("{LIMITED_WRAPPER_PREFIX}{sql}{LIMITED_WRAPPER_SUFFIX}");
    // SQLSolver answers EQ when both queries fail its semantic checks, so each query is also
    // compared with an always-empty wrapper of itself: a control that is EQ voids the proof.
    let pairs = vec![
        (left.clone(), right.clone()),
        (left.clone(), control(&left)),
        (right.clone(), control(&right)),
    ];
    let verdicts = match runner.run(&pairs, &ddl, runtime, timeout) {
        Ok(v) => v,
        Err(e) => return SmtEquivalenceResult::unknown(format!("SQLSolver failed: {e}")),
    };
    let [main, left_control, right_control] = match <[String; 3]>::try_from(verdicts) {
        Ok(v) => v,
        Err(v) => {
            return SmtEquivalenceResult::unknown(format!(
                "SQLSolver failed: SQLSolver returned {} results for 3 pairs",
                v.len()
            ))
        }
    };
    if left_control == "EQ" || right_control == "EQ" {
        return SmtEquivalenceResult::unknown(
            "SQLSolver did not accept one of the queries (check the schema column types)",
        );
    }
    if main == "EQ" {
        let mut result = SmtEquivalenceResult::unknown("SQLSolver proved the queries equivalent");
        result.status = SmtStatus::Proven;
        result.method = Some("sqlsolver".to_string());
        result.assumptions = SQLSOLVER_ASSUMPTIONS
            .iter()
            .map(|s| s.to_string())
            .collect();
        return result;
    }
    SmtEquivalenceResult::unknown(format!("SQLSolver result: {main}"))
}

// ----------------------------------------------------------------------------- backends

/// Which prover `prove_equivalent_with_backend` asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// The constraint prover first, SQLSolver only when that finds no proof and no refutation.
    Auto,
    /// The constraint prover alone (the Python `algebraic` stage).
    Algebraic,
    /// SQLSolver alone.
    Sqlsolver,
    /// The external `z3` executable alone (see [`crate::z3`]): the Python `z3` stage, with a bounded
    /// SMT-LIB encoding of a narrow query fragment. Never the constraint prover.
    Z3,
}

impl Backend {
    pub fn parse(name: &str) -> Option<Backend> {
        Some(match name {
            "auto" => Backend::Auto,
            "algebraic" => Backend::Algebraic,
            "sqlsolver" => Backend::Sqlsolver,
            "z3" => Backend::Z3,
            _ => return None,
        })
    }
}

/// Prove equivalence with the constraint prover, then SQLSolver when asked and installed.
///
/// `schema` is optional for the constraint prover and required by SQLSolver. A pair the constraint
/// prover refutes is not sent to SQLSolver. [`Backend::Z3`] bypasses both: it runs the external Z3
/// executable alone ([`crate::z3::prove_equivalent_z3`], `timeout` bounding the run) and reports
/// that Z3 is unavailable when there is none.
///
/// The whole attempt runs under a deadline `timeout` from now, inside any earlier caller deadline
/// ([`crate::deadline::scope`]). A result reached after either has passed is reported as
/// [`SmtStatus::Unknown`] with [`SmtEquivalenceResult::timed_out`] set, never as a proof, as
/// [`crate::smt::prove_equivalent_smt`] does.
pub fn prove_equivalent_with_backend(
    left_sql: &str,
    right_sql: &str,
    schema: Option<&SqlSolverSchema>,
    backend: Backend,
    timeout: Duration,
    runner: &dyn SqlSolverRunner,
    runtime: Option<&SqlSolverRuntime>,
) -> SmtEquivalenceResult {
    let opts = SmtOptions {
        timeout: Some(timeout),
        ..SmtOptions::default()
    };
    let _limit = crate::deadline::scope(opts.timeout);
    let result = if crate::deadline::expired() {
        SmtEquivalenceResult::unknown("")
    } else {
        backend_within(
            left_sql, right_sql, schema, backend, timeout, runner, runtime,
        )
    };
    crate::smt::settle_deadline(result, &opts)
}

/// [`prove_equivalent_with_backend`] before its deadline is settled. Only that function calls it.
fn backend_within(
    left_sql: &str,
    right_sql: &str,
    schema: Option<&SqlSolverSchema>,
    backend: Backend,
    timeout: Duration,
    runner: &dyn SqlSolverRunner,
    runtime: Option<&SqlSolverRuntime>,
) -> SmtEquivalenceResult {
    let schema = schema.filter(|s| !s.is_empty());
    if backend == Backend::Z3 {
        return crate::z3::prove_equivalent_z3(
            left_sql,
            right_sql,
            schema,
            timeout,
            &crate::z3::Z3Process,
            None,
        );
    }
    let (left, right) = match crate::sqlx::Input::pair(left_sql, right_sql) {
        Ok(pair) => pair,
        Err(reason) => return SmtEquivalenceResult::unknown(reason),
    };
    if left.dynamic && backend == Backend::Sqlsolver {
        return SmtEquivalenceResult::unknown(crate::sqlx::DYNAMIC);
    }
    let parse = |sql: &str, side: &str| {
        kumosql_sql::parse_query(sql).map_err(|e| format!("the {side} query does not parse: {e}"))
    };
    let (l, r) = match (parse(&left.sql, "left"), parse(&right.sql, "right")) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(e), _) | (_, Err(e)) => return SmtEquivalenceResult::unknown(e),
    };
    let prover_schema = schema.map(SqlSolverSchema::to_prover_schema);
    let bound = prover_schema.as_ref().and_then(|s| left.schema(s));
    let options = SmtOptions {
        schema: bound.as_ref().or(prover_schema.as_ref()),
        conditional: false,
        ..SmtOptions::default()
    };
    if left.dynamic {
        return crate::smt::dynamic_identity(&l, &r, &options);
    }
    let first = if backend == Backend::Sqlsolver {
        if let Some(result) = crate::smt::external_input_refusal(&l, &r, options.schema) {
            return result;
        }
        None
    } else {
        let (mut result, allow_fallback) = crate::smt::prove_queries_for_fallback(&l, &r, &options);
        left.restore_smt(&mut result);
        if backend != Backend::Auto || !allow_fallback {
            return result;
        }
        Some(result)
    };
    let second = match schema {
        None => SmtEquivalenceResult::unknown("SQLSolver needs a schema"),
        Some(schema) => run_sqlsolver(left_sql, right_sql, schema, runtime, timeout, runner),
    };
    match first {
        Some(mut first) if !second.proven() => {
            first.reason = format!("{}; SQLSolver: {}", first.reason, second.reason);
            first
        }
        _ => second,
    }
}

// ----------------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn orders() -> SqlSolverSchema {
        SqlSolverSchema::from_json(
            r#"{"proj.ds.orders": [["id", "INT64"], ["status", "STRING"], "qty"]}"#,
        )
        .unwrap()
    }

    #[test]
    fn table_names_flatten_to_one_identifier() {
        assert_eq!(flatten_table_name("proj.ds.Orders"), "proj__ds__orders");
        assert_eq!(flatten_table_name("`proj-1.ds.t`"), "proj__1__ds__t");
        assert_eq!(flatten_table_name("t"), "t");
    }

    #[test]
    fn ddl_maps_bigquery_types_and_defaults_untyped_columns_to_int() {
        let ddl = schema_to_ddl(&orders()).unwrap();
        assert_eq!(
            ddl,
            "CREATE TABLE proj__ds__orders (id INT, status VARCHAR(1024), qty INT);\n"
        );
        let bad = SqlSolverSchema::from_json(r#"{"t": [["a", "GEOGRAPHY"]]}"#).unwrap();
        assert!(schema_to_ddl(&bad)
            .unwrap_err()
            .0
            .contains("unsupported type GEOGRAPHY"));
        let clash = SqlSolverSchema::from_json(r#"{"a.b": ["x"], "a__b": ["x"]}"#).unwrap();
        assert!(schema_to_ddl(&clash).is_err());
    }

    #[test]
    fn schema_json_accepts_pairs_type_objects_and_the_tables_wrapper() {
        let a = SqlSolverSchema::from_json(r#"{"t": {"id": "INT64", "s": "STRING"}}"#).unwrap();
        assert_eq!(
            a.tables["t"][1],
            ("s".to_string(), Some("STRING".to_string()))
        );
        let b = SqlSolverSchema::from_json(
            r#"{"tables": {"t": {"columns": ["id"], "types": {"ID": "INT64"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            b.tables["t"],
            vec![("id".to_string(), Some("INT64".to_string()))]
        );
        assert!(SqlSolverSchema::from_json("[1]").is_err());
        assert!(SqlSolverSchema::from_json(r#"{"t": 3}"#).is_err());
    }

    #[test]
    fn translation_flattens_tables_lowercases_names_and_maps_casts() {
        let sql = r"SELECT o.ID, CAST(o.qty AS STRING) AS Q FROM `proj.ds.orders` AS o WHERE o.status != 'a\'b' AND o.id IN (1, 2)";
        let out = translate_query(sql, &orders()).unwrap();
        assert!(!out.contains('`'), "{out}");
        assert!(out.contains("proj__ds__orders as o"), "{out}");
        assert!(out.contains("cast ( o . qty as varchar )"), "{out}");
        assert!(out.contains("<> 'a''b'"), "{out}");
        assert!(out.contains("select o . id"), "{out}");
        // one line
        assert!(!out.contains('\n'));
    }

    #[test]
    fn fractional_values_are_refused() {
        // Linear integer arithmetic reads `x > 1 AND x < 2` as never TRUE and `(x + 1) - 1` as
        // `x`, which a FLOAT64 or NUMERIC 1.5 or 1e-20 refutes; Calcite reads `0.1` as exact.
        let schema = SqlSolverSchema::from_json(
            r#"{"t": [["id", "INT64"], ["f", "FLOAT64"], ["n", "NUMERIC"], ["b", "BIGNUMERIC(40, 2)"]],
                "u": [["id", "INT64"]]}"#,
        )
        .unwrap();
        for sql in [
            "SELECT id FROM t WHERE f > 1 AND f < 2",
            "SELECT t.n AS v FROM t",
            "SELECT id FROM t WHERE b > 0",
            "SELECT (f + 1) - 1 AS v FROM t",
            "SELECT id FROM u WHERE 0.1 + 0.2 = 0.3",
            "SELECT id FROM u WHERE id > 1.5",
            "SELECT CAST(id AS FLOAT64) AS v FROM u",
            "SELECT CAST(id AS NUMERIC) AS v FROM u",
            "SELECT AVG(id) AS v FROM u",
            "SELECT ROUND(id) AS v FROM u",
            "SELECT SAFE_DIVIDE(id, 2) AS v FROM u",
            "SELECT u.id FROM u JOIN t ON u.id = t.id WHERE t.f IS NULL",
        ] {
            let err = translate_query(sql, &schema).unwrap_err().0;
            assert!(
                err.contains("FLOAT64, NUMERIC and BIGNUMERIC"),
                "{sql}: {err}"
            );
        }
        // integer reads, and a fractional column only carried by `*`, still translate
        for sql in [
            "SELECT id FROM t WHERE id > 1 AND id < 2",
            "SELECT * FROM t",
            "SELECT id, CAST(id AS STRING) AS s FROM u",
        ] {
            assert!(translate_query(sql, &schema).is_ok(), "{sql}");
        }
    }

    #[test]
    fn ctes_are_not_looked_up_in_the_schema() {
        let out = translate_query(
            "WITH c AS (SELECT id FROM proj.ds.orders) SELECT id FROM c",
            &orders(),
        )
        .unwrap();
        assert!(out.contains("from c"), "{out}");
        assert!(out.contains("proj__ds__orders"), "{out}");
    }

    #[test]
    fn unsupported_queries_are_refused_not_passed_through() {
        let schema = orders();
        for (sql, why) in [
            ("SELECT id FROM proj.ds.orders LIMIT 1", "LIMIT"),
            ("SELECT id / 2 FROM proj.ds.orders", "operator /"),
            (
                "SELECT ROW_NUMBER() OVER (ORDER BY id) FROM proj.ds.orders",
                "Window",
            ),
            ("SELECT x FROM proj.ds.orders, UNNEST([1]) AS x", "Unnest"),
            ("SELECT RAND() FROM proj.ds.orders", "volatile call"),
            ("SELECT CURRENT_DATE() FROM proj.ds.orders", "volatile call"),
            (
                "SELECT SAFE_CAST(id AS INT64) FROM proj.ds.orders",
                "SAFE_CAST",
            ),
            ("SELECT * EXCEPT (id) FROM proj.ds.orders", "EXCEPT/REPLACE"),
            ("SELECT id FROM proj.ds.orders QUALIFY id > 1", "QUALIFY"),
            (
                "SELECT id FROM proj.ds.other",
                "table proj.ds.other is missing from the schema",
            ),
            (
                "SELECT id FROM proj__ds__orders",
                "table proj__ds__orders is missing from the schema",
            ),
            ("SELECT id FROM proj.ds.orders; SELECT 1", "parse error"),
            ("SELECT @p FROM proj.ds.orders", "parameters"),
            ("SELECT [1] FROM proj.ds.orders", "Unnest/Array"),
            (
                "SELECT SAFE.SUBSTR(status, 1) FROM proj.ds.orders",
                "SAFE.SUBSTR",
            ),
            ("SELECT id FROM proj.ds.orders |> WHERE id > 1", "pipe"),
        ] {
            let err = translate_query(sql, &schema).unwrap_err().0;
            assert!(err.contains(why), "{sql}: {err}");
        }
    }

    /// The pairs and schema file one run was given.
    type Seen = (Vec<(String, String)>, String);

    struct Stub {
        verdicts: Vec<&'static str>,
        seen: RefCell<Vec<Seen>>,
    }

    impl Stub {
        fn new(verdicts: &[&'static str]) -> Stub {
            Stub {
                verdicts: verdicts.to_vec(),
                seen: RefCell::new(Vec::new()),
            }
        }
    }

    impl SqlSolverRunner for Stub {
        fn run(
            &self,
            pairs: &[(String, String)],
            ddl: &str,
            _runtime: &SqlSolverRuntime,
            _timeout: Duration,
        ) -> Result<Vec<String>, String> {
            self.seen
                .borrow_mut()
                .push((pairs.to_vec(), ddl.to_string()));
            Ok(self.verdicts.iter().map(|v| v.to_string()).collect())
        }
    }

    fn runtime() -> SqlSolverRuntime {
        SqlSolverRuntime {
            java: PathBuf::from("java"),
            jar: PathBuf::from(JAR_NAME),
            lib_dir: PathBuf::from("lib"),
        }
    }

    fn prove(stub: &Stub, left: &str, right: &str) -> SmtEquivalenceResult {
        prove_equivalent_sqlsolver(
            left,
            right,
            &orders(),
            Some(&runtime()),
            Duration::from_secs(5),
            stub,
        )
    }

    const L: &str = "SELECT id FROM proj.ds.orders WHERE id > 1 AND qty > 2";
    const R: &str = "SELECT id FROM proj.ds.orders WHERE qty > 2 AND id > 1";

    #[test]
    fn a_proof_needs_eq_on_the_pair_and_neq_on_both_controls() {
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove(&stub, L, R);
        assert_eq!(result.status, SmtStatus::Proven);
        assert_eq!(result.assumptions.len(), 3);
        assert_eq!(result.method.as_deref(), Some("sqlsolver"));
        // the pair and the two always-empty controls went through one run
        let seen = stub.seen.borrow();
        assert_eq!(seen.len(), 1);
        let (pairs, ddl) = &seen[0];
        assert_eq!(pairs.len(), 3);
        assert!(
            pairs[1].1.starts_with("SELECT * FROM (select id from"),
            "{}",
            pairs[1].1
        );
        assert!(pairs[1].1.ends_with(") AS kumosql_control WHERE 1 = 0"));
        assert_eq!(pairs[1].0, pairs[0].0);
        assert_eq!(pairs[2].0, pairs[0].1);
        assert!(ddl.starts_with("CREATE TABLE proj__ds__orders"));
    }

    #[test]
    fn a_control_that_is_eq_voids_the_proof() {
        for verdicts in [["EQ", "EQ", "NEQ"], ["EQ", "NEQ", "EQ"], ["EQ", "EQ", "EQ"]] {
            let result = prove(&Stub::new(&verdicts), L, R);
            assert_eq!(result.status, SmtStatus::Unknown, "{verdicts:?}");
            assert!(result.reason.contains("did not accept one of the queries"));
        }
    }

    #[test]
    fn a_fractional_pair_never_reaches_sqlsolver() {
        // Read with integer arithmetic, `f > 1 AND f < 2` holds for no row, so SQLSolver would
        // answer EQ against `WHERE FALSE` (the stub answers as it would). A FLOAT64 1.5 refutes it.
        let schema =
            SqlSolverSchema::from_json(r#"{"t": [["id", "INT64"], ["f", "FLOAT64"]]}"#).unwrap();
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove_equivalent_sqlsolver(
            "SELECT id FROM t WHERE f > 1 AND f < 2",
            "SELECT id FROM t WHERE FALSE",
            &schema,
            Some(&runtime()),
            Duration::from_secs(5),
            &stub,
        );
        assert_eq!(result.status, SmtStatus::Unknown);
        assert!(
            result.reason.contains("FLOAT64, NUMERIC and BIGNUMERIC"),
            "{}",
            result.reason
        );
        assert!(stub.seen.borrow().is_empty());
        // the same pair over an INT64 column is still sent
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove_equivalent_sqlsolver(
            "SELECT id FROM t WHERE id > 1 AND id < 2",
            "SELECT id FROM t WHERE FALSE",
            &schema,
            Some(&runtime()),
            Duration::from_secs(5),
            &stub,
        );
        assert_eq!(result.status, SmtStatus::Proven);
        assert_eq!(stub.seen.borrow().len(), 1);
    }

    /// Answers like [`Stub`] after `delay`.
    struct Slow(Stub, Duration);

    impl SqlSolverRunner for Slow {
        fn run(
            &self,
            pairs: &[(String, String)],
            ddl: &str,
            runtime: &SqlSolverRuntime,
            timeout: Duration,
        ) -> Result<Vec<String>, String> {
            std::thread::sleep(self.1);
            self.0.run(pairs, ddl, runtime, timeout)
        }
    }

    #[test]
    fn an_eq_after_the_time_limit_or_a_caller_deadline_is_not_a_proof() {
        // a runner that answers EQ after the per-attempt timeout
        let slow = Slow(Stub::new(&["EQ", "NEQ", "NEQ"]), Duration::from_millis(200));
        let result = prove_equivalent_with_backend(
            L,
            R,
            Some(&orders()),
            Backend::Sqlsolver,
            Duration::from_millis(50),
            &slow,
            Some(&runtime()),
        );
        assert_eq!(result.status, SmtStatus::Unknown, "{result:?}");
        assert!(result.timed_out);
        assert!(crate::deadline::is_timeout_reason(&result.reason));
        assert!(result.assumptions.is_empty() && result.method.is_none());
        // an instant EQ under a caller deadline that has passed
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let outer = crate::deadline::scope(Some(Duration::ZERO));
        let result = prove(&stub, L, R);
        drop(outer);
        assert_eq!(result.status, SmtStatus::Unknown, "{result:?}");
        assert!(result.timed_out);
        assert!(stub.seen.borrow().is_empty());
        // and in time it is
        assert!(prove(&stub, L, R).proven());
    }

    #[test]
    fn neq_unknown_and_timeout_are_not_proofs() {
        for verdict in ["NEQ", "UNKNOWN", "TIMEOUT"] {
            let result = prove(&Stub::new(&[verdict, "NEQ", "NEQ"]), L, R);
            assert_eq!(result.status, SmtStatus::Unknown);
            assert_eq!(result.reason, format!("SQLSolver result: {verdict}"));
            assert!(result.counterexample.is_none());
        }
    }

    #[test]
    fn untranslatable_queries_never_reach_the_runner() {
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove(&stub, "SELECT id / 2 FROM proj.ds.orders", R);
        assert_eq!(result.status, SmtStatus::Unknown);
        assert!(
            result
                .reason
                .starts_with("cannot translate for SQLSolver: "),
            "{}",
            result.reason
        );
        assert!(stub.seen.borrow().is_empty());
    }

    #[test]
    fn a_wrong_number_of_verdicts_is_a_failure() {
        let result = prove(&Stub::new(&["EQ"]), L, R);
        assert_eq!(result.status, SmtStatus::Unknown);
        assert!(
            result.reason.starts_with("SQLSolver failed:"),
            "{}",
            result.reason
        );
    }

    #[test]
    fn input_guards_precede_sqlsolver_even_with_passing_controls() {
        let schema = SqlSolverSchema::from_json(r#"{"t": [["a", "FLOAT64"]]}"#).unwrap();
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let timeout = Duration::from_secs(5);
        let left = "SELECT a AS x FROM t";
        for right in [
            "SELECT t.missing AS x FROM t",
            "SELECT SUM(a) AS x FROM t",
            "SELECT a AS x FROM t UNION SELECT a AS x FROM t",
            "SELECT a AS x FROM t LIMIT 1",
        ] {
            let direct =
                prove_equivalent_sqlsolver(left, right, &schema, Some(&runtime()), timeout, &stub);
            let auto = prove_equivalent_with_backend(
                left,
                right,
                Some(&schema),
                Backend::Auto,
                timeout,
                &stub,
                Some(&runtime()),
            );
            assert_eq!(direct.status, SmtStatus::Unknown, "{right}");
            assert_eq!(auto.status, SmtStatus::Unknown, "{right}");
            assert_eq!(auto.reason, direct.reason);
            assert!(stub.seen.borrow().is_empty(), "{right}");
        }
    }

    #[test]
    fn auto_asks_sqlsolver_only_when_the_constraint_prover_has_no_answer() {
        let timeout = Duration::from_secs(5);
        let schema = orders();
        // proven by the constraint prover: SQLSolver is not asked
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove_equivalent_with_backend(
            L,
            R,
            Some(&schema),
            Backend::Auto,
            timeout,
            &stub,
            Some(&runtime()),
        );
        assert!(result.proven());
        assert!(stub.seen.borrow().is_empty(), "{:?}", result.reason);

        // refuted: SQLSolver is not asked either, and cannot overturn it
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove_equivalent_with_backend(
            "SELECT id FROM proj.ds.orders",
            "SELECT id, qty FROM proj.ds.orders",
            Some(&schema),
            Backend::Auto,
            timeout,
            &stub,
            Some(&runtime()),
        );
        assert_eq!(result.status, SmtStatus::NotEquivalent);
        assert!(stub.seen.borrow().is_empty());

        // sqlsolver alone never runs the constraint prover
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove_equivalent_with_backend(
            L,
            R,
            Some(&schema),
            Backend::Sqlsolver,
            timeout,
            &stub,
            Some(&runtime()),
        );
        assert!(result.proven());
        assert_eq!(result.method.as_deref(), Some("sqlsolver"));
        assert_eq!(stub.seen.borrow().len(), 1);
    }

    #[test]
    fn sqlsolver_needs_a_schema_and_the_other_backends_do_not() {
        let stub = Stub::new(&[]);
        let timeout = Duration::from_secs(5);
        let result = prove_equivalent_with_backend(
            L,
            R,
            None,
            Backend::Sqlsolver,
            timeout,
            &stub,
            Some(&runtime()),
        );
        assert_eq!(result.reason, "SQLSolver needs a schema");
        for backend in [Backend::Algebraic, Backend::Auto] {
            let result = prove_equivalent_with_backend(
                "SELECT a FROM t WHERE a > 1 AND b > 2",
                "SELECT a FROM t WHERE b > 2 AND a > 1",
                None,
                backend,
                timeout,
                &stub,
                Some(&runtime()),
            );
            assert!(result.proven(), "{backend:?}: {}", result.reason);
        }
        assert!(stub.seen.borrow().is_empty());
    }

    #[test]
    fn an_unproven_auto_run_reports_both_stages() {
        let stub = Stub::new(&["UNKNOWN", "NEQ", "NEQ"]);
        // a pair the constraint prover cannot decide but SQLSolver is asked about
        let result = prove_equivalent_with_backend(
            "SELECT id FROM proj.ds.orders WHERE qty * 2 > 6",
            "SELECT id FROM proj.ds.orders WHERE qty > 3",
            Some(&orders()),
            Backend::Auto,
            Duration::from_secs(5),
            &stub,
            Some(&runtime()),
        );
        assert_eq!(result.status, SmtStatus::Unknown);
        assert_eq!(stub.seen.borrow().len(), 1);
        assert!(
            result
                .reason
                .ends_with("; SQLSolver: SQLSolver result: UNKNOWN"),
            "{}",
            result.reason
        );
        // and SQLSolver's EQ is the proof, with the controls checked
        let stub = Stub::new(&["EQ", "NEQ", "NEQ"]);
        let result = prove_equivalent_with_backend(
            "SELECT id FROM proj.ds.orders WHERE qty * 2 > 6",
            "SELECT id FROM proj.ds.orders WHERE qty > 3",
            Some(&orders()),
            Backend::Auto,
            Duration::from_secs(5),
            &stub,
            Some(&runtime()),
        );
        assert!(result.proven());
        assert_eq!(result.method.as_deref(), Some("sqlsolver"));
    }

    #[test]
    fn backend_names_parse() {
        assert_eq!(Backend::parse("auto"), Some(Backend::Auto));
        assert_eq!(Backend::parse("z3"), Some(Backend::Z3));
        assert_eq!(Backend::parse("nope"), None);
    }

    #[test]
    fn a_missing_runtime_says_why() {
        let dir = std::env::temp_dir().join("kumosql-sqlsolver-no-such-home");
        let why = locate_runtime(Some(&dir)).unwrap_err();
        assert!(why.starts_with("sqlsolver.jar not found in "), "{why}");
        assert!(why.ends_with("(set KUMOSQL_SQLSOLVER_HOME)"));
    }
}
