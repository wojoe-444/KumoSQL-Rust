//! Bounded generation and shrinking of tiny databases for rule testing (issue #98).
//!
//! Read `README.md` next to this file first. A [`Space`] declares tables, per-column value pools and
//! [`Bounds`]. [`Space::find_difference`] enumerates its databases smallest first (seed cases for
//! ties, collation and precision, then every bag of up to `max_rows_per_table` rows), runs two
//! queries on each with the in-repo evaluator and returns a [`Finding`] that never says "proved":
//!
//! * [`Finding::Difference`]: both queries ran on one database and the result rows differ (exact
//!   typed values, multiplicities). A checked fact about the evaluator's semantics, not BigQuery's.
//! * [`Finding::ShapeOnlyDifference`]: only column names or value types differ; the rows agree.
//! * [`Finding::AgreementWithinBounds`]: every database of the finite space was compared and agreed.
//!   Evidence only.
//! * [`Finding::NoComparisons`]: no database was compared (all skipped). Never agreement.
//! * [`Finding::BoundsReached`]: the case or time bound stopped the search first. Evidence only.
//! * [`Finding::Failed`]: a database raised a run-time error; the failures are counted, not hidden.
//! * [`Finding::Unsupported`]: the evaluator refused something (collation, windows, a function...)
//!   or a result column mixed value types. Nothing was learned about the rule.
//!
//! Comparison is exact: values are compared by type and bit pattern (no `group_key` rounding), with
//! multiplicities and column names. Known limits of that comparison, all on the conservative side:
//!
//! * The evaluator returns untyped values: a typed `NULL` and the result schema are unavailable, so an
//!   all-`NULL` column cannot be told from an all-`NULL` column of another type.
//! * Mixed `IF`/`CASE`/`COALESCE` coercion (`IF(c, 1, 1.5)`) is not modelled: a result column holding
//!   more than one value type on one side makes that database `Unsupported`, never compared.
//! * Across the two sides, differing numeric types are widened (INT64, NUMERIC, FLOAT64) before rows
//!   are compared; when that makes the rows equal the finding is shape-only, not a difference.
//! * Nothing here claims BigQuery fidelity, only that the in-repo evaluator separates two queries.
//!
//! [`Space::shrink`] reduces a difference to a one-minimal database that still differs while keeping
//! the assumed premises true and chosen premises true or false; it rejects a malformed start.
//! [`Replay`] exports the result as a SQL fixture and as the witness JSON `{tables, left_bag,
//! right_bag}` that #93 fixtures use, and re-executes it; a replay document is validated strictly
//! (keys, schema, setup SQL) and does not depend on row or bag order.
//!
//! Import from a test target with
//!
//! ```ignore
//! #[path = "tiny_databases/mod.rs"]
//! mod tiny_databases;
//! ```
//!
//! Nothing here touches a warehouse or the network; the only engine is `kumosql_prover::eval`.

#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use kumosql_prover::eval::{evaluate_sql, Database, EvalError, Relation, Table};
use kumosql_prover::value::parse_date;
use kumosql_prover::{ColType, Value};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value as Json};

/// Version of the replay document written by [`Replay::to_replay_json`].
pub const REPLAY_FORMAT: &str = "kumosql.tiny_database.replay.v1";

// ---------------------------------------------------------------------------------------------
// the space: tables, pools and bounds
// ---------------------------------------------------------------------------------------------

/// One column with the finite pool of values it may take. Earlier pool entries are "simpler": the
/// shrinker prefers them, so put the plainest value first and `NULL` last.
#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub ty: ColType,
    /// Part of a (possibly composite) key: seeds vary these to build ties and unmatched keys.
    pub is_key: bool,
    pub nullable: bool,
    pub pool: Vec<Value>,
}

impl Column {
    fn new(name: &str, ty: ColType, is_key: bool, pool: Vec<Value>) -> Column {
        Column {
            name: name.to_ascii_lowercase(),
            ty,
            is_key,
            nullable: pool.iter().any(Value::is_null),
            pool,
        }
    }

    /// A key part: `1`, `2` and `NULL`. Tables of one space share the pool, so keys can match or
    /// stay unmatched; two key columns in one table give composite keys with a NULL part.
    pub fn key(name: &str) -> Column {
        Column::new(
            name,
            ColType::Int,
            true,
            vec![Value::Int(1), Value::Int(2), Value::Null],
        )
    }

    /// An INT64 measure: `1`, `2` and `NULL`.
    pub fn int(name: &str) -> Column {
        Column::new(
            name,
            ColType::Int,
            false,
            vec![Value::Int(1), Value::Int(2), Value::Null],
        )
    }

    /// A STRING whose pool holds case and trailing-space variants (`a`, `A`, `a `) of one word, so a
    /// collation-sensitive comparison has something to disagree on.
    pub fn text(name: &str) -> Column {
        Column::new(
            name,
            ColType::Str,
            false,
            vec![
                Value::Str("a".into()),
                Value::Str("A".into()),
                Value::Str("a ".into()),
                Value::Null,
            ],
        )
    }

    /// A FLOAT64 whose pool is `0.1`, `0.2`, `0.3`, `NULL`: `0.1 + 0.2` is not `0.3`.
    pub fn float(name: &str) -> Column {
        Column::new(
            name,
            ColType::Float,
            false,
            vec![
                Value::Float(0.1),
                Value::Float(0.2),
                Value::Float(0.3),
                Value::Null,
            ],
        )
    }

    pub fn with_pool(mut self, pool: Vec<Value>) -> Column {
        self.nullable = pool.iter().any(Value::is_null);
        self.pool = pool;
        self
    }

    /// Drop `NULL` from the pool and declare the column `NOT NULL`.
    pub fn not_null(mut self) -> Column {
        self.pool.retain(|v| !v.is_null());
        self.nullable = false;
        self
    }

    /// Values the seed databases use besides the pool (`precision`): they are valid cells too.
    fn seed_values(&self) -> Vec<Value> {
        match self.ty {
            ColType::Float => vec![Value::Float(0.1), Value::Float(0.2), Value::Float(0.3)],
            ColType::Int if !self.is_key => vec![
                Value::Int(9_007_199_254_740_992),
                Value::Int(9_007_199_254_740_993),
            ],
            _ => Vec::new(),
        }
    }

    fn base_value(&self) -> Value {
        self.pool
            .iter()
            .find(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null)
    }
}

#[derive(Debug, Clone)]
pub struct TableShape {
    pub name: String,
    pub columns: Vec<Column>,
}

impl TableShape {
    pub fn new(name: &str, columns: Vec<Column>) -> TableShape {
        TableShape {
            name: name.to_ascii_lowercase(),
            columns,
        }
    }

    /// Every combination of column pool values: the rows a bag of this table is drawn from.
    fn row_domain(&self) -> Vec<Vec<Value>> {
        let mut rows: Vec<Vec<Value>> = vec![Vec::new()];
        for c in &self.columns {
            let mut next = Vec::with_capacity(rows.len() * c.pool.len());
            for r in &rows {
                for v in &c.pool {
                    let mut r2 = r.clone();
                    r2.push(v.clone());
                    next.push(r2);
                }
            }
            rows = next;
        }
        rows
    }

    fn base_row(&self) -> Vec<Value> {
        self.columns.iter().map(Column::base_value).collect()
    }
}

/// The finite bounds of a search. All three are hard limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// Largest bag per table (rows counted with multiplicity).
    pub max_rows_per_table: usize,
    /// Databases examined, premise-skipped ones included.
    pub max_cases: usize,
    /// Wall-clock cut-off, checked before each database. `Duration::ZERO` stops before the first.
    pub max_elapsed: Duration,
    /// Largest `product of pool sizes` for one table, so a typo cannot explode the domain.
    pub max_row_domain: usize,
}

impl Default for Bounds {
    fn default() -> Self {
        Bounds {
            max_rows_per_table: 2,
            max_cases: 5_000,
            max_elapsed: Duration::from_secs(5),
            max_row_domain: 256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaceError {
    NoTables,
    EmptyTable(String),
    EmptyPool {
        table: String,
        column: String,
    },
    DomainTooLarge {
        table: String,
        size: usize,
    },
    /// A table or column name that is not a plain lower-case identifier (it ends up in fixture SQL).
    BadName(String),
    DuplicateTable(String),
    DuplicateColumn {
        table: String,
        column: String,
    },
    /// A pool value whose type is not the column's type.
    PoolType {
        table: String,
        column: String,
    },
}

/// A plain identifier: `[a-z_][a-z0-9_]*`, at most 64 characters. Names are lower-cased by the
/// constructors, so this is what fixture SQL can safely embed.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Whether `v` is `NULL` or a value of the declared column type.
fn value_has_type(v: &Value, ty: ColType) -> bool {
    matches!(
        (v, ty),
        (Value::Null, _)
            | (Value::Int(_), ColType::Int)
            | (Value::Float(_), ColType::Float)
            | (Value::Numeric(_), ColType::Numeric)
            | (Value::Str(_), ColType::Str)
            | (Value::Bool(_), ColType::Bool)
            | (Value::Date(_), ColType::Date)
    )
}

/// Why a search or shrink stopped before it finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    CaseLimit,
    TimeLimit,
}

#[derive(Debug, Clone)]
pub struct Space {
    pub tables: Vec<TableShape>,
    pub bounds: Bounds,
}

/// Where a candidate database came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A hand-shaped special case: `"ties"`, `"collation"` or `"precision"`.
    Seed(&'static str),
    /// A bag combination of the pools.
    Enumerated,
}

/// An executable premise: `violation_sql` returns zero rows exactly when the premise holds.
#[derive(Debug, Clone)]
pub struct Premise {
    pub id: String,
    pub description: String,
    pub violation_sql: String,
}

impl Premise {
    pub fn new(id: &str, description: &str, violation_sql: &str) -> Premise {
        Premise {
            id: id.into(),
            description: description.into(),
            violation_sql: violation_sql.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PremiseState {
    Holds,
    Violated,
}

pub fn premise_state(db: &Database, p: &Premise) -> Result<PremiseState, EvalError> {
    let violations = evaluate_sql(&p.violation_sql, db)?;
    Ok(if violations.rows.is_empty() {
        PremiseState::Holds
    } else {
        PremiseState::Violated
    })
}

/// Exact size of the enumerated space (seeds excluded), saturating at `u128::MAX`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceSize {
    /// Rows a table's bag is drawn from, by table.
    pub row_domain: Vec<(String, usize)>,
    /// Databases with every table at most `max_rows_per_table` rows.
    pub databases: u128,
}

fn binom(n: u128, k: u128) -> u128 {
    let mut acc: u128 = 1;
    for i in 0..k {
        acc = match acc.checked_mul(n - i) {
            Some(v) => v / (i + 1),
            None => return u128::MAX,
        };
    }
    acc
}

/// Multisets of `size` indices below `domain` in lexicographic order, at most `limit` of them;
/// the flag says the list was cut.
fn multisets(domain: usize, size: usize, limit: usize) -> (Vec<Vec<usize>>, bool) {
    if size == 0 {
        return (vec![Vec::new()], false);
    }
    if domain == 0 {
        return (Vec::new(), false);
    }
    let mut out = Vec::new();
    let mut idx = vec![0usize; size];
    loop {
        if out.len() >= limit {
            return (out, true);
        }
        out.push(idx.clone());
        let Some(i) = (0..size).rev().find(|&i| idx[i] + 1 < domain) else {
            return (out, false);
        };
        let v = idx[i] + 1;
        for slot in idx.iter_mut().skip(i) {
            *slot = v;
        }
    }
}

/// Size tuples (one per table, each at most `max`) that add up to `total`.
fn compositions(total: usize, parts: usize, max: usize) -> Vec<Vec<usize>> {
    if parts == 0 {
        return if total == 0 {
            vec![Vec::new()]
        } else {
            Vec::new()
        };
    }
    let mut out = Vec::new();
    for first in 0..=max.min(total) {
        for mut rest in compositions(total - first, parts - 1, max) {
            let mut t = vec![first];
            t.append(&mut rest);
            out.push(t);
        }
    }
    out
}

impl Space {
    pub fn new(tables: Vec<TableShape>, bounds: Bounds) -> Result<Space, SpaceError> {
        if tables.is_empty() {
            return Err(SpaceError::NoTables);
        }
        let mut seen_tables = BTreeSet::new();
        for t in &tables {
            if !is_identifier(&t.name) {
                return Err(SpaceError::BadName(t.name.clone()));
            }
            if !seen_tables.insert(t.name.clone()) {
                return Err(SpaceError::DuplicateTable(t.name.clone()));
            }
            if t.columns.is_empty() {
                return Err(SpaceError::EmptyTable(t.name.clone()));
            }
            let mut seen_columns = BTreeSet::new();
            let mut size = 1usize;
            for c in &t.columns {
                if !is_identifier(&c.name) {
                    return Err(SpaceError::BadName(c.name.clone()));
                }
                if !seen_columns.insert(c.name.clone()) {
                    return Err(SpaceError::DuplicateColumn {
                        table: t.name.clone(),
                        column: c.name.clone(),
                    });
                }
                if c.pool.is_empty() {
                    return Err(SpaceError::EmptyPool {
                        table: t.name.clone(),
                        column: c.name.clone(),
                    });
                }
                if c.pool.iter().any(|v| !value_has_type(v, c.ty)) {
                    return Err(SpaceError::PoolType {
                        table: t.name.clone(),
                        column: c.name.clone(),
                    });
                }
                size = size.saturating_mul(c.pool.len());
            }
            if size > bounds.max_row_domain {
                return Err(SpaceError::DomainTooLarge {
                    table: t.name.clone(),
                    size,
                });
            }
        }
        Ok(Space { tables, bounds })
    }

    pub fn size(&self) -> SpaceSize {
        let mut databases: u128 = 1;
        let mut domains = Vec::new();
        for t in &self.tables {
            let d: usize = t.columns.iter().map(|c| c.pool.len()).product();
            domains.push((t.name.clone(), d));
            let bags: u128 = (0..=self.bounds.max_rows_per_table)
                .map(|s| binom(d as u128 + s as u128 - 1, s as u128))
                .fold(0u128, |a, b| a.saturating_add(b));
            databases = databases.saturating_mul(bags);
        }
        SpaceSize {
            row_domain: domains,
            databases,
        }
    }

    fn database_from(&self, rows: &[Vec<Vec<Value>>]) -> Database {
        let mut db = Database::new();
        for (t, r) in self.tables.iter().zip(rows) {
            db.insert(
                &t.name,
                Table {
                    columns: t.columns.iter().map(|c| c.name.clone()).collect(),
                    rows: r.clone(),
                },
            );
        }
        db
    }

    /// Hand-shaped databases for ties, collation and precision; tables the seed does not concern
    /// hold one plain row so joins can match. A seed that does not apply to the space is omitted.
    pub fn seeds(&self) -> Vec<(&'static str, Database)> {
        let base: Vec<Vec<Vec<Value>>> = self.tables.iter().map(|t| vec![t.base_row()]).collect();
        let mut out = Vec::new();
        let mut with = |label: &'static str, i: usize, rows: Vec<Vec<Value>>| {
            let mut all = base.clone();
            all[i] = rows;
            out.push((label, self.database_from(&all)));
        };
        for (i, t) in self.tables.iter().enumerate() {
            // ties: two rows equal everywhere except one key part (or identical without a key)
            let mut second = t.base_row();
            if let Some(k) = t.columns.iter().position(|c| c.is_key) {
                if let Some(other) = t.columns[k]
                    .pool
                    .iter()
                    .find(|v| !v.is_null() && **v != second[k])
                {
                    second[k] = other.clone();
                }
            }
            with("ties", i, vec![t.base_row(), second]);
            // collation: one row per case/space variant of the text pools
            let texts: Vec<usize> = (0..t.columns.len())
                .filter(|&c| t.columns[c].ty == ColType::Str)
                .collect();
            if !texts.is_empty() {
                let variants: Vec<&Value> = t.columns[texts[0]]
                    .pool
                    .iter()
                    .filter(|v| !v.is_null())
                    .collect();
                let rows = variants
                    .iter()
                    .map(|v| {
                        let mut r = t.base_row();
                        for &c in &texts {
                            r[c] = (*v).clone();
                        }
                        r
                    })
                    .collect();
                with("collation", i, rows);
            }
            // precision: 0.1, 0.2, 0.3 across the float columns, and 2^53 + 1 for INT64 columns
            let floats: Vec<usize> = (0..t.columns.len())
                .filter(|&c| t.columns[c].ty == ColType::Float)
                .collect();
            if !floats.is_empty() {
                let steps = [0.1_f64, 0.2, 0.3];
                let mut r1 = t.base_row();
                let mut r2 = t.base_row();
                for (n, &c) in floats.iter().enumerate() {
                    r1[c] = Value::Float(steps[n % 3]);
                    r2[c] = Value::Float(steps[2 - n % 3]);
                }
                with("precision", i, vec![r1, r2]);
            }
            let ints: Vec<usize> = (0..t.columns.len())
                .filter(|&c| t.columns[c].ty == ColType::Int && !t.columns[c].is_key)
                .collect();
            if !ints.is_empty() {
                let mut r1 = t.base_row();
                let mut r2 = t.base_row();
                for &c in &ints {
                    r1[c] = Value::Int(9_007_199_254_740_992);
                    r2[c] = Value::Int(9_007_199_254_740_993);
                }
                with("precision", i, vec![r1, r2]);
            }
        }
        out
    }

    /// Walk the candidate databases: seeds first, then bags in order of total row count (smallest
    /// first), each layer in lexicographic order. `visit` receives the ordinal, origin and database
    /// and may stop the walk. Returns whether the whole space was walked without cutting a list.
    fn walk(&self, visit: &mut dyn FnMut(usize, Origin, &Database) -> ControlFlow<()>) -> WalkEnd {
        let mut ordinal = 0usize;
        for (label, db) in self.seeds() {
            if visit(ordinal, Origin::Seed(label), &db).is_break() {
                return WalkEnd::Stopped;
            }
            ordinal += 1;
        }
        let domains: Vec<Vec<Vec<Value>>> = self.tables.iter().map(|t| t.row_domain()).collect();
        let mut truncated = false;
        let mut lists: Vec<Vec<Vec<Vec<usize>>>> = Vec::new();
        for d in &domains {
            let mut per_size = Vec::new();
            for s in 0..=self.bounds.max_rows_per_table {
                let (l, cut) = multisets(d.len(), s, self.bounds.max_cases.max(1));
                truncated |= cut;
                per_size.push(l);
            }
            lists.push(per_size);
        }
        let max_total = self.tables.len() * self.bounds.max_rows_per_table;
        for total in 0..=max_total {
            for sizes in compositions(total, self.tables.len(), self.bounds.max_rows_per_table) {
                let lens: Vec<usize> = sizes
                    .iter()
                    .enumerate()
                    .map(|(t, &s)| lists[t][s].len())
                    .collect();
                if lens.contains(&0) {
                    continue;
                }
                let mut pos = vec![0usize; sizes.len()];
                loop {
                    let rows: Vec<Vec<Vec<Value>>> = (0..sizes.len())
                        .map(|t| {
                            lists[t][sizes[t]][pos[t]]
                                .iter()
                                .map(|&r| domains[t][r].clone())
                                .collect()
                        })
                        .collect();
                    if visit(ordinal, Origin::Enumerated, &self.database_from(&rows)).is_break() {
                        return WalkEnd::Stopped;
                    }
                    ordinal += 1;
                    // odometer: last table fastest
                    let Some(t) = (0..pos.len()).rev().find(|&t| pos[t] + 1 < lens[t]) else {
                        break;
                    };
                    pos[t] += 1;
                    for p in pos.iter_mut().skip(t + 1) {
                        *p = 0;
                    }
                }
            }
        }
        if truncated {
            WalkEnd::Truncated
        } else {
            WalkEnd::Complete
        }
    }

    /// The candidate databases, at most `limit`, with their origin (for tests of the enumeration).
    pub fn databases(&self, limit: usize) -> Vec<(Origin, Database)> {
        let mut out = Vec::new();
        self.walk(&mut |_, origin, db| {
            if out.len() >= limit {
                return ControlFlow::Break(());
            }
            out.push((origin, db.clone()));
            ControlFlow::Continue(())
        });
        out
    }
}

enum WalkEnd {
    Complete,
    Truncated,
    Stopped,
}

// ---------------------------------------------------------------------------------------------
// exact comparison of two results
// ---------------------------------------------------------------------------------------------

/// The key of a value for exact comparison: its type and its exact value. Unlike
/// `Value::group_key` nothing is rounded and an INT64 `1` is not a FLOAT64 `1.0`. Floats compare by
/// bit pattern (`-0.0` is `0.0`, every NaN is one NaN); NUMERIC ignores trailing zeros.
pub fn exact_key(v: &Value) -> String {
    match v {
        Value::Null => "N".to_string(),
        Value::Bool(b) => format!("B{}", u8::from(*b)),
        Value::Int(i) => format!("I{i}"),
        Value::Float(f) if f.is_nan() => "FNaN".to_string(),
        Value::Float(f) => {
            let f = if *f == 0.0 { 0.0 } else { *f };
            format!("F{:016x}", f.to_bits())
        }
        Value::Numeric(d) => format!("D{}", d.normalize()),
        Value::Str(s) => format!("S{s:?}"),
        Value::Date(d) => format!("T{d}"),
        Value::Array(a) => format!("A{:?}", a.iter().map(exact_key).collect::<Vec<_>>()),
    }
}

/// The key of a row: its width and the length-prefixed exact key of every cell.
fn exact_row_key(row: &[Value]) -> String {
    let mut out = format!("{}|", row.len());
    for v in row {
        let k = exact_key(v);
        out.push_str(&format!("{}:{k}", k.len()));
    }
    out
}

fn exact_bag(rows: &[Vec<Value>]) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for r in rows {
        *out.entry(exact_row_key(r)).or_insert(0) += 1;
    }
    out
}

/// The rows of `a` beyond those of `b` (as exact bags), and the other way round.
fn exact_bag_difference(a: &[Vec<Value>], b: &[Vec<Value>]) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    fn beyond(a: &[Vec<Value>], b: &[Vec<Value>]) -> Vec<Vec<Value>> {
        let mut left_over = exact_bag(b);
        let mut out = Vec::new();
        for r in a {
            match left_over.get_mut(&exact_row_key(r)) {
                Some(n) if *n > 0 => *n -= 1,
                _ => out.push(r.clone()),
            }
        }
        out
    }
    (beyond(a, b), beyond(b, a))
}

/// What kind of difference two results show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DifferenceKind {
    /// The rows differ (exact typed values or multiplicities).
    Rows,
    /// The rows agree; the column names (or, for empty results, the column count) differ.
    ColumnNames,
    /// The rows agree once INT64, NUMERIC and FLOAT64 values are widened to a common type, but
    /// the two sides carry different types. The evaluator has no result schema, so this may only be
    /// a coercion it does not model.
    ValueTypes,
}

/// A result column that holds more than one non-NULL value type, if any.
fn mixed_column(rows: &[Vec<Value>], width: usize) -> Option<usize> {
    for c in 0..width {
        let mut seen: Option<&str> = None;
        for v in rows
            .iter()
            .filter_map(|r| r.get(c))
            .filter(|v| !v.is_null())
        {
            match seen {
                None => seen = Some(v.type_name()),
                Some(t) if t != v.type_name() => return Some(c),
                _ => {}
            }
        }
    }
    None
}

/// Widen numeric columns to the widest numeric type present on either side (INT64 < NUMERIC <
/// FLOAT64, BigQuery's implicit coercion order). Non-numeric columns are left alone.
fn widen(a: &mut [Vec<Value>], b: &mut [Vec<Value>], width: usize) {
    let rank = |v: &Value| match v {
        Value::Int(_) => Some(1u8),
        Value::Numeric(_) => Some(2),
        Value::Float(_) => Some(3),
        _ => None,
    };
    for c in 0..width {
        let cells = |rows: &[Vec<Value>]| -> Vec<Value> {
            rows.iter()
                .filter_map(|r| r.get(c))
                .filter(|v| !v.is_null())
                .cloned()
                .collect()
        };
        let all: Vec<Value> = cells(a).into_iter().chain(cells(b)).collect();
        if all.iter().any(|v| rank(v).is_none()) {
            continue;
        }
        let top = all.iter().filter_map(rank).max().unwrap_or(0);
        for row in a.iter_mut().chain(b.iter_mut()) {
            let Some(cell) = row.get_mut(c) else { continue };
            *cell = match (&*cell, top) {
                (Value::Int(i), 3) => Value::Float(*i as f64),
                (Value::Numeric(d), 3) => d.to_string().parse().map_or(Value::Null, Value::Float),
                (Value::Int(i), 2) => Value::Numeric(Decimal::from(*i)),
                _ => continue,
            };
        }
    }
}

/// Compare two results exactly. `Ok(None)` when they are the same; `Err` when a result column mixes
/// value types (unsupported IF/CASE/COALESCE coercion), so no faithful comparison exists.
fn classify(l: &Relation, r: &Relation) -> Result<Option<DifferenceKind>, String> {
    for (side, rel) in [("left", l), ("right", r)] {
        if let Some(c) = mixed_column(&rel.rows, rel.columns.len()) {
            return Err(format!(
                "the {side} result column {} mixes value types; IF/CASE/COALESCE coercion is not modelled",
                c + 1
            ));
        }
    }
    let mut rows_equal = exact_bag(&l.rows) == exact_bag(&r.rows);
    let mut widened = false;
    if !rows_equal && l.columns.len() == r.columns.len() {
        let (mut a, mut b) = (l.rows.clone(), r.rows.clone());
        widen(&mut a, &mut b, l.columns.len());
        if exact_bag(&a) == exact_bag(&b) {
            rows_equal = true;
            widened = true;
        }
    }
    Ok(if !rows_equal {
        Some(DifferenceKind::Rows)
    } else if l.columns != r.columns {
        Some(DifferenceKind::ColumnNames)
    } else if widened {
        Some(DifferenceKind::ValueTypes)
    } else {
        None
    })
}

/// Both queries on one database.
enum Pair {
    Ran(Relation, Relation),
    /// At least one query failed at run time (the texts of the failures, by side).
    Failed {
        left: Option<String>,
        right: Option<String>,
    },
    /// The evaluator refused a query: nothing is learned from this or any database.
    Refused(String),
}

fn error_text(e: EvalError) -> String {
    match e {
        EvalError::Unsupported(m) | EvalError::Runtime(m) => m,
    }
}

fn run_pair(db: &Database, left: &str, right: &str) -> Pair {
    let l = evaluate_sql(left, db);
    let r = evaluate_sql(right, db);
    for e in [&l, &r] {
        if let Err(EvalError::Unsupported(m)) = e {
            return Pair::Refused(m.clone());
        }
    }
    match (l, r) {
        (Ok(l), Ok(r)) => Pair::Ran(l, r),
        (l, r) => Pair::Failed {
            left: l.err().map(error_text),
            right: r.err().map(error_text),
        },
    }
}

/// The result relations when both queries run on `db` and their rows differ exactly.
fn rows_difference(db: &Database, left: &str, right: &str) -> Option<(Relation, Relation)> {
    match run_pair(db, left, right) {
        Pair::Ran(l, r) => match classify(&l, &r) {
            Ok(Some(DifferenceKind::Rows)) => Some((l, r)),
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// searching
// ---------------------------------------------------------------------------------------------

/// A database on which something went wrong: where it came from and what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseError {
    pub ordinal: usize,
    pub origin: Origin,
    /// `"a query"` or `"premise <id>"`, or the unsupported construct for mixed types.
    pub during: String,
    pub message: String,
}

/// What was examined before a search ended. `examined = compared + skipped_by_premises +
/// runtime_errors + unsupported_databases` once the search ends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Databases looked at (the search's case count).
    pub examined: usize,
    /// Databases on which both queries ran and were compared (shape-only differences included).
    pub compared: usize,
    /// Databases that violated an assumed premise and were not compared.
    pub skipped_by_premises: usize,
    /// Seed databases among the compared ones.
    pub seeds_compared: usize,
    /// Databases on which a query or a premise failed at run time (not compared).
    pub runtime_errors: usize,
    /// Of those, databases on which exactly one query failed.
    pub one_sided_errors: usize,
    /// Databases whose results cannot be compared faithfully (mixed value types), not compared.
    pub unsupported_databases: usize,
    /// Compared databases whose rows agree but whose column names or value types differ.
    pub shape_only_differences: usize,
    pub first_error: Option<DatabaseError>,
    pub first_unsupported: Option<DatabaseError>,
}

/// A database on which both queries ran and the results differ.
#[derive(Debug, Clone)]
pub struct Difference {
    pub database: Database,
    pub left: Relation,
    pub right: Relation,
    pub only_left: Vec<Vec<Value>>,
    pub only_right: Vec<Vec<Value>>,
    pub origin: Origin,
    pub ordinal: usize,
    pub kind: DifferenceKind,
    /// The premises the search assumed; a shrunk database must keep them.
    pub assumed: Vec<Premise>,
    /// What the search had examined when it found this, this database included.
    pub coverage: Coverage,
}

/// The outcome of a bounded search. There is deliberately no "proved" variant.
#[derive(Debug, Clone)]
pub enum Finding {
    /// A checked difference of rows: a replayable counterexample for the evaluator.
    Difference(Box<Difference>),
    /// No rows differed, but column names or value types did (see [`DifferenceKind`]). Not a
    /// counterexample to row equality and not agreement.
    ShapeOnlyDifference {
        first: Box<Difference>,
        coverage: Coverage,
    },
    /// Every database of the finite space was compared and agreed. Evidence, never a proof: the rule
    /// may fail on a larger database, other values or semantics the evaluator does not model.
    AgreementWithinBounds(Coverage),
    /// Not a single database was compared (every one was skipped by a premise). Never agreement.
    NoComparisons(Coverage),
    /// A bound stopped the search before the space was covered; nothing differed so far.
    BoundsReached { bound: Bound, coverage: Coverage },
    /// The evaluator refused the queries or a premise, or results could not be compared faithfully;
    /// the rule was not (fully) tested.
    Unsupported { reason: String, coverage: Coverage },
    /// A query or premise failed at run time on some databases; no difference was found on the others.
    /// `coverage` counts what was compared and what failed.
    Failed { message: String, coverage: Coverage },
}

impl Finding {
    /// The row difference, if the search found one.
    pub fn difference(&self) -> Option<&Difference> {
        match self {
            Finding::Difference(d) => Some(d),
            _ => None,
        }
    }

    pub fn coverage(&self) -> Option<&Coverage> {
        match self {
            Finding::Difference(d) => Some(&d.coverage),
            Finding::AgreementWithinBounds(c) | Finding::NoComparisons(c) => Some(c),
            Finding::ShapeOnlyDifference { coverage, .. }
            | Finding::BoundsReached { coverage, .. }
            | Finding::Unsupported { coverage, .. }
            | Finding::Failed { coverage, .. } => Some(coverage),
        }
    }

    /// Whether the finding may be read as "the finite space agreed". Only one variant can.
    pub fn is_agreement(&self) -> bool {
        matches!(self, Finding::AgreementWithinBounds(_))
    }
}

#[allow(clippy::too_many_arguments)]
fn make_difference(
    db: &Database,
    l: Relation,
    r: Relation,
    origin: Origin,
    ordinal: usize,
    kind: DifferenceKind,
    assumed: &[Premise],
    coverage: &Coverage,
) -> Difference {
    let (only_left, only_right) = exact_bag_difference(&l.rows, &r.rows);
    Difference {
        database: db.clone(),
        left: l,
        right: r,
        only_left,
        only_right,
        origin,
        ordinal,
        kind,
        assumed: assumed.to_vec(),
        coverage: coverage.clone(),
    }
}

impl Space {
    /// Search for a database on which `left` and `right` differ, skipping databases that violate
    /// any `assumed` premise (they are counted, not compared). A failure on one database is counted
    /// and the search goes on: it never hides a later difference and never counts as agreement.
    pub fn find_difference(&self, left: &str, right: &str, assumed: &[Premise]) -> Finding {
        let started = Instant::now();
        let mut cov = Coverage::default();
        let mut result: Option<Finding> = None;
        let mut shape_only: Option<Box<Difference>> = None;
        let end = self.walk(&mut |ordinal, origin, db| {
            if cov.examined >= self.bounds.max_cases {
                result = Some(Finding::BoundsReached {
                    bound: Bound::CaseLimit,
                    coverage: cov.clone(),
                });
                return ControlFlow::Break(());
            }
            if started.elapsed() >= self.bounds.max_elapsed {
                result = Some(Finding::BoundsReached {
                    bound: Bound::TimeLimit,
                    coverage: cov.clone(),
                });
                return ControlFlow::Break(());
            }
            cov.examined += 1;
            for p in assumed {
                match premise_state(db, p) {
                    Ok(PremiseState::Holds) => {}
                    Ok(PremiseState::Violated) => {
                        cov.skipped_by_premises += 1;
                        return ControlFlow::Continue(());
                    }
                    Err(EvalError::Unsupported(m)) => {
                        result = Some(Finding::Unsupported {
                            reason: format!("premise {}: {m}", p.id),
                            coverage: cov.clone(),
                        });
                        return ControlFlow::Break(());
                    }
                    Err(EvalError::Runtime(m)) => {
                        // the premise cannot be decided here, so the database cannot be compared
                        cov.runtime_errors += 1;
                        cov.first_error.get_or_insert(DatabaseError {
                            ordinal,
                            origin,
                            during: format!("premise {}", p.id),
                            message: m,
                        });
                        return ControlFlow::Continue(());
                    }
                }
            }
            match run_pair(db, left, right) {
                Pair::Refused(m) => {
                    result = Some(Finding::Unsupported {
                        reason: format!("a query: {m}"),
                        coverage: cov.clone(),
                    });
                    ControlFlow::Break(())
                }
                Pair::Failed { left: l, right: r } => {
                    cov.runtime_errors += 1;
                    if l.is_some() != r.is_some() {
                        cov.one_sided_errors += 1;
                    }
                    let message = match (l, r) {
                        (Some(a), Some(b)) if a != b => format!("left: {a}; right: {b}"),
                        (Some(a), Some(_)) => a,
                        (Some(a), None) => format!("left only: {a}"),
                        (None, Some(b)) => format!("right only: {b}"),
                        (None, None) => String::new(),
                    };
                    cov.first_error.get_or_insert(DatabaseError {
                        ordinal,
                        origin,
                        during: "a query".into(),
                        message,
                    });
                    ControlFlow::Continue(())
                }
                Pair::Ran(l, r) => match classify(&l, &r) {
                    Err(m) => {
                        cov.unsupported_databases += 1;
                        cov.first_unsupported.get_or_insert(DatabaseError {
                            ordinal,
                            origin,
                            during: "result comparison".into(),
                            message: m,
                        });
                        ControlFlow::Continue(())
                    }
                    Ok(kind) => {
                        cov.compared += 1;
                        if matches!(origin, Origin::Seed(_)) {
                            cov.seeds_compared += 1;
                        }
                        match kind {
                            None => ControlFlow::Continue(()),
                            Some(DifferenceKind::Rows) => {
                                let d = make_difference(
                                    db,
                                    l,
                                    r,
                                    origin,
                                    ordinal,
                                    DifferenceKind::Rows,
                                    assumed,
                                    &cov,
                                );
                                result = Some(Finding::Difference(Box::new(d)));
                                ControlFlow::Break(())
                            }
                            Some(shape) => {
                                cov.shape_only_differences += 1;
                                if shape_only.is_none() {
                                    shape_only = Some(Box::new(make_difference(
                                        db, l, r, origin, ordinal, shape, assumed, &cov,
                                    )));
                                }
                                ControlFlow::Continue(())
                            }
                        }
                    }
                },
            }
        });
        match (result, end) {
            (Some(f), _) => f,
            (None, WalkEnd::Complete) => finish(cov, shape_only),
            (None, _) => Finding::BoundsReached {
                bound: Bound::CaseLimit,
                coverage: cov,
            },
        }
    }
}

/// The finding of a walk that covered the whole space without a row difference. Anything that was
/// not compared is reported before agreement may be said.
fn finish(cov: Coverage, shape_only: Option<Box<Difference>>) -> Finding {
    if let Some(e) = cov.first_error.clone() {
        let message = format!(
            "{} of {} databases failed at run time ({} on one side only); {} compared; first failure \
             on database #{} ({:?}) in {}: {}",
            cov.runtime_errors,
            cov.examined,
            cov.one_sided_errors,
            cov.compared,
            e.ordinal,
            e.origin,
            e.during,
            e.message
        );
        return Finding::Failed {
            message,
            coverage: cov,
        };
    }
    if let Some(e) = cov.first_unsupported.clone() {
        let reason = format!(
            "{} of {} databases could not be compared faithfully; first on database #{}: {}",
            cov.unsupported_databases, cov.examined, e.ordinal, e.message
        );
        return Finding::Unsupported {
            reason,
            coverage: cov,
        };
    }
    if cov.compared == 0 {
        return Finding::NoComparisons(cov);
    }
    match shape_only {
        Some(first) => Finding::ShapeOnlyDifference {
            first,
            coverage: cov,
        },
        None => Finding::AgreementWithinBounds(cov),
    }
}

// ---------------------------------------------------------------------------------------------
// shrinking
// ---------------------------------------------------------------------------------------------

/// Premises a shrunk database must keep besides the assumed ones: `holds` stay true, `violates`
/// stay false (the dropped premise a witness is meant to show).
#[derive(Debug, Clone, Default)]
pub struct Preserve {
    pub holds: Vec<Premise>,
    pub violates: Vec<Premise>,
}

#[derive(Debug, Clone, Copy)]
pub struct ShrinkBounds {
    /// Evaluations of the property (each runs both queries and every premise).
    pub max_evaluations: usize,
    pub max_elapsed: Duration,
}

impl Default for ShrinkBounds {
    fn default() -> Self {
        ShrinkBounds {
            max_evaluations: 2_000,
            max_elapsed: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Shrunk {
    pub database: Database,
    pub left: Relation,
    pub right: Relation,
    pub evaluations: usize,
    pub rows_removed: usize,
    pub cells_simplified: usize,
    /// Nothing smaller was missed: a full pass found no single row removal and no single cell
    /// replacement (by an earlier pool value) that keeps the property. `false` when a bound hit.
    pub one_minimal: bool,
    pub stopped_by: Option<Bound>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShrinkError {
    /// The starting database does not have the property (no row difference, or a premise is wrong).
    NotReproducible(String),
    /// The starting database does not fit the space (tables, columns, row widths, types, pools).
    Malformed(String),
    /// A premise is required to hold and to be violated at once.
    Contradictory(String),
}

impl Space {
    fn pool_position(&self, table: &str, col: usize, v: &Value) -> Option<usize> {
        let key = exact_key(v);
        let t = self.tables.iter().find(|t| t.name == table)?;
        t.columns
            .get(col)?
            .pool
            .iter()
            .position(|p| exact_key(p) == key)
    }

    /// Whether `db` is a database of this space: exactly its tables and columns, rows of the right
    /// width, and every cell a value of its column's pool. Messages name tables, columns and row
    /// numbers, never values.
    pub fn validate_database(&self, db: &Database) -> Result<(), String> {
        if db.tables.len() != self.tables.len() {
            return Err(format!(
                "the database has {} tables, the space {}",
                db.tables.len(),
                self.tables.len()
            ));
        }
        for shape in &self.tables {
            let Some(table) = db.tables.get(&shape.name) else {
                return Err(format!("table {} is missing", shape.name));
            };
            let names: Vec<&String> = shape.columns.iter().map(|c| &c.name).collect();
            if table.columns.iter().ne(names.iter().copied()) {
                return Err(format!("table {} has the wrong columns", shape.name));
            }
            for (ri, row) in table.rows.iter().enumerate() {
                if row.len() != shape.columns.len() {
                    return Err(format!(
                        "table {} row {} has {} cells, expected {}",
                        shape.name,
                        ri + 1,
                        row.len(),
                        shape.columns.len()
                    ));
                }
                for (c, v) in shape.columns.iter().zip(row) {
                    if !value_has_type(v, c.ty) {
                        return Err(format!(
                            "table {} row {} column {} holds a value of the wrong type",
                            shape.name,
                            ri + 1,
                            c.name
                        ));
                    }
                    let key = exact_key(v);
                    if !c
                        .pool
                        .iter()
                        .chain(&c.seed_values())
                        .any(|p| exact_key(p) == key)
                    {
                        return Err(format!(
                            "table {} row {} column {} holds a value outside the column pool",
                            shape.name,
                            ri + 1,
                            c.name
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Shrink the database of a [`Difference`] keeping the premises its search assumed.
    pub fn shrink_difference(
        &self,
        left: &str,
        right: &str,
        found: &Difference,
        keep: &Preserve,
        bounds: &ShrinkBounds,
    ) -> Result<Shrunk, ShrinkError> {
        self.shrink(left, right, &found.database, &found.assumed, keep, bounds)
    }

    /// Shrink `start` while both queries run, still differ in their rows, every `assumed` premise
    /// (the ones the search ran under) and every `keep.holds` premise stay true and every
    /// `keep.violates` premise stays false. A start that does not fit the space is `Malformed`, one
    /// that lacks the property is `NotReproducible`; neither panics.
    pub fn shrink(
        &self,
        left: &str,
        right: &str,
        start: &Database,
        assumed: &[Premise],
        keep: &Preserve,
        bounds: &ShrinkBounds,
    ) -> Result<Shrunk, ShrinkError> {
        self.validate_database(start)
            .map_err(ShrinkError::Malformed)?;
        let must_hold: Vec<&Premise> = assumed.iter().chain(&keep.holds).collect();
        for v in &keep.violates {
            if let Some(h) = must_hold
                .iter()
                .find(|h| h.id == v.id || h.violation_sql == v.violation_sql)
            {
                return Err(ShrinkError::Contradictory(h.id.clone()));
            }
        }
        let started = Instant::now();
        let mut evaluations = 0usize;
        let mut stopped_by = None;
        let property =
            |db: &Database, evaluations: &mut usize| -> Result<(Relation, Relation), String> {
                *evaluations += 1;
                for p in &must_hold {
                    if premise_state(db, p) != Ok(PremiseState::Holds) {
                        return Err(format!("premise {} does not hold", p.id));
                    }
                }
                for p in &keep.violates {
                    if premise_state(db, p) != Ok(PremiseState::Violated) {
                        return Err(format!("premise {} is not violated", p.id));
                    }
                }
                rows_difference(db, left, right)
                    .ok_or_else(|| "the queries do not differ in their rows".to_string())
            };
        let (mut cur_l, mut cur_r) = match property(start, &mut evaluations) {
            Ok(p) => p,
            Err(why) => {
                return Err(ShrinkError::NotReproducible(format!(
                    "the starting database must differ in rows, satisfy the assumed and `holds` \
                     premises and violate `violates`: {why}"
                )))
            }
        };
        let mut cur = start.clone();
        let (mut rows_removed, mut cells_simplified) = (0, 0);
        let out_of_budget = |evaluations: usize| -> Option<Bound> {
            if evaluations >= bounds.max_evaluations {
                Some(Bound::CaseLimit)
            } else if started.elapsed() >= bounds.max_elapsed {
                Some(Bound::TimeLimit)
            } else {
                None
            }
        };
        'outer: loop {
            let mut progressed = false;
            // 1. drop rows, last first
            let names: Vec<String> = cur.tables.keys().cloned().collect();
            for name in &names {
                let mut i = cur.tables[name].rows.len();
                while i > 0 {
                    i -= 1;
                    if let Some(b) = out_of_budget(evaluations) {
                        stopped_by = Some(b);
                        break 'outer;
                    }
                    let mut cand = cur.clone();
                    cand.tables.get_mut(name).expect("table").rows.remove(i);
                    if let Ok((l, r)) = property(&cand, &mut evaluations) {
                        cur = cand;
                        (cur_l, cur_r) = (l, r);
                        rows_removed += 1;
                        progressed = true;
                    }
                }
            }
            // 2. replace cells by an earlier pool value (the database was validated: every table,
            //    row width and value is known to the space)
            for name in &names {
                let shape = self
                    .tables
                    .iter()
                    .find(|t| &t.name == name)
                    .expect("validated table");
                for ri in 0..cur.tables[name].rows.len() {
                    for ci in 0..shape.columns.len() {
                        let here = cur.tables[name].rows[ri][ci].clone();
                        let limit = self
                            .pool_position(name, ci, &here)
                            .unwrap_or(shape.columns[ci].pool.len());
                        for v in shape.columns[ci].pool.iter().take(limit) {
                            if let Some(b) = out_of_budget(evaluations) {
                                stopped_by = Some(b);
                                break 'outer;
                            }
                            let mut cand = cur.clone();
                            cand.tables.get_mut(name).expect("table").rows[ri][ci] = v.clone();
                            if let Ok((l, r)) = property(&cand, &mut evaluations) {
                                cur = cand;
                                (cur_l, cur_r) = (l, r);
                                cells_simplified += 1;
                                progressed = true;
                                break;
                            }
                        }
                    }
                }
            }
            if !progressed {
                break;
            }
        }
        debug_assert!(total_rows(&cur) <= total_rows(start));
        Ok(Shrunk {
            database: cur,
            left: cur_l,
            right: cur_r,
            evaluations,
            rows_removed,
            cells_simplified,
            one_minimal: stopped_by.is_none(),
            stopped_by,
        })
    }
}

fn total_rows(db: &Database) -> usize {
    db.tables.values().map(|t| t.rows.len()).sum()
}

// ---------------------------------------------------------------------------------------------
// replay: SQL fixture and witness JSON
// ---------------------------------------------------------------------------------------------

/// A self-contained, re-executable record of one database and what two queries return on it.
/// Tables are kept in name order and rows in a canonical order, so equal bags give equal records.
#[derive(Debug, Clone)]
pub struct Replay {
    /// `(table, [(column, BigQuery type)])`, tables by name, columns in declaration order.
    pub schema: Vec<(String, Vec<(String, String)>)>,
    pub tables: Vec<(String, Vec<Vec<Value>>)>,
    pub left_sql: String,
    pub right_sql: String,
    /// The result column names of each side (not part of the #93 witness shape).
    pub left_columns: Vec<String>,
    pub right_columns: Vec<String>,
    /// Result rows as JSON (the witness encoding), in a canonical order.
    pub left_bag: Vec<Vec<Json>>,
    pub right_bag: Vec<Vec<Json>>,
    /// How the two results compare on this database: `None` when they are the same.
    pub difference: Option<DifferenceKind>,
    /// Each premise with the state it has on this database.
    pub premises: Vec<(Premise, PremiseState)>,
    /// Free text: how the database was found (origin, shrinking).
    pub note: String,
}

fn json_key(r: &[Json]) -> String {
    Json::Array(r.to_vec()).to_string()
}

/// Result rows as JSON rows in canonical (sorted) order.
fn json_bag(rows: &[Vec<Value>]) -> Vec<Vec<Json>> {
    sorted_bag(
        rows.iter()
            .map(|r| r.iter().map(Value::to_json).collect())
            .collect(),
    )
}

fn sorted_bag(mut rows: Vec<Vec<Json>>) -> Vec<Vec<Json>> {
    rows.sort_by_key(|r| json_key(r));
    rows
}

fn claim_name(d: Option<DifferenceKind>) -> &'static str {
    match d {
        None => "no_difference_on_this_database",
        Some(DifferenceKind::Rows) => "checked_difference",
        Some(DifferenceKind::ColumnNames) => "shape_only_column_names",
        Some(DifferenceKind::ValueTypes) => "shape_only_value_types",
    }
}

fn claim_from_name(name: &str) -> Option<Option<DifferenceKind>> {
    Some(match name {
        "no_difference_on_this_database" => None,
        "checked_difference" => Some(DifferenceKind::Rows),
        "shape_only_column_names" => Some(DifferenceKind::ColumnNames),
        "shape_only_value_types" => Some(DifferenceKind::ValueTypes),
        _ => return None,
    })
}

/// `CREATE TEMP TABLE` and `INSERT` statements (BigQuery scripting) for a schema and its rows.
fn setup_script(
    schema: &[(String, Vec<(String, String)>)],
    tables: &[(String, Vec<Vec<Value>>)],
) -> String {
    let mut out = String::new();
    for ((name, cols), (_, rows)) in schema.iter().zip(tables) {
        let defs: Vec<String> = cols.iter().map(|(c, t)| format!("{c} {t}")).collect();
        out.push_str(&format!(
            "CREATE TEMP TABLE {name} ({});\n",
            defs.join(", ")
        ));
        if !rows.is_empty() {
            let values: Vec<String> = rows
                .iter()
                .map(|r| {
                    format!(
                        "({})",
                        r.iter().map(Value::to_sql).collect::<Vec<_>>().join(", ")
                    )
                })
                .collect();
            out.push_str(&format!(
                "INSERT INTO {name} VALUES {};\n",
                values.join(", ")
            ));
        }
    }
    out
}

impl Replay {
    /// Execute both queries and every premise on `db` and record the outcome. `db` must be a
    /// database of `space`; both queries must run and their results must be comparable.
    pub fn capture(
        space: &Space,
        left: &str,
        right: &str,
        db: &Database,
        premises: &[Premise],
        note: &str,
    ) -> Result<Replay, String> {
        space.validate_database(db)?;
        let (l, r) = match run_pair(db, left, right) {
            Pair::Ran(l, r) => (l, r),
            Pair::Refused(m) => return Err(format!("unsupported by the evaluator: {m}")),
            Pair::Failed { left: a, right: b } => {
                return Err(format!(
                    "a query failed at run time (left: {a:?}, right: {b:?})"
                ))
            }
        };
        let difference = classify(&l, &r)?;
        let mut states = Vec::new();
        for p in premises {
            if states.iter().any(|(q, _): &(Premise, _)| q.id == p.id) {
                return Err(format!("premise id {} is used twice", p.id));
            }
            states.push((
                p.clone(),
                premise_state(db, p).map_err(|e| format!("premise {}: {e}", p.id))?,
            ));
        }
        let mut order: Vec<&TableShape> = space.tables.iter().collect();
        order.sort_by(|a, b| a.name.cmp(&b.name));
        let mut schema = Vec::new();
        let mut tables = Vec::new();
        for t in order {
            schema.push((
                t.name.clone(),
                t.columns
                    .iter()
                    .map(|c| (c.name.clone(), c.ty.bigquery_name().to_string()))
                    .collect(),
            ));
            let mut rows = db.tables[&t.name].rows.clone();
            rows.sort_by_key(|r| exact_row_key(r));
            tables.push((t.name.clone(), rows));
        }
        Ok(Replay {
            schema,
            tables,
            left_sql: left.into(),
            right_sql: right.into(),
            left_columns: l.columns.clone(),
            right_columns: r.columns.clone(),
            left_bag: json_bag(&l.rows),
            right_bag: json_bag(&r.rows),
            difference,
            premises: states,
            note: note.into(),
        })
    }

    /// A checked difference of rows (not merely of column names or types).
    pub fn is_difference(&self) -> bool {
        self.difference == Some(DifferenceKind::Rows)
    }

    pub fn database(&self) -> Database {
        let mut db = Database::new();
        for ((name, cols), (_, rows)) in self.schema.iter().zip(&self.tables) {
            db.insert(
                name,
                Table {
                    columns: cols.iter().map(|(c, _)| c.clone()).collect(),
                    rows: rows.clone(),
                },
            );
        }
        db
    }

    /// `CREATE TEMP TABLE` and `INSERT` statements (BigQuery scripting) that rebuild the database.
    pub fn setup_sql(&self) -> String {
        setup_script(&self.schema, &self.tables)
    }

    /// Exactly the witness shape of the #93 fixtures: `tables` maps a table to an array of row
    /// objects; `left_bag` and `right_bag` are arrays of row arrays (order is irrelevant).
    pub fn to_witness_json(&self) -> Json {
        let mut tables = Map::new();
        for ((name, cols), (_, rows)) in self.schema.iter().zip(&self.tables) {
            let objs: Vec<Json> = rows
                .iter()
                .map(|r| {
                    let mut o = Map::new();
                    for ((c, _), v) in cols.iter().zip(r) {
                        o.insert(c.clone(), v.to_json());
                    }
                    Json::Object(o)
                })
                .collect();
            tables.insert(name.clone(), Json::Array(objs));
        }
        json!({
            "tables": tables,
            "left_bag": bag_json(&self.left_bag),
            "right_bag": bag_json(&self.right_bag),
        })
    }

    /// The witness plus everything needed to replay it: schema, both queries and their column names,
    /// `setup_sql` and the state of each premise. The `witness` member is
    /// [`Replay::to_witness_json`]; `claim` says what the record shows (a row difference, a
    /// shape-only difference or no difference).
    pub fn to_replay_json(&self) -> Json {
        let schema: Map<String, Json> = self
            .schema
            .iter()
            .map(|(t, cols)| {
                (
                    t.clone(),
                    Json::Array(
                        cols.iter()
                            .map(|(c, ty)| json!({"name": c, "type": ty}))
                            .collect(),
                    ),
                )
            })
            .collect();
        let premises: Vec<Json> = self
            .premises
            .iter()
            .map(|(p, s)| {
                json!({
                    "id": p.id,
                    "description": p.description,
                    "violation_sql": p.violation_sql,
                    "state": match s { PremiseState::Holds => "holds", PremiseState::Violated => "violated" },
                })
            })
            .collect();
        json!({
            "format": REPLAY_FORMAT,
            "claim": claim_name(self.difference),
            "note": self.note,
            "left_sql": self.left_sql,
            "right_sql": self.right_sql,
            "left_columns": self.left_columns,
            "right_columns": self.right_columns,
            "schema": schema,
            "setup_sql": self.setup_sql(),
            "premises": premises,
            "witness": self.to_witness_json(),
        })
    }

    /// Parse a stored record strictly: the format and every key must be exactly the expected ones,
    /// the schema and rows must agree with each other, the witness tables must be the schema's
    /// tables, and `setup_sql` must be the setup of that schema and those rows. Anything else is an
    /// `Err`, never a panic. Row and bag order do not matter.
    pub fn from_replay_json(doc: &Json) -> Result<Replay, String> {
        let top = expect_object(
            doc,
            "replay",
            &[
                "format",
                "claim",
                "note",
                "left_sql",
                "right_sql",
                "left_columns",
                "right_columns",
                "schema",
                "setup_sql",
                "premises",
                "witness",
            ],
        )?;
        if top["format"] != REPLAY_FORMAT {
            return Err("unknown replay format".into());
        }
        let text = |key: &str| -> Result<String, String> {
            top[key]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{key} must be a string"))
        };
        let names = |key: &str| -> Result<Vec<String>, String> {
            top[key]
                .as_array()
                .ok_or_else(|| format!("{key} must be an array"))?
                .iter()
                .map(|n| {
                    n.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("{key} must hold strings"))
                })
                .collect()
        };
        let difference = claim_from_name(&text("claim")?).ok_or("unknown claim")?;

        let schema_obj = top["schema"]
            .as_object()
            .ok_or("schema must be an object")?;
        let witness = expect_object(
            &top["witness"],
            "witness",
            &["tables", "left_bag", "right_bag"],
        )?;
        let witness_tables = witness["tables"]
            .as_object()
            .ok_or("witness tables must be an object")?;
        let mut witness_names: Vec<&String> = witness_tables.keys().collect();
        let mut schema_names: Vec<&String> = schema_obj.keys().collect();
        witness_names.sort();
        schema_names.sort();
        if witness_names != schema_names {
            return Err("the witness tables are not the schema tables".into());
        }
        let mut schema = Vec::new();
        let mut tables = Vec::new();
        for (name, cols) in schema_obj {
            let cols: Vec<(String, String)> = cols
                .as_array()
                .ok_or("schema columns must be an array")?
                .iter()
                .map(|c| {
                    let o = expect_object(c, "schema column", &["name", "type"])?;
                    Ok((
                        o["name"].as_str().ok_or("column name")?.to_string(),
                        o["type"].as_str().ok_or("column type")?.to_string(),
                    ))
                })
                .collect::<Result<_, String>>()?;
            let objs = witness_tables[name]
                .as_array()
                .ok_or("witness table must be an array")?;
            let mut rows = Vec::new();
            for o in objs {
                let keys: Vec<&str> = cols.iter().map(|(c, _)| c.as_str()).collect();
                let o = expect_object(o, "witness row", &keys)?;
                rows.push(
                    cols.iter()
                        .map(|(c, ty)| value_from_json(ty, &o[c.as_str()]))
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            rows.sort_by_key(|r| exact_row_key(r));
            tables.push((name.clone(), rows));
            schema.push((name.clone(), cols));
        }
        // canonical order: by table name (the JSON map's own order is not part of the record)
        let mut both: Vec<_> = schema.into_iter().zip(tables).collect();
        both.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
        let (schema, tables): (Vec<_>, Vec<_>) = both.into_iter().unzip();

        let bag = |key: &str| -> Result<Vec<Vec<Json>>, String> {
            Ok(sorted_bag(
                witness[key]
                    .as_array()
                    .ok_or_else(|| format!("witness {key} must be an array"))?
                    .iter()
                    .map(|r| {
                        r.as_array()
                            .cloned()
                            .ok_or_else(|| format!("witness {key} rows must be arrays"))
                    })
                    .collect::<Result<_, _>>()?,
            ))
        };
        let mut premises = Vec::new();
        for p in top["premises"]
            .as_array()
            .ok_or("premises must be an array")?
        {
            let o = expect_object(
                p,
                "premise",
                &["id", "description", "violation_sql", "state"],
            )?;
            let state = match o["state"].as_str() {
                Some("holds") => PremiseState::Holds,
                Some("violated") => PremiseState::Violated,
                _ => return Err("premise state must be \"holds\" or \"violated\"".into()),
            };
            premises.push((
                Premise::new(
                    o["id"].as_str().ok_or("premise id")?,
                    o["description"].as_str().ok_or("premise description")?,
                    o["violation_sql"].as_str().ok_or("premise sql")?,
                ),
                state,
            ));
        }
        let replay = Replay {
            schema,
            tables,
            left_sql: text("left_sql")?,
            right_sql: text("right_sql")?,
            left_columns: names("left_columns")?,
            right_columns: names("right_columns")?,
            left_bag: bag("left_bag")?,
            right_bag: bag("right_bag")?,
            difference,
            premises,
            note: text("note")?,
        };
        replay.check_structure()?;
        if text("setup_sql")? != replay.setup_sql() {
            return Err("setup_sql is not the setup of the schema and witness tables".into());
        }
        Ok(replay)
    }

    /// The record is internally consistent: identifiers safe for SQL, canonical types, rows as wide
    /// as their table with values of the column type, bag rows as wide as their result.
    fn check_structure(&self) -> Result<(), String> {
        if self.schema.len() != self.tables.len() || self.schema.is_empty() {
            return Err("the schema and the tables do not match".into());
        }
        let mut seen = BTreeSet::new();
        for ((name, cols), (tname, rows)) in self.schema.iter().zip(&self.tables) {
            if name != tname || !is_identifier(name) || !seen.insert(name.clone()) {
                return Err(format!("bad or repeated table name {name}"));
            }
            if cols.is_empty() {
                return Err(format!("table {name} has no columns"));
            }
            let mut types = Vec::new();
            let mut col_names = BTreeSet::new();
            for (c, ty) in cols {
                let parsed = ColType::from_bigquery(ty).filter(|t| t.bigquery_name() == ty);
                match parsed {
                    Some(t) if is_identifier(c) && col_names.insert(c.clone()) => types.push(t),
                    _ => return Err(format!("table {name} has a bad column {c} or type {ty}")),
                }
            }
            for row in rows {
                if row.len() != types.len()
                    || row.iter().zip(&types).any(|(v, t)| !value_has_type(v, *t))
                {
                    return Err(format!(
                        "table {name} holds a row that does not fit its schema"
                    ));
                }
            }
        }
        let mut ids = BTreeSet::new();
        if !self.premises.iter().all(|(p, _)| ids.insert(p.id.clone())) {
            return Err("a premise id is used twice".into());
        }
        for (side, bag, cols) in [
            ("left", &self.left_bag, &self.left_columns),
            ("right", &self.right_bag, &self.right_columns),
        ] {
            if bag.iter().any(|r| r.len() != cols.len()) {
                return Err(format!(
                    "a {side} bag row is not as wide as the {side} columns"
                ));
            }
        }
        Ok(())
    }

    /// Re-execute the record: both queries must return the recorded bags (in any order, with their
    /// multiplicities) and column names, the results must compare as the claim says and every
    /// premise must have the recorded state. A stale or hand-edited record fails here.
    pub fn verify(&self) -> Result<(), String> {
        self.check_structure()?;
        let db = self.database();
        let (l, r) = match run_pair(&db, &self.left_sql, &self.right_sql) {
            Pair::Ran(l, r) => (l, r),
            Pair::Refused(m) => return Err(format!("unsupported by the evaluator: {m}")),
            Pair::Failed { left, right } => {
                return Err(format!(
                    "a query failed at run time (left: {left:?}, right: {right:?})"
                ))
            }
        };
        for (side, got, expected, columns) in [
            ("left", &l, &self.left_bag, &self.left_columns),
            ("right", &r, &self.right_bag, &self.right_columns),
        ] {
            if got.columns != *columns {
                return Err(format!("the {side} columns changed: now {:?}", got.columns));
            }
            if json_bag(&got.rows) != sorted_bag(expected.clone()) {
                return Err(format!("the {side} bag changed: now {:?}", got.rows));
            }
        }
        let now = classify(&l, &r)?;
        if now != self.difference {
            return Err(format!("the claim changed: it is now {}", claim_name(now)));
        }
        for (p, expected) in &self.premises {
            let got = premise_state(&db, p).map_err(|e| format!("premise {}: {e}", p.id))?;
            if got != *expected {
                return Err(format!("premise {} is now {got:?}", p.id));
            }
        }
        Ok(())
    }
}

fn bag_json(rows: &[Vec<Json>]) -> Json {
    Json::Array(rows.iter().map(|r| Json::Array(r.clone())).collect())
}

/// `v` as an object whose keys are exactly `keys`: unknown and missing keys are errors.
fn expect_object<'a>(
    v: &'a Json,
    what: &str,
    keys: &[&str],
) -> Result<&'a Map<String, Json>, String> {
    let o = v
        .as_object()
        .ok_or_else(|| format!("{what} must be an object"))?;
    if let Some(k) = o.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(format!("{what} has an unknown key {k:?}"));
    }
    if let Some(k) = keys.iter().find(|k| !o.contains_key(**k)) {
        return Err(format!("{what} is missing the key {k:?}"));
    }
    Ok(o)
}

/// A value read from a typed table column.
fn value_from_json(ty: &str, v: &Json) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let bad = || format!("a cell is not a {ty}");
    Ok(
        match ColType::from_bigquery(ty).ok_or_else(|| format!("type {ty}"))? {
            ColType::Int => Value::Int(v.as_i64().ok_or_else(bad)?),
            ColType::Float => match v.as_str() {
                Some("NaN") => Value::Float(f64::NAN),
                Some("inf") => Value::Float(f64::INFINITY),
                Some("-inf") => Value::Float(f64::NEG_INFINITY),
                Some(_) => return Err(bad()),
                None => Value::Float(v.as_f64().ok_or_else(bad)?),
            },
            ColType::Numeric => {
                Value::Numeric(v.as_str().ok_or_else(bad)?.parse().map_err(|_| bad())?)
            }
            ColType::Str => Value::Str(v.as_str().ok_or_else(bad)?.to_string()),
            ColType::Bool => Value::Bool(v.as_bool().ok_or_else(bad)?),
            ColType::Date => Value::Date(parse_date(v.as_str().ok_or_else(bad)?).ok_or_else(bad)?),
            _ => return Err(bad()),
        },
    )
}
