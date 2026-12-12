//! Bounded generation and shrinking of tiny databases for rule testing (issue #98).
//!
//! Read `README.md` next to this file first. A [`Space`] declares tables, per-column value pools and
//! [`Bounds`]. [`Space::find_difference`] enumerates its databases smallest first (seed cases for
//! ties, collation and precision, then every bag of up to `max_rows_per_table` rows), runs two
//! queries on each with the in-repo evaluator and returns a [`Finding`] that never says "proved":
//!
//! * [`Finding::Difference`]: both queries ran on one database and the result bags differ. This is a
//!   checked fact (a counterexample) about the evaluator's semantics.
//! * [`Finding::AgreementWithinBounds`]: every database of the finite space agreed. Evidence only.
//! * [`Finding::BoundsReached`]: the case or time bound stopped the search first. Evidence only.
//! * [`Finding::Unsupported`]: the evaluator refused something (collation, windows, a function...).
//!   Nothing was learned about the rule.
//!
//! [`Space::shrink`] reduces a difference to a one-minimal database that still differs while keeping
//! chosen premises true (and others false). [`Replay`] exports the result as a SQL fixture and as the
//! witness JSON `{tables, left_bag, right_bag}` that #93 fixtures use, and re-executes it.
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

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use kumosql_prover::eval::{
    bag_difference, evaluate_sql, same_bag, Database, EvalError, Relation, Table,
};
use kumosql_prover::value::parse_date;
use kumosql_prover::{ColType, Value};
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
    EmptyPool { table: String, column: String },
    DomainTooLarge { table: String, size: usize },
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
        for t in &tables {
            if t.columns.is_empty() {
                return Err(SpaceError::EmptyTable(t.name.clone()));
            }
            let mut size = 1usize;
            for c in &t.columns {
                if c.pool.is_empty() {
                    return Err(SpaceError::EmptyPool {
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
// comparing two queries
// ---------------------------------------------------------------------------------------------

/// What was examined before a search ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Databases on which both queries ran and were compared.
    pub compared: usize,
    /// Databases that violated an assumed premise and were not compared.
    pub skipped_by_premises: usize,
    /// Seed databases among the compared ones.
    pub seeds_compared: usize,
}

/// A database on which both queries ran and the result bags differ.
#[derive(Debug, Clone)]
pub struct Difference {
    pub database: Database,
    pub left: Relation,
    pub right: Relation,
    pub only_left: Vec<Vec<Value>>,
    pub only_right: Vec<Vec<Value>>,
    pub origin: Origin,
    pub ordinal: usize,
}

/// The outcome of a bounded search. There is deliberately no "proved" variant.
#[derive(Debug, Clone)]
pub enum Finding {
    /// A checked difference: a replayable counterexample.
    Difference(Box<Difference>),
    /// The whole finite space agreed. This is evidence, never a proof: the rule may fail on a
    /// larger database, other values or semantics the evaluator does not model.
    AgreementWithinBounds(Coverage),
    /// A bound stopped the search before the space was covered; nothing differed so far.
    BoundsReached { bound: Bound, coverage: Coverage },
    /// The evaluator refused the queries or a premise; the rule was not tested.
    Unsupported { reason: String, coverage: Coverage },
    /// A query failed at run time (not a refusal): a defect of the case, not a finding.
    Failed { message: String, coverage: Coverage },
}

impl Finding {
    pub fn difference(&self) -> Option<&Difference> {
        match self {
            Finding::Difference(d) => Some(d),
            _ => None,
        }
    }

    pub fn coverage(&self) -> Option<&Coverage> {
        match self {
            Finding::Difference(_) => None,
            Finding::AgreementWithinBounds(c) => Some(c),
            Finding::BoundsReached { coverage, .. }
            | Finding::Unsupported { coverage, .. }
            | Finding::Failed { coverage, .. } => Some(coverage),
        }
    }
}

/// Run both queries on a database; `Ok(None)` when they agree as bags.
fn compare(
    db: &Database,
    left: &str,
    right: &str,
) -> Result<Option<(Relation, Relation)>, EvalError> {
    let l = evaluate_sql(left, db)?;
    let r = evaluate_sql(right, db)?;
    Ok(if same_bag(&l, &r) { None } else { Some((l, r)) })
}

impl Space {
    /// Search for a database on which `left` and `right` differ, skipping databases that violate
    /// any `assumed` premise (they are counted, not compared).
    pub fn find_difference(&self, left: &str, right: &str, assumed: &[Premise]) -> Finding {
        let started = Instant::now();
        let mut cov = Coverage::default();
        let mut result: Option<Finding> = None;
        let mut examined = 0usize;
        let end = self.walk(&mut |ordinal, origin, db| {
            if examined >= self.bounds.max_cases {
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
            examined += 1;
            for p in assumed {
                match premise_state(db, p) {
                    Ok(PremiseState::Holds) => {}
                    Ok(PremiseState::Violated) => {
                        cov.skipped_by_premises += 1;
                        return ControlFlow::Continue(());
                    }
                    Err(e) => {
                        result = Some(refusal(e, &cov, &format!("premise {}", p.id)));
                        return ControlFlow::Break(());
                    }
                }
            }
            match compare(db, left, right) {
                Ok(None) => {
                    cov.compared += 1;
                    if matches!(origin, Origin::Seed(_)) {
                        cov.seeds_compared += 1;
                    }
                    ControlFlow::Continue(())
                }
                Ok(Some((l, r))) => {
                    let (only_left, only_right) = bag_difference(&l, &r);
                    result = Some(Finding::Difference(Box::new(Difference {
                        database: db.clone(),
                        left: l,
                        right: r,
                        only_left,
                        only_right,
                        origin,
                        ordinal,
                    })));
                    ControlFlow::Break(())
                }
                Err(e) => {
                    result = Some(refusal(e, &cov, "a query"));
                    ControlFlow::Break(())
                }
            }
        });
        match (result, end) {
            (Some(f), _) => f,
            (None, WalkEnd::Complete) => Finding::AgreementWithinBounds(cov),
            (None, _) => Finding::BoundsReached {
                bound: Bound::CaseLimit,
                coverage: cov,
            },
        }
    }
}

fn refusal(e: EvalError, cov: &Coverage, what: &str) -> Finding {
    match e {
        EvalError::Unsupported(m) => Finding::Unsupported {
            reason: format!("{what}: {m}"),
            coverage: cov.clone(),
        },
        EvalError::Runtime(m) => Finding::Failed {
            message: format!("{what}: {m}"),
            coverage: cov.clone(),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// shrinking
// ---------------------------------------------------------------------------------------------

/// Premises a shrunk database must keep: `holds` stay true, `violates` stay false (the dropped
/// premise a witness is meant to show).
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
    /// The starting database does not have the property (no difference, or a premise is wrong).
    NotReproducible(String),
}

fn total_rows(db: &Database) -> usize {
    db.tables.values().map(|t| t.rows.len()).sum()
}

impl Space {
    fn pool_position(&self, table: &str, col: usize, v: &Value) -> Option<usize> {
        let t = self.tables.iter().find(|t| t.name == table)?;
        t.columns[col]
            .pool
            .iter()
            .position(|p| p.group_key() == v.group_key())
    }

    /// Shrink `start` while both queries run, still differ and `keep` stays true.
    pub fn shrink(
        &self,
        left: &str,
        right: &str,
        start: &Database,
        keep: &Preserve,
        bounds: &ShrinkBounds,
    ) -> Result<Shrunk, ShrinkError> {
        let started = Instant::now();
        let mut evaluations = 0usize;
        let mut stopped_by = None;
        let property = |db: &Database, evaluations: &mut usize| -> Option<(Relation, Relation)> {
            *evaluations += 1;
            for p in &keep.holds {
                if premise_state(db, p) != Ok(PremiseState::Holds) {
                    return None;
                }
            }
            for p in &keep.violates {
                if premise_state(db, p) != Ok(PremiseState::Violated) {
                    return None;
                }
            }
            compare(db, left, right).ok().flatten()
        };
        let Some((mut cur_l, mut cur_r)) = property(start, &mut evaluations) else {
            return Err(ShrinkError::NotReproducible(
                "the starting database must differ, satisfy `holds` and violate `violates`".into(),
            ));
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
                    if let Some((l, r)) = property(&cand, &mut evaluations) {
                        cur = cand;
                        (cur_l, cur_r) = (l, r);
                        rows_removed += 1;
                        progressed = true;
                    }
                }
            }
            // 2. replace cells by an earlier pool value
            for name in &names {
                for ri in 0..cur.tables[name].rows.len() {
                    for ci in 0..cur.tables[name].columns.len() {
                        let here = cur.tables[name].rows[ri][ci].clone();
                        let limit = self.pool_position(name, ci, &here).unwrap_or(usize::MAX);
                        let pool = &self
                            .tables
                            .iter()
                            .find(|t| &t.name == name)
                            .expect("shape")
                            .columns[ci]
                            .pool;
                        for (pi, v) in pool.iter().enumerate() {
                            if pi >= limit {
                                break;
                            }
                            if let Some(b) = out_of_budget(evaluations) {
                                stopped_by = Some(b);
                                break 'outer;
                            }
                            let mut cand = cur.clone();
                            cand.tables.get_mut(name).expect("table").rows[ri][ci] = v.clone();
                            if let Some((l, r)) = property(&cand, &mut evaluations) {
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

// ---------------------------------------------------------------------------------------------
// replay: SQL fixture and witness JSON
// ---------------------------------------------------------------------------------------------

/// A self-contained, re-executable record of one database and what two queries return on it.
#[derive(Debug, Clone)]
pub struct Replay {
    /// `(table, [(column, BigQuery type)])` in declaration order.
    pub schema: Vec<(String, Vec<(String, String)>)>,
    pub tables: Vec<(String, Vec<Vec<Value>>)>,
    pub left_sql: String,
    pub right_sql: String,
    /// Result rows as JSON (the witness encoding), in a canonical order.
    pub left_bag: Vec<Vec<Json>>,
    pub right_bag: Vec<Vec<Json>>,
    /// The evaluator's verdict on the two bags when the record was made.
    pub differs: bool,
    /// Each premise with the state it has on this database.
    pub premises: Vec<(Premise, PremiseState)>,
    /// Free text: how the database was found (origin, shrinking).
    pub note: String,
}

/// Result rows as JSON rows in canonical (sorted) order.
fn json_bag(rows: &[Vec<Value>]) -> Vec<Vec<Json>> {
    let mut rows: Vec<Vec<Json>> = rows
        .iter()
        .map(|r| r.iter().map(Value::to_json).collect())
        .collect();
    rows.sort_by_key(|r| Json::Array(r.clone()).to_string());
    rows
}

impl Replay {
    /// Execute both queries and every premise on `db` and record the outcome. The record is a
    /// difference exactly when [`Replay::is_difference`] says so.
    pub fn capture(
        space: &Space,
        left: &str,
        right: &str,
        db: &Database,
        premises: &[Premise],
        note: &str,
    ) -> Result<Replay, EvalError> {
        let l = evaluate_sql(left, db)?;
        let r = evaluate_sql(right, db)?;
        let mut states = Vec::new();
        for p in premises {
            states.push((p.clone(), premise_state(db, p)?));
        }
        let mut schema = Vec::new();
        let mut tables = Vec::new();
        for t in &space.tables {
            schema.push((
                t.name.clone(),
                t.columns
                    .iter()
                    .map(|c| (c.name.clone(), c.ty.bigquery_name().to_string()))
                    .collect(),
            ));
            tables.push((
                t.name.clone(),
                db.tables
                    .get(&t.name)
                    .map(|x| x.rows.clone())
                    .unwrap_or_default(),
            ));
        }
        Ok(Replay {
            schema,
            tables,
            left_sql: left.into(),
            right_sql: right.into(),
            left_bag: json_bag(&l.rows),
            right_bag: json_bag(&r.rows),
            differs: !same_bag(&l, &r),
            premises: states,
            note: note.into(),
        })
    }

    pub fn is_difference(&self) -> bool {
        self.differs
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
        let mut out = String::new();
        for ((name, cols), (_, rows)) in self.schema.iter().zip(&self.tables) {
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

    /// The witness plus everything needed to replay it: schema, both queries, `setup_sql` and the
    /// state of each premise. The `witness` member is [`Replay::to_witness_json`].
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
            "claim": if self.is_difference() { "checked_difference" } else { "no_difference_on_this_database" },
            "note": self.note,
            "left_sql": self.left_sql,
            "right_sql": self.right_sql,
            "schema": schema,
            "setup_sql": self.setup_sql(),
            "premises": premises,
            "witness": self.to_witness_json(),
        })
    }

    pub fn from_replay_json(doc: &Json) -> Result<Replay, String> {
        if doc["format"] != REPLAY_FORMAT {
            return Err(format!("unknown replay format {}", doc["format"]));
        }
        let schema_obj = doc["schema"].as_object().ok_or("schema")?;
        let witness = &doc["witness"];
        let mut schema = Vec::new();
        let mut tables = Vec::new();
        for (name, cols) in schema_obj {
            let cols: Vec<(String, String)> = cols
                .as_array()
                .ok_or("schema columns")?
                .iter()
                .map(|c| {
                    Ok((
                        c["name"].as_str().ok_or("column name")?.to_string(),
                        c["type"].as_str().ok_or("column type")?.to_string(),
                    ))
                })
                .collect::<Result<_, &str>>()?;
            let objs = witness["tables"][name].as_array().ok_or("witness table")?;
            let mut rows = Vec::new();
            for o in objs {
                rows.push(
                    cols.iter()
                        .map(|(c, ty)| value_from_json(ty, &o[c.as_str()]))
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            tables.push((name.clone(), rows));
            schema.push((name.clone(), cols));
        }
        let bag = |key: &str| -> Result<Vec<Vec<Json>>, String> {
            witness[key]
                .as_array()
                .ok_or(format!("witness {key}"))?
                .iter()
                .map(|r| r.as_array().cloned().ok_or(format!("{key} row")))
                .collect()
        };
        let mut premises = Vec::new();
        for p in doc["premises"].as_array().ok_or("premises")? {
            let state = match p["state"].as_str() {
                Some("holds") => PremiseState::Holds,
                Some("violated") => PremiseState::Violated,
                other => return Err(format!("premise state {other:?}")),
            };
            premises.push((
                Premise::new(
                    p["id"].as_str().ok_or("premise id")?,
                    p["description"].as_str().ok_or("premise description")?,
                    p["violation_sql"].as_str().ok_or("premise sql")?,
                ),
                state,
            ));
        }
        Ok(Replay {
            schema,
            tables,
            left_sql: doc["left_sql"].as_str().ok_or("left_sql")?.into(),
            right_sql: doc["right_sql"].as_str().ok_or("right_sql")?.into(),
            left_bag: bag("left_bag")?,
            right_bag: bag("right_bag")?,
            differs: match doc["claim"].as_str() {
                Some("checked_difference") => true,
                Some("no_difference_on_this_database") => false,
                other => return Err(format!("claim {other:?}")),
            },
            premises,
            note: doc["note"].as_str().unwrap_or_default().into(),
        })
    }

    /// Re-execute the record: both queries must return the recorded bags and every premise must
    /// have the recorded state. A stale or hand-edited fixture fails here.
    pub fn verify(&self) -> Result<(), String> {
        let db = self.database();
        let mut results = Vec::new();
        for (side, sql, expected) in [
            ("left", &self.left_sql, &self.left_bag),
            ("right", &self.right_sql, &self.right_bag),
        ] {
            let got = evaluate_sql(sql, &db).map_err(|e| format!("{side}: {e}"))?;
            if json_bag(&got.rows) != *expected {
                return Err(format!("the {side} bag changed: now {:?}", got.rows));
            }
            results.push(got);
        }
        if same_bag(&results[0], &results[1]) == self.differs {
            return Err(format!(
                "the claim changed: differs is now {}",
                !self.differs
            ));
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

/// A value read from a typed table column.
fn value_from_json(ty: &str, v: &Json) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let bad = || format!("{v} is not a {ty}");
    Ok(
        match ColType::from_bigquery(ty).ok_or_else(|| format!("type {ty}"))? {
            ColType::Int => Value::Int(v.as_i64().ok_or_else(bad)?),
            ColType::Float => Value::Float(v.as_f64().ok_or_else(bad)?),
            ColType::Numeric => {
                Value::Numeric(v.as_str().ok_or_else(bad)?.parse().map_err(|_| bad())?)
            }
            ColType::Str => Value::Str(v.as_str().ok_or_else(bad)?.to_string()),
            ColType::Bool => Value::Bool(v.as_bool().ok_or_else(bad)?),
            ColType::Date => Value::Date(parse_date(v.as_str().ok_or_else(bad)?).ok_or_else(bad)?),
        },
    )
}
