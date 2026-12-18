//! Seeded synthetic datasets and execution-based result checks.
//!
//! [`generate_synthetic_dataset`] fills every table of a schema (table -> column -> BigQuery type)
//! with deterministic rows drawn from small domains: NULLs, boundary integers (`0`, `-1`, `1`,
//! `i64::MIN`, `i64::MAX`), duplicates, edge strings (`""`, `"b "`, `"café"`), dates around month
//! and year ends, and foreign-key values copied from their parent tables so joins find matches.
//!
//! [`check_result_equivalence_with_runner`] runs two queries on the same datasets through any
//! [`QueryRunner`] (a closure works), so `kumosql-rewrite` can plug `kumosql-eval` in; the
//! [`BuiltinRunner`] uses this crate's bounded evaluator. Agreement on synthetic data is evidence,
//! not proof; a disagreement is a concrete counterexample. A query that returns different rows on
//! two runs over identical data makes the check inconclusive.

use indexmap::IndexMap;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::eval::{bag, bag_difference, evaluate_sql, Database, EvalError, Relation, Table};
use crate::schema::ProverSchema;
use crate::search::{infer_specs, ColType};
use crate::smt::Counterexample;
use crate::value::{days_from_civil, Value};

/// Table (as written in SQL) -> column -> BigQuery type.
pub type SyntheticSchema = IndexMap<String, IndexMap<String, String>>;

/// How much data to generate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyntheticOptions {
    pub rows_per_table: usize,
    pub null_rate: f64,
    pub duplicate_rate: f64,
}

impl Default for SyntheticOptions {
    fn default() -> Self {
        SyntheticOptions {
            rows_per_table: 25,
            null_rate: 0.15,
            duplicate_rate: 0.15,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SyntheticTable {
    /// `(column, BigQuery type)`.
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<Value>>,
}

/// Deterministic tables keyed by their SQL name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SyntheticDataset {
    pub seed: u64,
    pub tables: IndexMap<String, SyntheticTable>,
}

impl SyntheticDataset {
    /// The dataset as a database for the bounded evaluator.
    pub fn to_database(&self) -> Database {
        let mut db = Database::new();
        for (name, t) in &self.tables {
            db.insert(
                name,
                Table {
                    columns: t.columns.iter().map(|(c, _)| c.to_lowercase()).collect(),
                    rows: t.rows.clone(),
                },
            );
        }
        db
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyntheticError {
    #[error("unsupported synthetic column type: {0}")]
    UnsupportedType(String),
    #[error("{0}")]
    Invalid(String),
}

/// Generate with the default options and no declared facts.
pub fn generate_synthetic_dataset(
    schema: &SyntheticSchema,
    seed: u64,
) -> Result<SyntheticDataset, SyntheticError> {
    generate_synthetic_dataset_with(schema, seed, &SyntheticOptions::default(), None)
}

const INTS: &[i64] = &[-1, 0, 1, 2, 3, 4, 5, 7];
const FLOATS: &[f64] = &[-2.5, 0.0, 0.5, 1.0, 1.25, 3.75, 10.0];
const NUMERICS: &[&str] = &["-1.50", "0", "0.25", "1", "2.75", "100"];
const STRINGS: &[&str] = &["", "a", "A", "b", "b ", "café", "x_y", "long value"];
const DAY_OFFSETS: &[i32] = &[0, 1, 30, 31, 59, 365];

fn pick(t: ColType, rng: &mut StdRng) -> Value {
    match t {
        ColType::Int => {
            if rng.gen_bool(0.04) {
                Value::Int(if rng.gen_bool(0.5) {
                    i64::MAX
                } else {
                    i64::MIN
                })
            } else {
                Value::Int(INTS[rng.gen_range(0..INTS.len())])
            }
        }
        ColType::Float => Value::Float(FLOATS[rng.gen_range(0..FLOATS.len())]),
        ColType::Numeric => Value::Numeric(
            NUMERICS[rng.gen_range(0..NUMERICS.len())]
                .parse::<Decimal>()
                .expect("decimal"),
        ),
        ColType::Str => Value::Str(STRINGS[rng.gen_range(0..STRINGS.len())].to_string()),
        ColType::Bool => Value::Bool(rng.gen_bool(0.5)),
        ColType::Date => Value::Date(
            days_from_civil(2024, 1, 1) as i32 + DAY_OFFSETS[rng.gen_range(0..DAY_OFFSETS.len())],
        ),
        array => {
            let element = array.element().expect("array type");
            Value::Array(
                (0..rng.gen_range(0..=3))
                    .map(|_| pick(element, rng))
                    .collect(),
            )
        }
    }
}

/// A table with its `(column, type name, generator type)` columns.
type TypedTable = (String, Vec<(String, String, ColType)>);

/// Generate a dataset; `facts` adds NOT NULL columns, unique keys and foreign keys.
pub fn generate_synthetic_dataset_with(
    schema: &SyntheticSchema,
    seed: u64,
    opts: &SyntheticOptions,
    facts: Option<&ProverSchema>,
) -> Result<SyntheticDataset, SyntheticError> {
    let mut typed: Vec<TypedTable> = Vec::new();
    for (table, columns) in schema {
        let mut cols = Vec::new();
        for (c, t) in columns {
            let ty = ColType::from_bigquery(t)
                .ok_or_else(|| SyntheticError::UnsupportedType(t.clone()))?;
            cols.push((c.to_lowercase(), ty.bigquery_name().to_string(), ty));
        }
        if cols.is_empty() {
            return Err(SyntheticError::Invalid(format!(
                "the table {table} has no columns"
            )));
        }
        typed.push((table.clone(), cols));
    }
    // parents before children
    let parent_of = |table: &str| -> Vec<String> {
        facts
            .and_then(|f| f.table(table))
            .map(|t| t.foreign_keys.iter().map(|fk| fk.parent.clone()).collect())
            .unwrap_or_default()
    };
    let same = |a: &str, b: &str| {
        crate::schema::normalize_table_key(a) == crate::schema::normalize_table_key(b)
            || facts
                .is_some_and(|f| f.resolve_key(a).is_some() && f.resolve_key(a) == f.resolve_key(b))
    };
    let mut order: Vec<usize> = Vec::new();
    for _ in 0..=typed.len() {
        for (i, (name, _)) in typed.iter().enumerate() {
            if order.contains(&i) {
                continue;
            }
            let ready = parent_of(name).iter().all(|p| {
                typed
                    .iter()
                    .enumerate()
                    .all(|(j, (other, _))| !same(other, p) || order.contains(&j) || j == i)
            });
            if ready {
                order.push(i);
            }
        }
    }
    for i in 0..typed.len() {
        if !order.contains(&i) {
            order.push(i);
        }
    }
    let mut rng = StdRng::seed_from_u64(seed);
    let mut tables: IndexMap<String, SyntheticTable> = IndexMap::new();
    for i in order {
        let (name, cols) = &typed[i];
        let declared = facts.and_then(|f| f.table(name));
        let not_null: Vec<String> = declared.map(|t| t.not_null.clone()).unwrap_or_default();
        let keys: Vec<Vec<usize>> = declared
            .map(|t| {
                t.unique_keys
                    .iter()
                    .filter_map(|k| {
                        k.iter()
                            .map(|c| cols.iter().position(|(n, _, _)| n == c))
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let fks = declared.map(|t| t.foreign_keys.clone()).unwrap_or_default();
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut attempts = 0;
        while rows.len() < opts.rows_per_table && attempts < opts.rows_per_table * 10 {
            attempts += 1;
            let mut row: Vec<Value> =
                if !rows.is_empty() && keys.is_empty() && rng.gen_bool(opts.duplicate_rate) {
                    rows[rng.gen_range(0..rows.len())].clone()
                } else {
                    cols.iter()
                        .map(|(c, _, t)| {
                            if !not_null.contains(c) && rng.gen_bool(opts.null_rate) {
                                if t.element().is_some() {
                                    Value::Array(Vec::new())
                                } else {
                                    Value::Null
                                }
                            } else {
                                pick(*t, &mut rng)
                            }
                        })
                        .collect()
                };
            for fk in &fks {
                let Some((_, parent)) = tables.iter().find(|(n, _)| same(n, &fk.parent)) else {
                    continue;
                };
                let ci: Option<Vec<usize>> = fk
                    .columns
                    .iter()
                    .map(|c| cols.iter().position(|(n, _, _)| n == c))
                    .collect();
                let pi: Option<Vec<usize>> = fk
                    .parent_columns
                    .iter()
                    .map(|c| parent.columns.iter().position(|(n, _)| n == c))
                    .collect();
                let (Some(ci), Some(pi)) = (ci, pi) else {
                    continue;
                };
                if ci.iter().any(|c| row[*c].is_null())
                    && !ci.iter().any(|c| not_null.contains(&cols[*c].0))
                {
                    continue;
                }
                let candidates: Vec<&Vec<Value>> = parent
                    .rows
                    .iter()
                    .filter(|r| pi.iter().all(|p| !r[*p].is_null()))
                    .collect();
                if candidates.is_empty() {
                    for c in &ci {
                        row[*c] = Value::Null;
                    }
                    continue;
                }
                let prow = candidates[rng.gen_range(0..candidates.len())];
                for (c, p) in ci.iter().zip(&pi) {
                    row[*c] = prow[*p].clone();
                }
            }
            let ok_null = cols
                .iter()
                .zip(&row)
                .all(|((c, _, _), v)| !(v.is_null() && not_null.contains(c)));
            let key = |r: &Vec<Value>, idx: &Vec<usize>| {
                idx.iter()
                    .map(|i| r[*i].group_key())
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            };
            let ok_keys = keys
                .iter()
                .all(|k| !rows.iter().any(|r| key(r, k) == key(&row, k)));
            if ok_null && ok_keys {
                rows.push(row);
            }
        }
        tables.insert(
            name.clone(),
            SyntheticTable {
                columns: cols
                    .iter()
                    .map(|(c, t, _)| (c.clone(), t.clone()))
                    .collect(),
                rows,
            },
        );
    }
    // keep the caller's table order
    let mut ordered = IndexMap::new();
    for (name, _) in schema {
        if let Some(t) = tables.shift_remove(name) {
            ordered.insert(name.clone(), t);
        }
    }
    Ok(SyntheticDataset {
        seed,
        tables: ordered,
    })
}

/// The synthetic schema for the tables some queries read (declared types when known).
pub fn synthetic_schema_for(
    queries: &[&kumosql_sql::Query],
    facts: Option<&ProverSchema>,
) -> Result<SyntheticSchema, String> {
    let (specs, _) = infer_specs(queries, facts)?;
    Ok(specs
        .into_iter()
        .map(|s| {
            (
                s.name,
                s.columns
                    .into_iter()
                    .map(|(c, t)| (c, t.bigquery_name().to_string()))
                    .collect(),
            )
        })
        .collect())
}

/// Column names and rows produced by one execution.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl From<Relation> for QueryOutput {
    fn from(r: Relation) -> Self {
        QueryOutput {
            columns: r.columns,
            rows: r.rows,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunnerError {
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("{0}")]
    Failed(String),
}

/// Anything that executes a query on a synthetic dataset: `kumosql-eval`, DuckDB, BigQuery...
pub trait QueryRunner {
    fn run(&self, sql: &str, dataset: &SyntheticDataset) -> Result<QueryOutput, RunnerError>;
}

impl<F> QueryRunner for F
where
    F: Fn(&str, &SyntheticDataset) -> Result<QueryOutput, RunnerError>,
{
    fn run(&self, sql: &str, dataset: &SyntheticDataset) -> Result<QueryOutput, RunnerError> {
        self(sql, dataset)
    }
}

/// The bounded evaluator of this crate as a runner.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinRunner;

impl QueryRunner for BuiltinRunner {
    fn run(&self, sql: &str, dataset: &SyntheticDataset) -> Result<QueryOutput, RunnerError> {
        evaluate_sql(sql, &dataset.to_database())
            .map(QueryOutput::from)
            .map_err(|e| match e {
                EvalError::Unsupported(m) => RunnerError::Unsupported(m),
                EvalError::Runtime(m) => RunnerError::Failed(m),
            })
    }
}

/// Outcomes of an execution-based comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultEquivalenceStatus {
    Equivalent,
    Different,
    Error,
    Inconclusive,
}

/// The outcome of comparing two queries over synthetic datasets.
#[derive(Debug, Clone, Serialize)]
pub struct ResultEquivalence {
    pub status: ResultEquivalenceStatus,
    pub reason: String,
    pub seeds_checked: Vec<u64>,
    pub failing_seed: Option<u64>,
    pub left_output: Option<QueryOutput>,
    pub right_output: Option<QueryOutput>,
    pub only_left: Vec<Vec<Value>>,
    pub only_right: Vec<Vec<Value>>,
    pub counterexample: Option<Counterexample>,
}

impl ResultEquivalence {
    fn new(status: ResultEquivalenceStatus, reason: impl Into<String>, seeds: Vec<u64>) -> Self {
        ResultEquivalence {
            status,
            reason: reason.into(),
            seeds_checked: seeds,
            failing_seed: None,
            left_output: None,
            right_output: None,
            only_left: Vec::new(),
            only_right: Vec::new(),
            counterexample: None,
        }
    }

    pub fn equivalent(&self) -> bool {
        self.status == ResultEquivalenceStatus::Equivalent
    }
}

fn same_output(a: &QueryOutput, b: &QueryOutput) -> bool {
    a.columns.len() == b.columns.len() && bag(&a.rows) == bag(&b.rows)
}

/// Run both queries on every seed's dataset through `runner` and compare the result bags.
pub fn check_result_equivalence_with_runner(
    left: &str,
    right: &str,
    schema: &SyntheticSchema,
    facts: Option<&ProverSchema>,
    seeds: &[u64],
    runner: &dyn QueryRunner,
) -> ResultEquivalence {
    if seeds.is_empty() {
        return ResultEquivalence::new(
            ResultEquivalenceStatus::Error,
            "at least one seed is required",
            Vec::new(),
        );
    }
    let prepared = crate::sqlx::Input::pair(left, right).and_then(|(l, r)| {
        let bind = |input: crate::sqlx::Input| {
            input
                .concrete(|t| schema.contains_key(t))
                .map(|s| s.into_owned())
        };
        Ok((bind(l)?, bind(r)?))
    });
    let (left, right) = match prepared {
        Ok(pair) => pair,
        Err(reason) => {
            return ResultEquivalence::new(ResultEquivalenceStatus::Inconclusive, reason, vec![])
        }
    };
    let mut checked = Vec::new();
    for &seed in seeds {
        let dataset = match generate_synthetic_dataset_with(
            schema,
            seed,
            &SyntheticOptions::default(),
            facts,
        ) {
            Ok(d) => d,
            Err(e) => {
                return ResultEquivalence::new(
                    ResultEquivalenceStatus::Error,
                    format!("the synthetic schema is not usable: {e}"),
                    checked,
                )
            }
        };
        // The generator does not enforce scoped keys, functional dependencies or row
        // conditions: a dataset that breaks one is outside the declared premises, so it can
        // refute nothing.
        if !declared_facts_hold(&dataset, facts) {
            continue;
        }
        let mut outputs = Vec::new();
        for (side, sql) in [("left", &left), ("right", &right)] {
            let first = runner.run(sql, &dataset);
            let second = runner.run(sql, &dataset);
            match (first, second) {
                (Ok(a), Ok(b)) => {
                    if !same_output(&a, &b) {
                        let mut out = ResultEquivalence::new(
                            ResultEquivalenceStatus::Inconclusive,
                            format!("the {side} query returned different results on two runs over identical data (seed {seed})"),
                            checked,
                        );
                        out.failing_seed = Some(seed);
                        return out;
                    }
                    outputs.push(a);
                }
                (Err(e), _) | (_, Err(e)) => {
                    let mut out = ResultEquivalence::new(
                        ResultEquivalenceStatus::Error,
                        format!("{side} query could not run on seed {seed}: {e}"),
                        checked,
                    );
                    out.failing_seed = Some(seed);
                    return out;
                }
            }
        }
        checked.push(seed);
        let (l, r) = (outputs.remove(0), outputs.remove(0));
        if !same_output(&l, &r) {
            let lr = Relation {
                columns: l.columns.clone(),
                rows: l.rows.clone(),
            };
            let rr = Relation {
                columns: r.columns.clone(),
                rows: r.rows.clone(),
            };
            let (only_left, only_right) = bag_difference(&lr, &rr);
            let found = crate::search::Found {
                database: dataset.to_database(),
                left: lr,
                right: rr,
                inferred: false,
            };
            let reason = if l.columns.len() != r.columns.len() {
                format!(
                    "the queries return {} and {} columns",
                    l.columns.len(),
                    r.columns.len()
                )
            } else {
                format!(
                    "{} row(s) only in the left result and {} only in the right (seed {seed})",
                    only_left.len(),
                    only_right.len()
                )
            };
            let mut out =
                ResultEquivalence::new(ResultEquivalenceStatus::Different, reason, checked);
            out.failing_seed = Some(seed);
            out.counterexample = Some(Counterexample::from_found(&found));
            out.left_output = Some(l);
            out.right_output = Some(r);
            out.only_left = only_left;
            out.only_right = only_right;
            return out;
        }
    }
    let n = checked.len();
    if n == 0 {
        return ResultEquivalence::new(
            ResultEquivalenceStatus::Inconclusive,
            "no synthetic dataset met the declared facts",
            checked,
        );
    }
    ResultEquivalence::new(
        ResultEquivalenceStatus::Equivalent,
        format!("results matched on {n} synthetic datasets; agreement is evidence, not proof"),
        checked,
    )
}

/// Whether every declared [scoped key](crate::schema::ScopedUniqueKey) holds on `dataset`. A key
/// whose check cannot run on it counts as broken.
/// Whether every fact the generator does not enforce by construction holds on `dataset`. A
/// check the evaluator cannot run counts as broken.
fn declared_facts_hold(dataset: &SyntheticDataset, facts: Option<&ProverSchema>) -> bool {
    let Some(facts) = facts else {
        return true;
    };
    let mut db = None;
    for name in dataset.tables.keys() {
        let Some(table) = facts.table(name) else {
            continue;
        };
        let checks = table
            .scoped_unique_keys
            .iter()
            .map(|key| key.violation_sql(name))
            .chain(
                table
                    .functional_dependencies
                    .iter()
                    .map(|fd| fd.violation_sql(name)),
            )
            .chain(table.row_conditions.iter().map(|c| c.check_sql(name)));
        for sql in checks {
            let db = db.get_or_insert_with(|| dataset.to_database());
            match crate::eval::evaluate_sql(&sql, db) {
                Ok(violations) if violations.rows.is_empty() => {}
                _ => return false,
            }
        }
    }
    true
}

/// [`check_result_equivalence_with_runner`] with the [`BuiltinRunner`].
pub fn check_result_equivalence(
    left: &str,
    right: &str,
    schema: &SyntheticSchema,
    seeds: &[u64],
) -> ResultEquivalence {
    check_result_equivalence_with_runner(left, right, schema, None, seeds, &BuiltinRunner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::TableSchema;

    fn schema() -> SyntheticSchema {
        let mut s = SyntheticSchema::new();
        s.insert(
            "p.d.customers".into(),
            [("id", "INT64"), ("name", "STRING")]
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        );
        s.insert(
            "p.d.orders".into(),
            [
                ("id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("day", "DATE"),
            ]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        );
        s
    }

    #[test]
    fn deterministic_and_varied() {
        let a = generate_synthetic_dataset(&schema(), 3).unwrap();
        let b = generate_synthetic_dataset(&schema(), 3).unwrap();
        assert_eq!(a, b);
        let c = generate_synthetic_dataset(&schema(), 4).unwrap();
        assert_ne!(a, c);
        let orders = &a.tables["p.d.orders"];
        assert_eq!(orders.rows.len(), 25);
        assert!(orders.rows.iter().any(|r| r.iter().any(Value::is_null)));
        assert!(
            a.tables.keys().cloned().collect::<Vec<_>>() == vec!["p.d.customers", "p.d.orders"]
        );
    }

    #[test]
    fn foreign_keys_and_keys_hold() {
        let facts = ProverSchema::new()
            .with_table(
                "p.d.customers",
                TableSchema::new(["id", "name"])
                    .with_not_null(["id"])
                    .with_unique_key(["id"]),
            )
            .with_table(
                "p.d.orders",
                TableSchema::new(["id", "customer_id"])
                    .with_not_null(["customer_id"])
                    .with_foreign_key(["customer_id"], "p.d.customers", ["id"]),
            );
        let mut s = schema();
        s.get_mut("p.d.customers").unwrap();
        for seed in 0..5 {
            let d = generate_synthetic_dataset_with(
                &s,
                seed,
                &SyntheticOptions {
                    rows_per_table: 6,
                    ..SyntheticOptions::default()
                },
                Some(&facts),
            )
            .unwrap();
            let ids: Vec<&Value> = d.tables["p.d.customers"]
                .rows
                .iter()
                .map(|r| &r[0])
                .collect();
            let mut seen = std::collections::HashSet::new();
            assert!(ids
                .iter()
                .all(|v| !v.is_null() && seen.insert(v.group_key())));
            for r in &d.tables["p.d.orders"].rows {
                assert!(!r[1].is_null());
                assert!(
                    ids.iter().any(|v| v.group_key() == r[1].group_key()),
                    "{r:?}"
                );
            }
        }
    }

    #[test]
    fn builtin_runner_comparisons() {
        let s = schema();
        let same = check_result_equivalence(
            "SELECT id FROM p.d.orders WHERE amount > 1 AND id > 0",
            "SELECT id FROM p.d.orders WHERE id > 0 AND amount > 1",
            &s,
            &[0, 1, 2],
        );
        assert_eq!(
            same.status,
            ResultEquivalenceStatus::Equivalent,
            "{}",
            same.reason
        );
        let diff = check_result_equivalence(
            "SELECT COUNT(*) AS n FROM p.d.orders",
            "SELECT COUNT(customer_id) AS n FROM p.d.orders",
            &s,
            &[0, 1, 2],
        );
        assert_eq!(diff.status, ResultEquivalenceStatus::Different);
        assert!(diff.counterexample.is_some());
    }

    #[test]
    fn closures_are_runners() {
        let calls = std::cell::Cell::new(0);
        let flaky = |_: &str, _: &SyntheticDataset| -> Result<QueryOutput, RunnerError> {
            calls.set(calls.get() + 1);
            Ok(QueryOutput {
                columns: vec!["x".into()],
                rows: vec![vec![Value::Int(calls.get())]],
            })
        };
        let r = check_result_equivalence_with_runner(
            "SELECT 1",
            "SELECT 1",
            &schema(),
            None,
            &[0],
            &flaky,
        );
        assert_eq!(r.status, ResultEquivalenceStatus::Inconclusive);
        let unsupported = |_: &str, _: &SyntheticDataset| -> Result<QueryOutput, RunnerError> {
            Err(RunnerError::Unsupported("no".into()))
        };
        let r = check_result_equivalence_with_runner(
            "SELECT 1",
            "SELECT 1",
            &schema(),
            None,
            &[0],
            &unsupported,
        );
        assert_eq!(r.status, ResultEquivalenceStatus::Error);
    }

    #[test]
    fn unsupported_types_are_errors() {
        let mut s = SyntheticSchema::new();
        s.insert(
            "t".into(),
            [("ts".to_string(), "TIMESTAMP".to_string())]
                .into_iter()
                .collect(),
        );
        assert!(matches!(
            generate_synthetic_dataset(&s, 0),
            Err(SyntheticError::UnsupportedType(_))
        ));
    }
}
