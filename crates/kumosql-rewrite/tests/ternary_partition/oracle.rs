//! The ternary logic partitioning (TLP) identity and its local oracle.
//!
//! For a deterministic predicate `P` that raises no error, `Q` and
//! `Q WHERE P UNION ALL Q WHERE NOT (P) UNION ALL Q WHERE (P) IS NULL` return the same bag. Both sides run in
//! `kumosql_eval`; no second engine is involved.

use kumosql_eval::{evaluate, group_key, EvalFailure, EvalOptions, EvalResult, Key, Value};
use serde_json::{json, Value as Json};

use super::data::{encode, Db, T_COLUMNS, U_COLUMNS};
use super::expr::{is_null, not, Expr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `FROM t`
    Table,
    /// `FROM t LEFT JOIN u ON t.i = u.k`: padded NULL rows and fan-out duplicates.
    LeftJoin,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Table => "table",
            Source::LeftJoin => "left_join",
        }
    }

    pub fn parse(s: &str) -> Option<Source> {
        [Source::Table, Source::LeftJoin]
            .into_iter()
            .find(|x| x.name() == s)
    }

    pub fn select_list(self) -> String {
        let mut cols: Vec<String> = T_COLUMNS.iter().map(|(c, _)| format!("t.{c}")).collect();
        if self == Source::LeftJoin {
            cols.extend(U_COLUMNS.iter().map(|(c, _)| format!("u.{c}")));
        }
        cols.join(", ")
    }

    pub fn from(self, table: &str) -> String {
        match self {
            Source::Table => format!("{table} AS t"),
            Source::LeftJoin => format!("{table} AS t LEFT JOIN u ON t.i = u.k"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// Bag of rows: `UNION ALL` of the three partitions.
    Where,
    /// `SELECT DISTINCT` against the partitions joined by `UNION DISTINCT`.
    Distinct,
    /// `COUNT(*)` against the `SUM` of the three partition counts.
    Count,
}

impl Variant {
    pub fn name(self) -> &'static str {
        match self {
            Variant::Where => "where",
            Variant::Distinct => "distinct",
            Variant::Count => "count",
        }
    }

    pub fn parse(s: &str) -> Option<Variant> {
        [Variant::Where, Variant::Distinct, Variant::Count]
            .into_iter()
            .find(|x| x.name() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    UnionAll,
    UnionDistinct,
}

impl SetOp {
    pub fn sql(self) -> &'static str {
        match self {
            SetOp::UnionAll => "UNION ALL",
            SetOp::UnionDistinct => "UNION DISTINCT",
        }
    }
}

/// A partitioned query: each branch reads the source filtered by its own predicate.
#[derive(Debug, Clone, PartialEq)]
pub struct Partition {
    pub source: Source,
    pub variant: Variant,
    /// The partitioning predicate `P` the branches were derived from.
    pub pred: Expr,
    pub branches: Vec<Expr>,
    pub set_op: SetOp,
    /// Read `t` through `WITH t0 AS (SELECT * FROM t)`.
    pub cte: bool,
}

impl Partition {
    pub fn tlp(source: Source, variant: Variant, pred: Expr) -> Partition {
        Partition {
            source,
            variant,
            branches: vec![pred.clone(), not(pred.clone()), is_null(pred.clone())],
            pred,
            set_op: if variant == Variant::Distinct {
                SetOp::UnionDistinct
            } else {
                SetOp::UnionAll
            },
            cte: false,
        }
    }

    pub fn sql(&self) -> String {
        let table = if self.cte { "t0" } else { "t" };
        let branch = |filter: &Expr| match self.variant {
            Variant::Count => format!(
                "SELECT COUNT(*) AS c FROM {} WHERE {}",
                self.source.from(table),
                filter.sql()
            ),
            _ => format!(
                "SELECT {} FROM {} WHERE {}",
                self.source.select_list(),
                self.source.from(table),
                filter.sql()
            ),
        };
        let union = self
            .branches
            .iter()
            .map(branch)
            .collect::<Vec<_>>()
            .join(&format!(" {} ", self.set_op.sql()));
        let body = match self.variant {
            Variant::Count => format!("SELECT SUM(c) AS c FROM ({union})"),
            _ => union,
        };
        if self.cte {
            format!("WITH t0 AS (SELECT * FROM t) {body}")
        } else {
            body
        }
    }
}

/// The unpartitioned query `Q`.
pub fn original_sql(source: Source, variant: Variant) -> String {
    match variant {
        Variant::Where => format!("SELECT {} FROM {}", source.select_list(), source.from("t")),
        Variant::Distinct => format!(
            "SELECT DISTINCT {} FROM {}",
            source.select_list(),
            source.from("t")
        ),
        Variant::Count => format!("SELECT COUNT(*) AS c FROM {}", source.from("t")),
    }
}

/// A result as an exact multiset: column types plus rows of GROUP BY keys, sorted. `Key` keeps INT64,
/// FLOAT64 and NUMERIC apart, compares NaN equal to NaN and -0.0 equal to 0.0, as set operations do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bag {
    pub types: Vec<String>,
    pub rows: Vec<Vec<Key>>,
    /// The rows in a stable, typed JSON encoding (for fixtures and messages; synthetic data only).
    pub json: Vec<Json>,
}

impl Bag {
    pub fn of(result: &EvalResult) -> Bag {
        let mut pairs: Vec<(Vec<Key>, Json)> = result
            .rows
            .iter()
            .map(|r| {
                (
                    r.iter().map(group_key).collect(),
                    Json::Array(r.iter().map(encode).collect()),
                )
            })
            .collect();
        pairs.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.to_string().cmp(&b.1.to_string()))
        });
        Bag {
            types: result.columns.iter().map(|(_, t)| t.to_string()).collect(),
            rows: pairs.iter().map(|p| p.0.clone()).collect(),
            json: pairs.into_iter().map(|p| p.1).collect(),
        }
    }

    pub fn to_json(&self) -> Json {
        Json::Array(self.json.clone())
    }
}

/// How one query ran.
#[derive(Debug, Clone, PartialEq)]
pub enum Run {
    /// The bag and the evaluator's reasons for calling the result nondeterministic (empty when it is not).
    Rows(Bag, Vec<String>),
    Runtime(String),
    Analysis(String),
    Unsupported(String),
}

pub fn run(sql: &str, db: &Db) -> Run {
    match evaluate(sql, &db.database(), &EvalOptions::default()) {
        Ok(r) => {
            let mut reasons = r.reasons.clone();
            if !r.deterministic && reasons.is_empty() {
                reasons.push("nondeterministic".into());
            }
            Run::Rows(Bag::of(&r), reasons)
        }
        Err(EvalFailure::RuntimeError(m)) => Run::Runtime(m),
        Err(EvalFailure::AnalysisError(m)) => Run::Analysis(m),
        Err(EvalFailure::Unsupported(m)) => Run::Unsupported(m),
    }
}

/// The identity's outcome on one database.
#[derive(Debug, Clone, PartialEq)]
pub enum Tlp {
    Holds,
    /// Both sides ran and returned different bags: an evaluator (or generator) defect when `P` is total and
    /// deterministic.
    Violated {
        original: Bag,
        partitioned: Bag,
    },
    /// A side raised a run-time error. Expected only for partial predicates; never compared.
    RuntimeError {
        side: &'static str,
        message: String,
    },
    /// The evaluator rejected the SQL before running it: a generator defect.
    AnalysisError {
        side: &'static str,
        message: String,
    },
    Unsupported {
        side: &'static str,
        message: String,
    },
    /// The predicate holds a volatile call (`RAND()`): excluded before running.
    ExcludedVolatile,
    /// The evaluator reports a side as nondeterministic although no volatile call occurs, for example an
    /// `AND`/`OR` operand that fails after another operand decided the result (BigQuery does not promise
    /// short-circuit evaluation). Excluded.
    ExcludedNondeterministic(Vec<String>),
}

impl Tlp {
    pub fn label(&self) -> &'static str {
        match self {
            Tlp::Holds => "holds",
            Tlp::Violated { .. } => "violated",
            Tlp::RuntimeError { .. } => "runtime_error",
            Tlp::AnalysisError { .. } => "analysis_error",
            Tlp::Unsupported { .. } => "unsupported",
            Tlp::ExcludedVolatile => "excluded_volatile",
            Tlp::ExcludedNondeterministic(_) => "excluded_nondeterministic",
        }
    }
}

pub fn compare(left_sql: &str, right_sql: &str, db: &Db, volatile: bool) -> Tlp {
    if volatile {
        return Tlp::ExcludedVolatile;
    }
    let left = run(left_sql, db);
    let right = run(right_sql, db);
    for (side, r) in [("original", &left), ("partitioned", &right)] {
        match r {
            Run::Analysis(m) => {
                return Tlp::AnalysisError {
                    side,
                    message: m.clone(),
                }
            }
            Run::Unsupported(m) => {
                return Tlp::Unsupported {
                    side,
                    message: m.clone(),
                }
            }
            _ => {}
        }
    }
    for (side, r) in [("original", &left), ("partitioned", &right)] {
        if let Run::Runtime(m) = r {
            return Tlp::RuntimeError {
                side,
                message: m.clone(),
            };
        }
    }
    match (left, right) {
        (Run::Rows(_, x), Run::Rows(_, y)) if !x.is_empty() || !y.is_empty() => {
            Tlp::ExcludedNondeterministic(
                x.into_iter()
                    .chain(y)
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            )
        }
        (Run::Rows(a, _), Run::Rows(b, _)) if a == b => Tlp::Holds,
        (Run::Rows(a, _), Run::Rows(b, _)) => Tlp::Violated {
            original: a,
            partitioned: b,
        },
        _ => unreachable!(),
    }
}

pub fn check_tlp(source: Source, variant: Variant, pred: &Expr, db: &Db) -> Tlp {
    let p = Partition::tlp(source, variant, pred.clone());
    compare(
        &original_sql(source, variant),
        &p.sql(),
        db,
        pred.volatile(),
    )
}

/// How often `P` is TRUE, FALSE and NULL over the source rows of `db` (`None` when it cannot be evaluated).
pub fn truth_counts(source: Source, pred: &Expr, db: &Db) -> Option<[usize; 3]> {
    let sql = format!("SELECT {} AS p FROM {}", pred.sql(), source.from("t"));
    let result = evaluate(&sql, &db.database(), &EvalOptions::default()).ok()?;
    let mut counts = [0usize; 3];
    for row in &result.rows {
        match row[0] {
            Value::Bool(true) => counts[0] += 1,
            Value::Bool(false) => counts[1] += 1,
            Value::Null => counts[2] += 1,
            _ => return None,
        }
    }
    Some(counts)
}

/// The guard oracle, row by row on one-row databases of `t`: wherever the unguarded predicate evaluates,
/// the guarded one returns the same truth value, and the guarded one never raises an error.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GuardCheck {
    pub rows: usize,
    pub agreeing: usize,
    /// Rows where only the unguarded predicate failed (the guard absorbed the error).
    pub absorbed_errors: usize,
    pub disagreements: Vec<String>,
}

pub fn check_guard(pred: &Expr, guarded: &Expr, db: &Db) -> GuardCheck {
    let mut out = GuardCheck::default();
    for row in &db.t {
        let one = Db {
            t: vec![row.clone()],
            u: vec![],
        };
        let value = |e: &Expr| {
            evaluate(
                &format!("SELECT {} AS p FROM t", e.sql()),
                &one.database(),
                &EvalOptions::default(),
            )
        };
        out.rows += 1;
        match (value(pred), value(guarded)) {
            (Ok(a), Ok(g)) if a.rows == g.rows => out.agreeing += 1,
            (Err(EvalFailure::RuntimeError(_)), Ok(_)) => out.absorbed_errors += 1,
            (a, g) => out.disagreements.push(format!(
                "row {}: unguarded {:?}, guarded {:?}",
                json!(row.iter().map(encode).collect::<Vec<_>>()),
                a.map(|r| r.rows),
                g.map(|r| r.rows)
            )),
        }
    }
    out
}
