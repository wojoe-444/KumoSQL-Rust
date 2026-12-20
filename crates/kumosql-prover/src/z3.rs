//! The optional Z3 stage of `kumosql prove-sql-sqlsolver --backend z3`.
//!
//! Python's `--backend z3` runs `kumo_sql_prover.smt_equivalence` through the `z3-solver` library.
//! Here Z3 is an *external program*: [`prove_equivalent_z3`] writes an SMT-LIB 2 script, runs the
//! user's own `z3` executable on it (`KUMOSQL_Z3`, else `z3` on `PATH`) with no shell, a wall-clock
//! limit and a memory limit, and reads back the verdicts. Nothing in this crate links Z3, starts
//! Python or downloads anything, and default builds and the default `auto` backend never touch it.
//!
//! # What is reported
//!
//! * `Z3 unavailable: ...` (not proven, no method) when there is no usable executable. The native
//!   constraint prover is *not* substituted: an explicit `z3` selection never reports a result
//!   Z3 did not produce.
//! * [`SmtStatus::Proven`] with `method = "z3"` requires `unsat` on every difference check, `sat`
//!   on the row domain and `unsat` on a control contradiction.
//! * [`SmtStatus::Unknown`] for everything else: a query outside the encoded fragment (the reason
//!   says what), a `sat`/`unknown` answer, a timeout (`timed_out`), a Z3 error. A `sat` answer
//!   carries Z3's model in the diagnostics, but the result stays unknown: the model is not
//!   replayed on the queries, so it is a lead and not a counterexample.
//!
//! # The encoded fragment
//!
//! Each query must be a single `SELECT` (no `WITH`, `DISTINCT`, `GROUP BY`, aggregate, window,
//! subquery, set operation, `ORDER BY` or `LIMIT`) over base tables joined by `,`, `CROSS JOIN` or
//! `INNER JOIN ... ON`. Such a query returns, for every combination of one row per table
//! occurrence, either nothing or one output row, so two queries over the same tables in the same
//! order return the same bag whenever, for *every* row combination, they keep it alike and
//! compute the same output row. That is one first-order check on one row combination, which is what is sent to Z3.
//!
//! Expressions are columns, `INT64`/`BOOL`/`STRING` literals, `+ - *` and unary `-` on `INT64`,
//! comparisons, `AND OR NOT`, `IS [NOT] NULL`, `IS [NOT] TRUE/FALSE/UNKNOWN`, `IS [NOT] DISTINCT
//! FROM`, `IN (list)`, `BETWEEN`, `CASE`, `IF`, `IFNULL`, `COALESCE` and `NULLIF`. Everything else
//! (casts, `/`, `LIKE`, any other function, floats, dates, subqueries, ...) is refused, never
//! guessed.
//!
//! * **NULL.** Every value is a pair (is-null, value) and `AND`/`OR`/`NOT`/comparisons follow
//!   three-valued logic; a row is kept only when its filter is TRUE; two output values are the same
//!   when both are NULL or both are non-NULL and equal.
//! * **Types.** A column's type comes from the schema (`INT64`, `BOOL`, `STRING`). A column of
//!   another declared type, or with no declared type, is an *opaque* value of its own sort: it may
//!   be selected, and tested with `IS [NOT] NULL`, and nothing else (no arithmetic, comparison or
//!   ordering), because its semantics (FLOAT64 NaN, NUMERIC scale, dates) are not encoded. Mixed
//!   operand types, and output columns whose types differ, are refused.
//! * **Overflow.** `INT64` columns are bounded to the INT64 range and `+ - *` and unary `-` are
//!   computed exactly with an overflow flag, because BigQuery *errors* on overflow. A proof needs
//!   the two queries to overflow on exactly the same rows (checked), and the values to agree on
//!   every other row (checked). Projection errors are checked on rows the filter keeps. To avoid
//!   depending on conditional evaluation or join evaluation order, arithmetic in conditions or
//!   multi-table queries must be proven unable to overflow where evaluation is uncertain.
//! * **Timeouts.** Z3 gets the remaining time as its own soft limit, and the process is killed when
//!   the limit passes. Either way the answer is unknown with `timed_out`, never a proof.
//!
//! Assumptions a proof carries are listed with it (see [`Z3_ASSUMPTION_ERRORS`] and friends).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use kumosql_sql::ast::*;

use crate::smt::{SmtEquivalenceResult, SmtStatus};
use crate::sqlsolver::{env_nonempty, SqlSolverSchema};

/// The environment variable that names the Z3 executable.
pub const Z3_ENV: &str = "KUMOSQL_Z3";
/// What `method` says for a Z3 proof.
pub const Z3_METHOD: &str = "z3";

/// Listed when the queries do `INT64` arithmetic.
pub const Z3_ASSUMPTION_ERRORS: &str = "INT64 + - * and unary - were checked for the same overflow behavior in filters and retained projections under row-wise evaluation";
/// Listed when a string literal or column was encoded.
pub const Z3_ASSUMPTION_STRINGS: &str = "STRING values are compared by code point (BigQuery compares UTF-8 bytes, which orders alike; no column carries a COLLATE) and are limited to U+0000..U+2FFFF, Z3's string alphabet";
/// Listed when no schema was given.
pub const Z3_ASSUMPTION_NO_SCHEMA: &str = "no schema was given: columns are assumed to exist in their tables and, having no declared type, are only compared as opaque values";
/// Listed always.
pub const Z3_ASSUMPTION_BAG: &str = "bag semantics: the queries return the same rows with the same multiplicity because every row combination of the FROM tables is kept alike and produces the same output row";

const INT_MIN: i128 = i64::MIN as i128;
const INT_MAX: i128 = i64::MAX as i128;
/// Z3's string alphabet ends at this code point.
const MAX_CHAR: u32 = 0x2FFFF;
/// The most Z3 output kept.
const MAX_OUTPUT: usize = 4 << 20;
/// The most SMT-LIB text sent.
const MAX_SCRIPT: usize = 8 << 20;
const MAX_MODEL_DIAGNOSTIC: usize = 2000;
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

// ----------------------------------------------------------------------------- the runtime

/// The `z3` executable, or a one-line reason there is none.
pub fn locate_z3() -> Result<PathBuf, String> {
    locate_z3_in(env_nonempty(Z3_ENV), std::env::var_os("PATH"))
}

/// [`locate_z3`] with the environment passed in: the value of `KUMOSQL_Z3` and of `PATH`.
pub fn locate_z3_in(
    named: Option<String>,
    path: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
    if let Some(path) = named {
        let path = PathBuf::from(path);
        return if path.is_file() {
            z3_absolute(&path)
        } else {
            Err(format!(
                "{Z3_ENV} names {} which is not a file",
                path.display()
            ))
        };
    }
    let exe = if cfg!(windows) { "z3.exe" } else { "z3" };
    if let Some(path) = path {
        if let Some(found) = std::env::split_paths(&path)
            .map(|dir| dir.join(exe))
            .find(|candidate| candidate.is_file())
        {
            return z3_absolute(&found);
        }
    }
    Err(format!(
        "no z3 executable found (set {Z3_ENV} to its path or put z3 on PATH; get Z3 from https://github.com/Z3Prover/z3/releases)"
    ))
}

fn z3_absolute(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|e| format!("could not resolve {}: {e}", path.display()))
}

/// What one Z3 run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Z3Output {
    /// Z3 exited by itself; its standard output.
    Completed(String),
    /// The wall-clock limit passed and Z3 was killed.
    TimedOut,
}

/// Starts Z3. Tests stand in for it.
pub trait Z3Runner {
    /// The Z3 version banner, or `None` when the probe times out.
    fn version(&self, exe: &Path, timeout: Duration) -> Result<Option<String>, String>;
    /// Run `script` (SMT-LIB 2) and return Z3's standard output.
    fn run(&self, exe: &Path, script: &str, timeout: Duration) -> Result<Z3Output, String>;
}

/// The real thing: a bounded child process, no shell.
#[derive(Debug, Clone, Copy, Default)]
pub struct Z3Process;

fn capture_output(reader: impl Read + Send + 'static) -> Receiver<Result<Vec<u8>, String>> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = match reader.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes) {
            Ok(_) if bytes.len() <= MAX_OUTPUT => Ok(bytes),
            Ok(_) => Err("Z3 exceeded the output limit".to_string()),
            Err(e) => Err(format!("could not read Z3 output: {e}")),
        };
        let _ = send.send(result);
    });
    receive
}

/// Run `command` with null stdin, capture its output and kill it when `timeout` passes.
/// `Ok(None)` is a timeout.
fn run_bounded(
    command: &mut Command,
    timeout: Duration,
) -> Result<Option<(bool, String, String)>, String> {
    if timeout.is_zero() || crate::deadline::expired() {
        return Ok(None);
    }
    let start = Instant::now();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        format!(
            "could not start {}: {e}",
            command.get_program().to_string_lossy()
        )
    })?;
    let out = capture_output(child.stdout.take().expect("piped stdout"));
    let err = capture_output(child.stderr.take().expect("piped stderr"));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= timeout || crate::deadline::expired() => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(None);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("could not wait for z3: {e}"));
            }
        }
    };
    let text = |pipe: Receiver<Result<Vec<u8>, String>>| loop {
        if crate::deadline::expired() {
            return Ok(None);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        let slice = remaining.min(Duration::from_millis(20));
        match pipe.recv_timeout(slice) {
            Ok(bytes) => {
                return bytes.map(|bytes| Some(String::from_utf8_lossy(&bytes).into_owned()))
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err("Z3 output capture stopped".to_string())
            }
        }
    };
    let (Some(stdout), Some(stderr)) = (text(out)?, text(err)?) else {
        return Ok(None);
    };
    if start.elapsed() >= timeout || crate::deadline::expired() {
        return Ok(None);
    }
    Ok(Some((status.success(), stdout, stderr)))
}

impl Z3Runner for Z3Process {
    fn version(&self, exe: &Path, timeout: Duration) -> Result<Option<String>, String> {
        let mut command = Command::new(exe);
        command.arg("--version");
        let Some((success, stdout, stderr)) =
            run_bounded(&mut command, timeout.min(VERSION_TIMEOUT))?
        else {
            return Ok(None);
        };
        let banner = stdout.lines().next().unwrap_or("").trim().to_string();
        if !success || !banner.starts_with("Z3 version") {
            let seen = if banner.is_empty() {
                stderr
                    .lines()
                    .next()
                    .unwrap_or("no output")
                    .trim()
                    .to_string()
            } else {
                banner
            };
            return Err(format!(
                "{} is not Z3 (--version printed: {seen})",
                exe.display()
            ));
        }
        Ok(Some(banner))
    }

    fn run(&self, exe: &Path, script: &str, timeout: Duration) -> Result<Z3Output, String> {
        if script.len() > MAX_SCRIPT {
            return Err("the SMT-LIB script is too large".to_string());
        }
        if timeout.is_zero() || crate::deadline::expired() {
            return Ok(Z3Output::TimedOut);
        }
        let dir = tempfile::Builder::new()
            .prefix("kumosql-z3-")
            .tempdir()
            .map_err(|e| format!("could not create a temporary folder: {e}"))?;
        let file = dir.path().join("check.smt2");
        std::fs::write(&file, script).map_err(|e| format!("could not write the script: {e}"))?;
        let millis = timeout.as_millis().clamp(1, u32::MAX as u128);
        let mut command = Command::new(exe);
        command
            .arg("-smt2")
            .arg(format!("-t:{millis}"))
            .arg("-memory:2048")
            .arg(&file)
            .current_dir(dir.path());
        match run_bounded(&mut command, timeout)? {
            None => Ok(Z3Output::TimedOut),
            Some((true, stdout, _)) => Ok(Z3Output::Completed(stdout)),
            Some((false, stdout, stderr)) => {
                let detail = stderr
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .or_else(|| stdout.lines().find(|line| line.starts_with("(error")));
                match detail {
                    Some(line) => Err(format!(
                        "Z3 exited unsuccessfully: {}",
                        line.chars().take(240).collect::<String>()
                    )),
                    None => Err("Z3 exited unsuccessfully".to_string()),
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------- encoding

type R<T> = Result<T, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ty {
    Int,
    Bool,
    Str,
    /// The type of a bare `NULL`.
    Null,
    /// A value only selected and tested for NULL; the label names its sort.
    Opaque(String),
}

impl Ty {
    fn describe(&self) -> String {
        match self {
            Ty::Int => "INT64".into(),
            Ty::Bool => "BOOL".into(),
            Ty::Str => "STRING".into(),
            Ty::Null => "NULL".into(),
            Ty::Opaque(label) => label.clone(),
        }
    }
}

/// A SQL value: names of SMT terms for its NULL flag and its value.
#[derive(Debug, Clone)]
struct Val {
    ty: Ty,
    null: String,
    val: String,
}

#[derive(Debug)]
struct Source {
    alias: String,
    table: String,
    columns: Option<Vec<(String, Ty)>>,
}

#[derive(Debug, Default)]
struct Side {
    keep: String,
    outs: Vec<Val>,
    names: Vec<String>,
    tables: Vec<String>,
    strict: Vec<String>,
    lazy: Vec<String>,
}

fn smt_int(n: i128) -> String {
    if n < 0 {
        format!("(- {})", -n)
    } else {
        n.to_string()
    }
}

/// An SMT-LIB 2.6 string literal: quotes doubled, everything but printable ASCII as `\u{..}`.
fn smt_string(text: &str) -> R<String> {
    let mut out = String::from("\"");
    for c in text.chars() {
        let code = c as u32;
        if code > MAX_CHAR {
            return Err(format!(
                "the string literal holds U+{code:X}, past Z3's string alphabet (U+2FFFF)"
            ));
        }
        match c {
            '"' => out.push_str("\"\""),
            '\\' => out.push_str("\\u{5c}"),
            ' '..='~' => out.push(c),
            _ => out.push_str(&format!("\\u{{{code:x}}}")),
        }
    }
    out.push('"');
    Ok(out)
}

fn column_type(type_name: Option<&str>, table: &str, column: &str) -> Ty {
    let Some(name) = type_name else {
        return Ty::Opaque(format!(
            "untyped column {table}.{column} (no declared type)"
        ));
    };
    let upper = name.to_ascii_uppercase();
    let base = upper.split(['<', '(']).next().unwrap_or("").trim();
    match base {
        "INT64" | "INT" | "INTEGER" | "SMALLINT" | "BIGINT" | "TINYINT" | "BYTEINT" => Ty::Int,
        "BOOL" | "BOOLEAN" => Ty::Bool,
        "STRING" => Ty::Str,
        other => Ty::Opaque(format!("{other} column")),
    }
}

struct Encoder<'a> {
    schema: Option<&'a SqlSolverSchema>,
    decls: Vec<String>,
    counter: usize,
    sorts: BTreeMap<String, String>,
    rows: BTreeMap<(usize, String), Val>,
    domain: Vec<String>,
    used_arith: bool,
    used_strings: bool,
    sources: Vec<Source>,
    strict: Vec<String>,
    lazy: Vec<String>,
    lazy_depth: usize,
    base_lazy: usize,
}

impl<'a> Encoder<'a> {
    fn new(schema: Option<&'a SqlSolverSchema>) -> Self {
        Encoder {
            schema,
            decls: Vec::new(),
            counter: 0,
            sorts: BTreeMap::new(),
            rows: BTreeMap::new(),
            domain: Vec::new(),
            used_arith: false,
            used_strings: false,
            sources: Vec::new(),
            strict: Vec::new(),
            lazy: Vec::new(),
            lazy_depth: 0,
            base_lazy: 0,
        }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}{}", self.counter)
    }

    fn sort_of(&mut self, ty: &Ty) -> String {
        match ty {
            Ty::Int | Ty::Null => "Int".into(),
            Ty::Bool => "Bool".into(),
            Ty::Str => "String".into(),
            Ty::Opaque(label) => {
                if let Some(sort) = self.sorts.get(label) {
                    return sort.clone();
                }
                let sort = format!("S{}", self.sorts.len() + 1);
                self.sorts.insert(label.clone(), sort.clone());
                sort
            }
        }
    }

    fn define(&mut self, sort: &str, term: String) -> String {
        let name = self.fresh("t");
        self.decls
            .push(format!("(define-fun {name} () {sort} {term})"));
        name
    }

    fn make(&mut self, ty: Ty, null: String, val: String) -> Val {
        let sort = self.sort_of(&ty);
        let null = self.define("Bool", null);
        let val = self.define(&sort, val);
        Val { ty, null, val }
    }

    fn is_true(v: &Val) -> String {
        format!("(and (not {}) {})", v.null, v.val)
    }

    fn is_false(v: &Val) -> String {
        format!("(and (not {}) (not {}))", v.null, v.val)
    }

    // ---- values

    fn coerce(&mut self, v: Val, target: &Ty, what: &str) -> R<Val> {
        if v.ty == *target {
            return Ok(v);
        }
        if v.ty == Ty::Null {
            let default = match target {
                Ty::Int => "0",
                Ty::Bool => "false",
                Ty::Str => "\"\"",
                _ => {
                    return Err(format!(
                        "{what}: a NULL cannot be given the type {}",
                        target.describe()
                    ))
                }
            };
            return Ok(Val {
                ty: target.clone(),
                null: "true".into(),
                val: default.into(),
            });
        }
        Err(format!(
            "{what}: expected {} but found {}",
            target.describe(),
            v.ty.describe()
        ))
    }

    fn unify(&mut self, a: Val, b: Val, what: &str) -> R<(Val, Val)> {
        match (&a.ty, &b.ty) {
            (Ty::Null, Ty::Null) => Ok((a, b)),
            (Ty::Null, _) => {
                let target = b.ty.clone();
                Ok((self.coerce(a, &target, what)?, b))
            }
            (_, Ty::Null) => {
                let target = a.ty.clone();
                let b = self.coerce(b, &target, what)?;
                Ok((a, b))
            }
            (x, y) if x == y => Ok((a, b)),
            (x, y) => Err(format!(
                "{what}: operand types {} and {} differ (no implicit conversion is encoded)",
                x.describe(),
                y.describe()
            )),
        }
    }

    fn int_operand(&mut self, e: &Expr, what: &str) -> R<Val> {
        let v = self.expr(e)?;
        self.coerce(v, &Ty::Int, what)
    }

    fn bool_operand(&mut self, e: &Expr, what: &str) -> R<Val> {
        let v = self.expr(e)?;
        self.coerce(v, &Ty::Bool, what)
    }

    fn lazily<T>(&mut self, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        self.lazy_depth += 1;
        let out = f(self);
        self.lazy_depth -= 1;
        out
    }

    // ---- columns

    fn column(&mut self, qualifier: Option<&str>, name: &str) -> R<Val> {
        let col = name.to_lowercase();
        let index = match qualifier {
            Some(q) => {
                let q = q.to_lowercase();
                let found: Vec<usize> = self
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.alias == q)
                    .map(|(i, _)| i)
                    .collect();
                match found.as_slice() {
                    [i] => *i,
                    [] => {
                        return Err(format!(
                            "{q}.{col}: {q} is not a table or alias of the FROM clause (struct fields are not encoded)"
                        ))
                    }
                    _ => return Err(format!("the table alias {q} is ambiguous")),
                }
            }
            None => {
                let found: Vec<usize> = self
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| match &s.columns {
                        Some(columns) => columns.iter().any(|(n, _)| *n == col),
                        None => self.sources.len() == 1,
                    })
                    .map(|(i, _)| i)
                    .collect();
                match found.as_slice() {
                    [i] => *i,
                    [] if self.schema.is_none() && self.sources.len() > 1 => {
                        return Err(format!(
                            "column {col} is not qualified and there is no schema to say which table it belongs to"
                        ))
                    }
                    [] => return Err(format!("column {col} is not in the schema of the FROM tables")),
                    _ => return Err(format!("column {col} is ambiguous between the FROM tables")),
                }
            }
        };
        let ty = {
            let source = &self.sources[index];
            let ty = match &source.columns {
                Some(columns) => match columns.iter().find(|(n, _)| *n == col) {
                    Some((_, ty)) => ty.clone(),
                    None => {
                        return Err(format!(
                            "column {col} is not in the schema of table {}",
                            source.table
                        ))
                    }
                },
                None => Ty::Opaque(format!(
                    "untyped column {}.{col} (no declared type)",
                    source.table
                )),
            };
            ty
        };
        if ty == Ty::Str {
            self.used_strings = true;
        }
        if let Some(existing) = self.rows.get(&(index, col.clone())) {
            return Ok(existing.clone());
        }
        let sort = self.sort_of(&ty);
        let null = self.fresh("cn");
        let val = self.fresh("cv");
        self.decls.push(format!("(declare-const {null} Bool)"));
        self.decls.push(format!("(declare-const {val} {sort})"));
        if ty == Ty::Int {
            self.domain.push(format!(
                "(and (>= {val} {}) (<= {val} {}))",
                smt_int(INT_MIN),
                smt_int(INT_MAX)
            ));
        }
        let v = Val { ty, null, val };
        self.rows.insert((index, col), v.clone());
        Ok(v)
    }

    // ---- operators

    fn not3(&mut self, a: &Val) -> Val {
        self.make(Ty::Bool, a.null.clone(), format!("(not {})", a.val))
    }

    fn and3(&mut self, a: &Val, b: &Val) -> Val {
        let val = format!("(and {} {})", Self::is_true(a), Self::is_true(b));
        let val = self.define("Bool", val);
        let null = format!(
            "(and (not {val}) (not {}) (not {}))",
            Self::is_false(a),
            Self::is_false(b)
        );
        let null = self.define("Bool", null);
        Val {
            ty: Ty::Bool,
            null,
            val,
        }
    }

    fn or3(&mut self, a: &Val, b: &Val) -> Val {
        let val = format!("(or {} {})", Self::is_true(a), Self::is_true(b));
        let val = self.define("Bool", val);
        let null = format!(
            "(and (not {val}) (not (and {} {})))",
            Self::is_false(a),
            Self::is_false(b)
        );
        let null = self.define("Bool", null);
        Val {
            ty: Ty::Bool,
            null,
            val,
        }
    }

    fn overflow(&mut self, null: &str, val: &str) {
        let flag = format!(
            "(and (not {null}) (or (< {val} {}) (> {val} {})))",
            smt_int(INT_MIN),
            smt_int(INT_MAX)
        );
        let flag = self.define("Bool", flag);
        self.used_arith = true;
        if self.lazy_depth + self.base_lazy > 0 {
            self.lazy.push(flag);
        } else {
            self.strict.push(flag);
        }
    }

    fn arith(&mut self, symbol: &str, a: Val, b: Val) -> Val {
        let v = self.make(
            Ty::Int,
            format!("(or {} {})", a.null, b.null),
            format!("({symbol} {} {})", a.val, b.val),
        );
        self.overflow(&v.null.clone(), &v.val.clone());
        v
    }

    fn compare(&mut self, op: BinaryOperator, a: Val, b: Val) -> R<Val> {
        let (a, b) = self.unify(a, b, &format!("operator {}", op.as_str()))?;
        let ty = a.ty.clone();
        let ordered = !matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq);
        let term = match (&ty, op) {
            (Ty::Null, _) => {
                return Ok(Val {
                    ty: Ty::Bool,
                    null: "true".into(),
                    val: "false".into(),
                })
            }
            (Ty::Opaque(label), _) => {
                return Err(format!(
                    "operator {} on a {label}: only selecting it and IS [NOT] NULL are encoded (declare it INT64, BOOL or STRING in the schema)",
                    op.as_str()
                ))
            }
            (Ty::Bool, _) if ordered => {
                return Err(format!("operator {} on BOOL values is not encoded", op.as_str()))
            }
            (_, BinaryOperator::Eq) => format!("(= {} {})", a.val, b.val),
            (_, BinaryOperator::NotEq) => format!("(not (= {} {}))", a.val, b.val),
            (Ty::Int, BinaryOperator::Lt) => format!("(< {} {})", a.val, b.val),
            (Ty::Int, BinaryOperator::LtEq) => format!("(<= {} {})", a.val, b.val),
            (Ty::Int, BinaryOperator::Gt) => format!("(> {} {})", a.val, b.val),
            (Ty::Int, BinaryOperator::GtEq) => format!("(>= {} {})", a.val, b.val),
            (Ty::Str, BinaryOperator::Lt) => format!("(str.< {} {})", a.val, b.val),
            (Ty::Str, BinaryOperator::LtEq) => format!("(str.<= {} {})", a.val, b.val),
            (Ty::Str, BinaryOperator::Gt) => format!("(str.< {} {})", b.val, a.val),
            (Ty::Str, BinaryOperator::GtEq) => format!("(str.<= {} {})", b.val, a.val),
            _ => return Err(format!("operator {} is not encoded", op.as_str())),
        };
        Ok(self.make(Ty::Bool, format!("(or {} {})", a.null, b.null), term))
    }

    fn ite(&mut self, cond: &Val, then: &Val, other: &Val) -> Val {
        let test = Self::is_true(cond);
        self.make(
            then.ty.clone(),
            format!("(ite {test} {} {})", then.null, other.null),
            format!("(ite {test} {} {})", then.val, other.val),
        )
    }

    // ---- expressions

    fn literal(&mut self, literal: &Literal, negate: bool) -> R<Val> {
        match literal {
            Literal::Null if !negate => Ok(Val {
                ty: Ty::Null,
                null: "true".into(),
                val: "0".into(),
            }),
            Literal::Bool(b) if !negate => Ok(Val {
                ty: Ty::Bool,
                null: "false".into(),
                val: b.to_string(),
            }),
            Literal::Int(text) => {
                let (digits, radix) =
                    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                        Some(hex) => (hex, 16),
                        None => (text.as_str(), 10),
                    };
                let magnitude = i128::from_str_radix(digits, radix)
                    .map_err(|_| format!("the integer literal {text} is out of range"))?;
                let n = if negate { -magnitude } else { magnitude };
                if !(INT_MIN..=INT_MAX).contains(&n) {
                    return Err(format!("the integer literal {text} is outside INT64"));
                }
                Ok(Val {
                    ty: Ty::Int,
                    null: "false".into(),
                    val: smt_int(n),
                })
            }
            Literal::String(s) if !negate => {
                self.used_strings = true;
                Ok(Val {
                    ty: Ty::Str,
                    null: "false".into(),
                    val: smt_string(&s.value)?,
                })
            }
            Literal::Float(_) | Literal::Numeric(_) | Literal::BigNumeric(_) => Err(
                "FLOAT64 and NUMERIC literals are not encoded (rounding and scale are not modeled)"
                    .into(),
            ),
            _ => Err("this literal is not encoded".into()),
        }
    }

    fn expr(&mut self, e: &Expr) -> R<Val> {
        match e {
            Expr::Nested(inner) => self.expr(inner),
            Expr::Identifier(id) => self.column(None, &id.value),
            Expr::CompoundIdentifier(parts) => match parts.as_slice() {
                [q, c] => self.column(Some(&q.value), &c.value),
                _ => Err("only table.column references are encoded".into()),
            },
            Expr::Literal(l) => self.literal(l, false),
            Expr::UnaryOp { op, expr } => match op {
                UnaryOperator::Not => {
                    let v = self.bool_operand(expr, "NOT")?;
                    Ok(self.not3(&v))
                }
                UnaryOperator::Plus => self.int_operand(expr, "unary +"),
                UnaryOperator::Minus => {
                    // BigQuery reads `-` and an integer literal as one literal only when the
                    // literal is not parenthesized: `-(9223372036854775808)` is an error.
                    if let Expr::Literal(l @ Literal::Int(_)) = expr.as_ref() {
                        return self.literal(l, true);
                    }
                    let v = self.int_operand(expr, "unary -")?;
                    let neg = self.make(Ty::Int, v.null.clone(), format!("(- {})", v.val));
                    self.overflow(&neg.null.clone(), &neg.val.clone());
                    Ok(neg)
                }
                UnaryOperator::BitNot => Err("operator ~ is not encoded".into()),
            },
            Expr::BinaryOp { left, op, right } => match op {
                BinaryOperator::And | BinaryOperator::Or => {
                    let l = self.lazily(|s| s.bool_operand(left, op.as_str()))?;
                    let r = self.lazily(|s| s.bool_operand(right, op.as_str()))?;
                    Ok(if *op == BinaryOperator::And {
                        self.and3(&l, &r)
                    } else {
                        self.or3(&l, &r)
                    })
                }
                BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply => {
                    let a = self.int_operand(left, op.as_str())?;
                    let b = self.int_operand(right, op.as_str())?;
                    Ok(self.arith(op.as_str(), a, b))
                }
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq => {
                    let a = self.expr(left)?;
                    let b = self.expr(right)?;
                    self.compare(*op, a, b)
                }
                BinaryOperator::Divide => Err(
                    "operator / is not encoded (BigQuery divides as FLOAT64 and errors on zero)"
                        .into(),
                ),
                other => Err(format!("operator {} is not encoded", other.as_str())),
            },
            Expr::IsNull { expr, negated } => {
                let v = self.expr(expr)?;
                let val = if *negated {
                    format!("(not {})", v.null)
                } else {
                    v.null.clone()
                };
                Ok(self.make(Ty::Bool, "false".into(), val))
            }
            Expr::IsBool {
                expr,
                value,
                negated,
            } => {
                let v = self.bool_operand(expr, "IS TRUE/FALSE/UNKNOWN")?;
                let test = match value {
                    Some(true) => Self::is_true(&v),
                    Some(false) => Self::is_false(&v),
                    None => v.null.clone(),
                };
                let val = if *negated {
                    format!("(not {test})")
                } else {
                    test
                };
                Ok(self.make(Ty::Bool, "false".into(), val))
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let a = self.expr(left)?;
                let b = self.expr(right)?;
                let (a, b) = self.unify(a, b, "IS DISTINCT FROM")?;
                if let Ty::Opaque(label) = &a.ty {
                    return Err(format!("IS DISTINCT FROM on a {label} is not encoded"));
                }
                let same = format!(
                    "(or (and {an} {bn}) (and (not {an}) (not {bn}) (= {av} {bv})))",
                    an = a.null,
                    bn = b.null,
                    av = a.val,
                    bv = b.val
                );
                let val = if *negated {
                    same
                } else {
                    format!("(not {same})")
                };
                Ok(self.make(Ty::Bool, "false".into(), val))
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                if list.is_empty() {
                    return Err("an empty IN list is not encoded".into());
                }
                let x = self.expr(expr)?;
                let mut acc: Option<Val> = None;
                for item in list {
                    let v = self.lazily(|s| s.expr(item))?;
                    let eq = self.compare(BinaryOperator::Eq, x.clone(), v)?;
                    acc = Some(match acc {
                        None => eq,
                        Some(prev) => self.or3(&prev, &eq),
                    });
                }
                let acc = acc.expect("the list is not empty");
                Ok(if *negated { self.not3(&acc) } else { acc })
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let x = self.expr(expr)?;
                let lo = self.lazily(|s| s.expr(low))?;
                let hi = self.lazily(|s| s.expr(high))?;
                let ge = self.compare(BinaryOperator::GtEq, x.clone(), lo)?;
                let le = self.compare(BinaryOperator::LtEq, x, hi)?;
                let both = self.and3(&ge, &le);
                Ok(if *negated { self.not3(&both) } else { both })
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                let operand = match operand {
                    Some(o) => Some(self.expr(o)?),
                    None => None,
                };
                self.lazily(|s| s.case(operand, branches, else_result.as_deref()))
            }
            Expr::Function(f) => self.function(f),
            Expr::Cast { .. } => {
                Err("CAST is not encoded (type conversions are not modeled)".into())
            }
            Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => {
                Err("subqueries are not encoded".into())
            }
            Expr::Like { .. } | Expr::LikeQuantified { .. } => Err("LIKE is not encoded".into()),
            Expr::Parameter(_) => Err("query parameters are not encoded".into()),
            _ => Err("this expression is not encoded".into()),
        }
    }

    fn case(
        &mut self,
        operand: Option<Val>,
        branches: &[CaseWhen],
        else_result: Option<&Expr>,
    ) -> R<Val> {
        let mut conds = Vec::new();
        let mut results = Vec::new();
        for branch in branches {
            let cond = match &operand {
                Some(op) => {
                    let w = self.expr(&branch.condition)?;
                    self.compare(BinaryOperator::Eq, op.clone(), w)?
                }
                None => self.bool_operand(&branch.condition, "CASE WHEN")?,
            };
            conds.push(cond);
            results.push(self.expr(&branch.result)?);
        }
        let other = match else_result {
            Some(e) => self.expr(e)?,
            None => Val {
                ty: Ty::Null,
                null: "true".into(),
                val: "0".into(),
            },
        };
        results.push(other);
        let mut results = self.unify_all(results, "CASE results")?;
        let mut acc = results.pop().expect("an ELSE value exists");
        for (cond, result) in conds.iter().zip(results.iter()).rev() {
            acc = self.ite(cond, result, &acc);
        }
        Ok(acc)
    }

    fn unify_all(&mut self, values: Vec<Val>, what: &str) -> R<Vec<Val>> {
        let target = values
            .iter()
            .map(|v| &v.ty)
            .find(|t| **t != Ty::Null)
            .cloned();
        let Some(target) = target else {
            return Ok(values);
        };
        if let Ty::Opaque(label) = &target {
            return Err(format!(
                "{what}: a {label} cannot be combined (only selected)"
            ));
        }
        values
            .into_iter()
            .map(|v| self.coerce(v, &target, what))
            .collect()
    }

    fn function(&mut self, f: &Function) -> R<Val> {
        let name = f.upper_name();
        if f.over.is_some()
            || f.distinct
            || f.null_treatment.is_some()
            || f.having.is_some()
            || !f.order_by.is_empty()
            || f.limit.is_some()
            || f.no_parens
            || f.name.0.len() != 1
        {
            return Err(format!("{name} is not encoded in this form"));
        }
        let mut args = Vec::new();
        for arg in &f.args {
            match arg {
                FunctionArg::Expr(e) => args.push(e),
                _ => {
                    return Err(format!(
                        "{name} with a non-expression argument is not encoded"
                    ))
                }
            }
        }
        let arity = |ok: bool| -> R<()> {
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "{name} with {} argument(s) is not encoded",
                    args.len()
                ))
            }
        };
        match name.as_str() {
            "IF" => {
                arity(args.len() == 3)?;
                self.lazily(|s| {
                    let c = s.bool_operand(args[0], "IF condition")?;
                    let a = s.expr(args[1])?;
                    let b = s.expr(args[2])?;
                    let mut both = s.unify_all(vec![a, b], "IF results")?;
                    let b = both.pop().expect("two values");
                    let a = both.pop().expect("two values");
                    if a.ty == Ty::Null {
                        return Ok(a);
                    }
                    Ok(s.ite(&c, &a, &b))
                })
            }
            "IFNULL" | "COALESCE" => {
                arity(if name == "IFNULL" {
                    args.len() == 2
                } else {
                    !args.is_empty()
                })?;
                self.lazily(|s| {
                    let mut values = Vec::new();
                    for a in &args {
                        values.push(s.expr(a)?);
                    }
                    let mut values = s.unify_all(values, &name)?;
                    let mut acc = values.pop().expect("an argument exists");
                    while let Some(v) = values.pop() {
                        let present = Val {
                            ty: Ty::Bool,
                            null: "false".into(),
                            val: format!("(not {})", v.null),
                        };
                        acc = s.ite(&present, &v, &acc);
                    }
                    Ok(acc)
                })
            }
            "NULLIF" => {
                arity(args.len() == 2)?;
                self.lazily(|s| {
                    let a = s.expr(args[0])?;
                    let b = s.expr(args[1])?;
                    let eq = s.compare(BinaryOperator::Eq, a.clone(), b)?;
                    if a.ty == Ty::Null {
                        return Ok(a);
                    }
                    let hit = Self::is_true(&eq);
                    Ok(s.make(
                        a.ty.clone(),
                        format!("(or {} {hit})", a.null),
                        a.val.clone(),
                    ))
                })
            }
            _ => Err(format!(
                "function {name} is not encoded (only IF, IFNULL, COALESCE and NULLIF are)"
            )),
        }
    }

    // ---- queries

    fn add_source(&mut self, factor: &TableFactor) -> R<()> {
        let TableFactor::Table {
            name,
            alias,
            system_time,
            sample,
        } = factor
        else {
            return Err(
                "only base tables are encoded in FROM (no subquery, UNNEST, function or PIVOT)"
                    .into(),
            );
        };
        if system_time.is_some() || sample.is_some() {
            return Err("FOR SYSTEM_TIME and TABLESAMPLE are not encoded".into());
        }
        let identity = name.table_name();
        let key = identity.dotted();
        let columns = match self.schema {
            None => None,
            Some(schema) => {
                let found = schema
                    .tables
                    .iter()
                    .find(|(table, _)| TableName::parse(table) == identity);
                let Some((_, columns)) = found else {
                    return Err(format!("table {key} is not in the schema"));
                };
                let mut typed: Vec<(String, Ty)> = Vec::new();
                for (column, type_name) in columns {
                    let lower = column.to_lowercase();
                    if typed.iter().any(|(n, _)| *n == lower) {
                        return Err(format!("column {column} is listed twice in table {key}"));
                    }
                    let ty = column_type(type_name.as_deref(), &key, &lower);
                    typed.push((lower, ty));
                }
                Some(typed)
            }
        };
        let alias = match alias {
            Some(a) => a.value.to_lowercase(),
            None => name.base_name().to_lowercase(),
        };
        if self.sources.iter().any(|s| s.alias == alias) {
            return Err(format!(
                "the table name or alias {alias} is used twice in FROM"
            ));
        }
        self.sources.push(Source {
            alias,
            table: key,
            columns,
        });
        Ok(())
    }

    fn side(&mut self, query: &Query) -> R<Side> {
        self.sources.clear();
        self.strict.clear();
        self.lazy.clear();
        self.lazy_depth = 0;
        self.base_lazy = 0;
        if query.with.is_some() {
            return Err("WITH is not encoded".into());
        }
        if !query.order_by.is_empty() || query.limit.is_some() {
            return Err("ORDER BY and LIMIT are not encoded".into());
        }
        if query.is_pipe() {
            return Err("pipe syntax is not encoded".into());
        }
        let SetExpr::Select(select) = &query.body else {
            return Err(
                "only a single SELECT is encoded (no set operation or parenthesized query)".into(),
            );
        };
        if select.distinct {
            return Err(
                "DISTINCT is not encoded (set semantics need containment, not a row check)".into(),
            );
        }
        if select.select_as.is_some() {
            return Err("SELECT AS STRUCT/VALUE is not encoded".into());
        }
        if select.group_by.is_some() || select.having.is_some() {
            return Err("GROUP BY and HAVING are not encoded".into());
        }
        if select.qualify.is_some() || !select.window.is_empty() {
            return Err("QUALIFY and windows are not encoded".into());
        }
        if select.from.is_empty() {
            return Err("a query with no FROM clause is not encoded".into());
        }
        let total: usize = select.from.iter().map(|t| 1 + t.joins.len()).sum();
        // with several tables the engine chooses where a filter runs, so no arithmetic may overflow
        self.base_lazy = usize::from(total > 1);

        let mut conditions: Vec<Val> = Vec::new();
        for twj in &select.from {
            self.add_source(&twj.relation)?;
            for join in &twj.joins {
                if !matches!(join.kind, JoinKind::Inner | JoinKind::Cross) || join.natural {
                    return Err(
                        "only INNER and CROSS joins are encoded (outer and NATURAL joins are not)"
                            .into(),
                    );
                }
                self.add_source(&join.relation)?;
                match &join.constraint {
                    JoinConstraint::On(on) => {
                        let v = self.bool_operand(on, "JOIN ... ON")?;
                        conditions.push(v);
                    }
                    JoinConstraint::None => {}
                    JoinConstraint::Using(_) => return Err("JOIN ... USING is not encoded".into()),
                }
            }
        }
        if let Some(w) = &select.where_clause {
            let v = self.bool_operand(w, "WHERE")?;
            conditions.push(v);
        }
        let keep_terms: Vec<String> = conditions.iter().map(Self::is_true).collect();
        let keep = match keep_terms.len() {
            0 => "true".to_string(),
            1 => keep_terms[0].clone(),
            _ => format!("(and {})", keep_terms.join(" ")),
        };
        let keep = self.define("Bool", keep);
        let filter_errors = self.strict.len();

        let mut outs = Vec::new();
        let mut names = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, .. } => {
                    names.push(item.output_name().unwrap_or_default().to_lowercase());
                    let v = self.expr(expr)?;
                    if v.ty == Ty::Null {
                        return Err("a bare NULL select item has no type".into());
                    }
                    outs.push(v);
                }
                SelectItem::Wildcard(options) => {
                    if !options.except.is_empty() || !options.replace.is_empty() {
                        return Err("SELECT * EXCEPT/REPLACE is not encoded".into());
                    }
                    let mut expanded = Vec::new();
                    for (index, source) in self.sources.iter().enumerate() {
                        let Some(columns) = &source.columns else {
                            return Err(
                                "SELECT * needs a schema listing the table's columns".into()
                            );
                        };
                        for (column, _) in columns {
                            expanded.push((index, source.alias.clone(), column.clone()));
                        }
                    }
                    for (_, alias, column) in expanded {
                        names.push(column.clone());
                        outs.push(self.column(Some(&alias), &column)?);
                    }
                }
                SelectItem::QualifiedWildcard { .. } => {
                    return Err("table.* is not encoded".into());
                }
            }
        }
        if outs.is_empty() {
            return Err("the query selects no column".into());
        }
        let projection_errors = self.strict.split_off(filter_errors);
        if !projection_errors.is_empty() {
            let on_kept_rows = format!("(and {keep} {})", disjunction(&projection_errors));
            let flag = self.define("Bool", on_kept_rows);
            self.strict.push(flag);
        }
        Ok(Side {
            keep,
            outs,
            names,
            tables: self.sources.iter().map(|s| s.table.clone()).collect(),
            strict: std::mem::take(&mut self.strict),
            lazy: std::mem::take(&mut self.lazy),
        })
    }
}

// ----------------------------------------------------------------------------- the script

/// One check in the script, in the order Z3 answers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// The row constraints are satisfiable: expected `sat` (otherwise everything below is vacuous).
    Domain,
    /// A contradiction: expected `unsat` (a Z3 that says `unsat` to everything fails this).
    Control,
    /// Arithmetic under a conditional or in a join cannot overflow: expected `unsat`.
    Lazy,
    /// Both queries overflow on the same rows: expected `unsat`.
    Errors,
    /// Same kept rows and same output rows wherever nothing overflows: expected `unsat`.
    Rows,
}

impl Check {
    fn marker(self) -> &'static str {
        match self {
            Check::Domain => "kumo:domain",
            Check::Control => "kumo:control",
            Check::Lazy => "kumo:lazy",
            Check::Errors => "kumo:errors",
            Check::Rows => "kumo:rows",
        }
    }
}

struct Encoded {
    script: String,
    checks: Vec<Check>,
    assumptions: Vec<String>,
}

fn disjunction(terms: &[String]) -> String {
    match terms.len() {
        0 => "false".to_string(),
        1 => terms[0].clone(),
        _ => format!("(or {})", terms.join(" ")),
    }
}

fn encode(
    left: &Query,
    right: &Query,
    schema: Option<&SqlSolverSchema>,
    model: bool,
) -> R<Encoded> {
    let mut enc = Encoder::new(schema);
    let l = enc.side(left)?;
    let r = enc.side(right)?;
    if l.tables != r.tables {
        return Err(format!(
            "the queries read different tables or in a different order ({} vs {}): only a pairing of the FROM tables by position is encoded",
            l.tables.join(", "),
            r.tables.join(", ")
        ));
    }
    if l.outs.len() != r.outs.len() {
        return Err(format!(
            "the queries return {} and {} columns",
            l.outs.len(),
            r.outs.len()
        ));
    }
    for (i, (a, b)) in l.names.iter().zip(&r.names).enumerate() {
        // an unnamed expression is named by its position, so two of them match; a named and an
        // unnamed column do not
        if a != b {
            let shown = |n: &str| {
                if n.is_empty() {
                    "(unnamed)".to_string()
                } else {
                    n.to_string()
                }
            };
            return Err(format!(
                "output column {} is named {} on the left and {} on the right: the results are not the same",
                i + 1,
                shown(a),
                shown(b)
            ));
        }
    }
    let mut same_row = Vec::new();
    for (i, (a, b)) in l.outs.iter().zip(&r.outs).enumerate() {
        if a.ty != b.ty {
            return Err(format!(
                "output column {} has type {} on the left and {} on the right",
                i + 1,
                a.ty.describe(),
                b.ty.describe()
            ));
        }
        same_row.push(format!(
            "(or (and {an} {bn}) (and (not {an}) (not {bn}) (= {av} {bv})))",
            an = a.null,
            bn = b.null,
            av = a.val,
            bv = b.val
        ));
    }
    let same_out = enc.define("Bool", format!("(and {})", same_row.join(" ")));
    let agree = enc.define(
        "Bool",
        format!(
            "(and (= {} {}) (or (not {}) {same_out}))",
            l.keep, r.keep, l.keep
        ),
    );
    let err_l = enc.define("Bool", disjunction(&l.strict));
    let err_r = enc.define("Bool", disjunction(&r.strict));
    let lazy: Vec<String> = l.lazy.iter().chain(&r.lazy).cloned().collect();

    let mut checks = vec![Check::Domain, Check::Control];
    let mut body = String::new();
    body.push_str("(set-option :produce-models true)\n");
    for sort in enc.sorts.values() {
        body.push_str(&format!("(declare-sort {sort} 0)\n"));
    }
    for line in &enc.decls {
        body.push_str(line);
        body.push('\n');
    }
    for constraint in &enc.domain {
        body.push_str(&format!("(assert {constraint})\n"));
    }
    body.push_str("(echo \"kumo:domain\")\n(check-sat)\n");
    body.push_str("(echo \"kumo:control\")\n(push 1)\n(declare-const kc Int)\n(assert (> kc 3))\n(assert (< kc 2))\n(check-sat)\n(pop 1)\n");
    if !lazy.is_empty() {
        checks.push(Check::Lazy);
        body.push_str(&format!(
            "(echo \"kumo:lazy\")\n(push 1)\n(assert {})\n(check-sat)\n(pop 1)\n",
            disjunction(&lazy)
        ));
    }
    if !(l.strict.is_empty() && r.strict.is_empty()) {
        checks.push(Check::Errors);
        body.push_str(&format!(
            "(echo \"kumo:errors\")\n(push 1)\n(assert (not (= {err_l} {err_r})))\n(check-sat)\n(pop 1)\n"
        ));
    }
    checks.push(Check::Rows);
    body.push_str(&format!(
        "(echo \"kumo:rows\")\n(push 1)\n(assert (not {err_l}))\n(assert (not {err_r}))\n(assert (not {agree}))\n(check-sat)\n"
    ));
    if model {
        body.push_str("(get-model)\n");
    }
    body.push_str("(pop 1)\n");

    let mut assumptions = vec![Z3_ASSUMPTION_BAG.to_string()];
    if enc.used_arith {
        assumptions.push(Z3_ASSUMPTION_ERRORS.to_string());
    }
    if enc.used_strings {
        assumptions.push(Z3_ASSUMPTION_STRINGS.to_string());
    }
    if schema.is_none() {
        assumptions.push(Z3_ASSUMPTION_NO_SCHEMA.to_string());
    } else {
        assumptions.push(
            "the schema supplies the complete column lists in table order and their declared types"
                .to_string(),
        );
    }
    Ok(Encoded {
        script: body,
        checks,
        assumptions,
    })
}

// ----------------------------------------------------------------------------- verdicts

#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Sat,
    Unsat,
    Unknown,
}

/// The verdict after each marker, or why the output cannot be trusted.
fn read_verdicts(
    stdout: &str,
    checks: &[Check],
    with_model: bool,
) -> Result<Vec<(Check, Verdict, String)>, String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(error) = lines.iter().find(|l| l.starts_with("(error")) {
        return Err(format!("Z3 reported an error: {error}"));
    }
    if !with_model && lines.len() != 2 * checks.len() {
        return Err("Z3 returned an unexpected number of response lines".to_string());
    }
    let mut out = Vec::new();
    let mut at = 0usize;
    for check in checks {
        let marker = check.marker();
        if lines.get(at) != Some(&marker) {
            return Err(format!("Z3's output has no {marker} line"));
        }
        let verdict_at = at + 1;
        let word = lines.get(verdict_at).copied().unwrap_or("");
        let verdict = match word {
            "sat" => Verdict::Sat,
            "unsat" => Verdict::Unsat,
            "unknown" | "timeout" => Verdict::Unknown,
            other => return Err(format!("Z3 answered {other:?} after {marker}")),
        };
        // the model of a sat answer follows up to the next marker
        let next = if with_model {
            lines[verdict_at + 1..]
                .iter()
                .position(|l| l.starts_with("kumo:"))
                .map_or(lines.len(), |p| verdict_at + 1 + p)
        } else {
            verdict_at + 1
        };
        out.push((*check, verdict, lines[verdict_at + 1..next].join("\n")));
        at = next;
    }
    Ok(out)
}

fn model_diagnostic(model: &str) -> String {
    let flat: String = model.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown: String = flat.chars().take(MAX_MODEL_DIAGNOSTIC).collect();
    format!(
        "Z3's model of a row combination on which the encoded queries differ (not replayed on the queries, so a lead and not a checked counterexample): {shown}"
    )
}

/// Prove two BigQuery queries equivalent with the external Z3 (see the module docs).
///
/// `exe` is the Z3 executable, or `None` to look for it ([`locate_z3`]). `timeout` bounds the whole
/// run. The schema is optional; without one every column is an opaque, untyped value.
pub fn prove_equivalent_z3(
    left_sql: &str,
    right_sql: &str,
    schema: Option<&SqlSolverSchema>,
    timeout: Duration,
    runner: &dyn Z3Runner,
    exe: Option<&Path>,
) -> SmtEquivalenceResult {
    let started = Instant::now();
    let timed_out = |mut r: SmtEquivalenceResult| {
        r.timed_out = true;
        r.reason = format!(
            "{}Z3's {} ms time limit was reached before the pair was proven",
            crate::deadline::TIMED_OUT_PREFIX,
            timeout.as_millis()
        );
        r
    };
    let (l, r) = match crate::sqlx::Input::pair(left_sql, right_sql) {
        Ok(pair) => pair,
        Err(reason) => return SmtEquivalenceResult::unknown(reason),
    };
    if l.dynamic {
        return SmtEquivalenceResult::unknown(crate::sqlx::DYNAMIC);
    }
    let chosen = exe.map_or_else(locate_z3, z3_absolute);
    let exe = match chosen {
        Ok(path) => path,
        Err(why) => return SmtEquivalenceResult::unknown(format!("Z3 unavailable: {why}")),
    };
    let schema = schema.filter(|s| !s.is_empty());
    let bound = schema
        .and_then(|s| l.bindings(&s.tables))
        .map(|tables| SqlSolverSchema { tables });
    let schema = bound.as_ref().or(schema);
    let parse = |sql: &str, side: &str| {
        kumosql_sql::parse_query(sql).map_err(|e| format!("the {side} query does not parse: {e}"))
    };
    let (left, right) = match (parse(&l.sql, "left"), parse(&r.sql, "right")) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(e), _) | (_, Err(e)) => return SmtEquivalenceResult::unknown(e),
    };
    let encoded = match encode(&left, &right, schema, false) {
        Ok(e) => e,
        Err(why) => {
            let mut out = SmtEquivalenceResult::unknown(format!("cannot encode for Z3: {why}"));
            out.diagnostics
                .push("this was decided before Z3 ran; Z3 did not check the pair".to_string());
            return out;
        }
    };

    let prover_schema = schema.map(SqlSolverSchema::to_prover_schema);
    if let Some(result) = crate::smt::external_input_refusal(&left, &right, prover_schema.as_ref())
    {
        return result;
    }
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return timed_out(SmtEquivalenceResult::unknown(""));
    }
    let version = match runner.version(&exe, remaining) {
        Ok(Some(v)) => v,
        Ok(None) => return timed_out(SmtEquivalenceResult::unknown("")),
        Err(why) => return SmtEquivalenceResult::unknown(format!("Z3 unavailable: {why}")),
    };
    let mut result = SmtEquivalenceResult::unknown("");
    result
        .diagnostics
        .push(format!("{version} ({})", exe.display()));
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return timed_out(result);
    }
    let stdout = match runner.run(&exe, &encoded.script, remaining) {
        Ok(Z3Output::Completed(text)) => text,
        Ok(Z3Output::TimedOut) => return timed_out(result),
        Err(why) => {
            result.reason = format!("Z3 failed: {why}");
            return result;
        }
    };
    let verdicts = match read_verdicts(&stdout, &encoded.checks, false) {
        Ok(v) => v,
        Err(why) => {
            result.reason = format!("Z3 failed: {why}");
            return result;
        }
    };
    let verdict_of = |check: Check| {
        verdicts
            .iter()
            .find(|(c, _, _)| *c == check)
            .map(|(_, v, _)| v.clone())
    };
    // the controls: the row constraints are satisfiable and Z3 refutes a plain contradiction
    if verdict_of(Check::Domain) != Some(Verdict::Sat)
        || verdict_of(Check::Control) != Some(Verdict::Unsat)
    {
        result.reason =
            "Z3 failed its sanity controls (the row constraints must be satisfiable and a plain contradiction must be unsat), so none of its answers is used".to_string();
        return result;
    }
    let unknown_check = verdicts.iter().find(|(_, v, _)| *v == Verdict::Unknown);
    if let Some((check, _, _)) = unknown_check {
        let slow = started.elapsed() >= timeout.saturating_sub(timeout / 10);
        if slow {
            return timed_out(result);
        }
        result.reason = format!(
            "Z3 answered unknown on the {} check: the pair is outside what it decides here",
            check.marker().trim_start_matches("kumo:")
        );
        return result;
    }
    if verdict_of(Check::Lazy) == Some(Verdict::Sat) {
        result.reason = "arithmetic that BigQuery may or may not evaluate (under AND/OR/CASE/IF/COALESCE/IN/BETWEEN, or in a query with several tables) can overflow; whether that raises an error depends on the evaluation order, which is not modeled".to_string();
        return result;
    }
    if verdict_of(Check::Errors) == Some(Verdict::Sat) {
        result.reason = "Z3 found a row on which only one of the queries overflows INT64 (an error in BigQuery), so the pair is not proven".to_string();
        return result;
    }
    match verdict_of(Check::Rows) {
        Some(Verdict::Unsat) => {
            result.status = SmtStatus::Proven;
            result.method = Some(Z3_METHOD.to_string());
            result.reason = "Z3 proved the queries equivalent: on every row combination of the FROM tables they keep the same rows and produce the same output (unsat)".to_string();
            result.assumptions = encoded.assumptions;
            result
        }
        _ => {
            result.reason = "Z3 found a row combination on which the queries keep different rows or return different values (sat), so the pair is not proven".to_string();
            // ask once more for the model, if there is time
            let remaining = timeout.saturating_sub(started.elapsed());
            if !remaining.is_zero() {
                if let Ok(with_model) = encode(&left, &right, schema, true) {
                    if let Ok(Z3Output::Completed(text)) =
                        runner.run(&exe, &with_model.script, remaining)
                    {
                        if let Ok(v) = read_verdicts(&text, &with_model.checks, true) {
                            if let Some((_, Verdict::Sat, model)) =
                                v.iter().find(|(c, _, _)| *c == Check::Rows)
                            {
                                if !model.is_empty() {
                                    result.diagnostics.push(model_diagnostic(model));
                                }
                            }
                        }
                    }
                }
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_bounded_respects_outer_deadline() {
        // Already expired deadline must return Ok(None) without spawning.
        {
            let mut missing = Command::new("definitely-not-a-real-z3-binary");
            let _scope = crate::deadline::scope(Some(Duration::ZERO));
            assert_eq!(run_bounded(&mut missing, Duration::from_secs(30)), Ok(None));
        }

        // Running child must be killed promptly when an earlier outer deadline expires.
        let mut sleep_cmd = if cfg!(windows) {
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 10"]);
            cmd
        } else {
            let mut cmd = Command::new("sleep");
            cmd.arg("10");
            cmd
        };
        let started = Instant::now();
        let outcome = {
            let _scope = crate::deadline::scope(Some(Duration::from_millis(100)));
            run_bounded(&mut sleep_cmd, Duration::from_secs(30))
        };
        assert_eq!(outcome, Ok(None));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "run_bounded waited {:?}",
            started.elapsed()
        );
    }
}
