//! Opt-in synthetic-data evidence for rewrite results.
//!
//! [`attach_synthetic_check`] runs the original and the rewritten SQL over seeded synthetic
//! tables (`kumosql_prover::synthetic`) with the `kumosql-eval` reference evaluator
//! ([`EvalRunner`]) and records one `synthetic_results` check. It mirrors
//! [`crate::rewrite::attach_planner_check`]: ordinary rewriting never executes anything.
//!
//! Agreement on synthetic data is evidence, not proof: a passing check never changes the label
//! and never makes a result trusted. A concrete counterexample does the opposite: it records a
//! failed check and demotes the result to `unproven`, because a query pair with a known
//! disagreeing input must not be accepted automatically. The check describes a counterexample by
//! seed, counts and synthetic rows only, never by query text or column names.

use std::sync::Arc;

use chrono::{Duration, NaiveDate};
use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value as EvalValue};
use kumosql_prover::synthetic::{
    check_result_equivalence_with_runner, QueryOutput, QueryRunner, ResultEquivalence,
    ResultEquivalenceStatus, RunnerError, SyntheticDataset, SyntheticOptions, SyntheticSchema,
};
use kumosql_prover::{ProverSchema, Value};
use serde_json::{json, Value as Json};

use crate::evidence_summary::SYNTHETIC_KIND;
use crate::rewrite::{AttachEvidence, Verification, VerificationCheck, VerificationStatus};
use crate::sqlx::{resolver, Input};

/// The seeds checked by default.
pub const DEFAULT_SEEDS: [u64; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
const SAMPLE_ROWS: usize = 3;
/// The instant `CURRENT_TIMESTAMP()` reads during a synthetic run (2024-01-01 00:00:00 UTC), so
/// runs are reproducible.
const FIXED_NOW_MICROS: i64 = 1_704_067_200_000_000;

/// Runs queries with the `kumosql-eval` reference evaluator.
///
/// It declines (so the check is `not_run`, never a guess) when the evaluator does not support a
/// construct, when the result depends on a choice BigQuery leaves open (`ANY_VALUE`, `LIMIT`
/// without a total order, ...), or when inexact floating-point arithmetic took part.
#[derive(Debug, Clone, Copy, Default)]
pub struct EvalRunner;

fn eval_type(name: &str) -> Option<EvalType> {
    EvalType::parse(name)
}

fn epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date")
}

fn to_eval(value: &Value) -> EvalValue {
    match value {
        Value::Null => EvalValue::Null,
        Value::Bool(b) => EvalValue::Bool(*b),
        Value::Int(i) => EvalValue::Int64(*i),
        Value::Float(f) => EvalValue::Float64(*f),
        // a Decimal's magnitude is below 7.93e28, always inside NUMERIC's range; extra digits round as BigQuery does
        Value::Numeric(d) => EvalValue::Numeric(
            kumosql_eval::Numeric::from_decimal(d)
                .expect("every Decimal is within NUMERIC's range"),
        ),
        Value::Str(s) => EvalValue::String(s.clone()),
        Value::Array(a) => EvalValue::Array(a.iter().map(to_eval).collect()),
        Value::Date(days) => EvalValue::Date(epoch() + Duration::days(i64::from(*days))),
    }
}

fn from_eval(value: &EvalValue) -> Value {
    match value {
        EvalValue::Null => Value::Null,
        EvalValue::Bool(b) => Value::Bool(*b),
        EvalValue::Int64(i) => Value::Int(*i),
        EvalValue::Float64(f) => Value::Float(*f),
        EvalValue::Numeric(d) => match d.to_decimal() {
            Some(d) => Value::Numeric(d),
            // a NUMERIC with more digits than the prover's decimals hold: a tagged text no real string can equal
            None => Value::Str(format!("\u{0}NUMERIC:{d}")),
        },
        EvalValue::String(s) => Value::Str(s.clone()),
        EvalValue::Array(a) => Value::Array(a.iter().map(from_eval).collect()),
        EvalValue::Date(d) => {
            let days = d.signed_duration_since(epoch()).num_days();
            match i32::try_from(days) {
                Ok(days) => Value::Date(days),
                Err(_) => Value::Str(format!("\u{0}DATE:{d}")),
            }
        }
        // a type the prover's values do not hold: a tagged text no real string can equal
        other => Value::Str(format!("\u{0}{other:?}")),
    }
}

/// The dataset as a `kumosql-eval` database.
pub fn dataset_database(dataset: &SyntheticDataset) -> Result<Database, RunnerError> {
    let mut db = Database::new();
    for (name, table) in &dataset.tables {
        let mut columns = Vec::new();
        for (column, ty) in &table.columns {
            let t = eval_type(ty)
                .ok_or_else(|| RunnerError::Unsupported(format!("column type {ty}")))?;
            columns.push((column.to_lowercase(), t));
        }
        let rows = table
            .rows
            .iter()
            .map(|row| row.iter().map(to_eval).collect())
            .collect();
        db.add(name, Table::new(columns, rows));
    }
    Ok(db)
}

impl QueryRunner for EvalRunner {
    fn run(&self, sql: &str, dataset: &SyntheticDataset) -> Result<QueryOutput, RunnerError> {
        let body;
        let sql = if kumosql_sql::looks_like_sqlx(sql) {
            body = Input::new(sql)
                .and_then(|input| input.static_sql(&resolver(dataset.tables.keys()), None))
                .ok_or_else(|| {
                    RunnerError::Unsupported("SQLX could not be resolved statically".into())
                })?;
            &body
        } else {
            sql
        };
        let db = dataset_database(dataset)?;
        let options = EvalOptions {
            now_micros: Some(FIXED_NOW_MICROS),
            ..EvalOptions::default()
        };
        let result = evaluate(sql, &db, &options).map_err(|e| match e {
            kumosql_eval::EvalFailure::Unsupported(m) => RunnerError::Unsupported(m),
            other => RunnerError::Failed(other.to_string()),
        })?;
        if !result.deterministic {
            return Err(RunnerError::Unsupported(
                "the result depends on a choice BigQuery leaves open".into(),
            ));
        }
        if result.inexact {
            return Err(RunnerError::Unsupported(
                "inexact floating-point arithmetic took part".into(),
            ));
        }
        Ok(QueryOutput {
            columns: result
                .columns
                .iter()
                .enumerate()
                .map(|(i, (name, _))| name.clone().unwrap_or_else(|| format!("_f{i}")))
                .collect(),
            rows: result
                .rows
                .iter()
                .map(|row| row.iter().map(from_eval).collect())
                .collect(),
        })
    }
}

/// How to run a synthetic check.
#[derive(Clone)]
pub struct SyntheticCheckOptions {
    pub seeds: Vec<u64>,
    /// Declared NOT NULL columns, unique and foreign keys, so the data respects them.
    pub facts: Option<ProverSchema>,
    /// The engine; `kumosql-eval` ([`EvalRunner`]) by default.
    pub runner: Arc<dyn QueryRunner + Send + Sync>,
    /// A name for the engine, recorded in the evidence.
    pub engine: String,
}

impl Default for SyntheticCheckOptions {
    fn default() -> Self {
        SyntheticCheckOptions {
            seeds: DEFAULT_SEEDS.to_vec(),
            facts: None,
            runner: Arc::new(EvalRunner),
            engine: format!("kumosql-eval {}", env!("CARGO_PKG_VERSION")),
        }
    }
}

impl std::fmt::Debug for SyntheticCheckOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntheticCheckOptions")
            .field("seeds", &self.seeds)
            .field("facts", &self.facts)
            .field("engine", &self.engine)
            .finish()
    }
}

impl SyntheticCheckOptions {
    pub fn with_seeds(mut self, seeds: impl IntoIterator<Item = u64>) -> Self {
        self.seeds = seeds.into_iter().collect();
        self
    }
}

fn evidence(
    options: &SyntheticCheckOptions,
    seeds_checked: &[u64],
    failing_seed: Option<u64>,
) -> indexmap::IndexMap<String, Json> {
    let generation = SyntheticOptions::default();
    let mut e = indexmap::IndexMap::new();
    e.insert("scope".into(), json!("end_to_end"));
    e.insert("engine".into(), json!(options.engine));
    e.insert("seeds".into(), json!(options.seeds));
    e.insert("seeds_checked".into(), json!(seeds_checked));
    e.insert("failing_seed".into(), json!(failing_seed));
    e.insert("rows_per_table".into(), json!(generation.rows_per_table));
    e.insert("null_rate".into(), json!(generation.null_rate));
    e
}

/// Replace any earlier synthetic check; demote only on a counterexample.
fn with_check(verification: &Verification, check: VerificationCheck) -> Verification {
    let mut checks: Vec<VerificationCheck> = verification
        .checks
        .iter()
        .filter(|c| c.kind != SYNTHETIC_KIND)
        .cloned()
        .collect();
    let failed = check.outcome == "failed";
    let detail = check.detail.clone();
    checks.push(check);
    if failed
        && matches!(
            verification.status,
            VerificationStatus::Proven
                | VerificationStatus::PlannerChecked
                | VerificationStatus::Unproven
        )
    {
        let mut demoted = Verification::new(
            VerificationStatus::Unproven,
            "a synthetic-data counterexample shows the results differ",
        );
        demoted.details = vec![detail];
        demoted.checks = checks;
        return demoted;
    }
    // passed / inconclusive / not_run: the label and trust are left exactly as they are
    Verification {
        checks,
        ..verification.clone()
    }
}

fn sample(rows: &[Vec<Value>]) -> Vec<String> {
    rows.iter()
        .take(SAMPLE_ROWS)
        .map(|row| {
            let cells: Vec<String> = row.iter().map(|v| v.to_string()).collect();
            format!("({})", cells.join(", "))
        })
        .collect()
}

fn record(outcome: &ResultEquivalence, options: &SyntheticCheckOptions) -> VerificationCheck {
    let mut e = evidence(options, &outcome.seeds_checked, outcome.failing_seed);
    match outcome.status {
        ResultEquivalenceStatus::Equivalent => {
            let mut c = VerificationCheck::new(
                SYNTHETIC_KIND,
                "passed",
                format!(
                    "Results matched on {} synthetic datasets; agreement is evidence, not proof of equivalence.",
                    outcome.seeds_checked.len()
                ),
            );
            c.evidence = e;
            c
        }
        ResultEquivalenceStatus::Different => {
            let seed = outcome
                .failing_seed
                .map_or_else(|| "unknown".to_string(), |s| s.to_string());
            e.insert("difference".into(), json!(outcome.reason));
            e.insert(
                "rows_only_in_original".into(),
                json!(outcome.only_left.len()),
            );
            e.insert(
                "rows_only_in_rewritten".into(),
                json!(outcome.only_right.len()),
            );
            e.insert(
                "sample_rows_only_in_original".into(),
                json!(sample(&outcome.only_left)),
            );
            e.insert(
                "sample_rows_only_in_rewritten".into(),
                json!(sample(&outcome.only_right)),
            );
            e.insert(
                "original_column_count".into(),
                json!(outcome.left_output.as_ref().map(|o| o.columns.len())),
            );
            e.insert(
                "rewritten_column_count".into(),
                json!(outcome.right_output.as_ref().map(|o| o.columns.len())),
            );
            let mut c = VerificationCheck::new(
                SYNTHETIC_KIND,
                "failed",
                format!(
                    "Counterexample on synthetic data (seed {seed}): {}; {} rows only in the original, \
                     {} only in the rewritten output. Reproduce with seed {seed}.",
                    outcome.reason,
                    outcome.only_left.len(),
                    outcome.only_right.len()
                ),
            );
            c.evidence = e;
            c
        }
        ResultEquivalenceStatus::Inconclusive => {
            let side = if outcome.reason.contains("left") {
                "original"
            } else {
                "rewritten"
            };
            let seed = outcome
                .failing_seed
                .map_or_else(|| "unknown".to_string(), |s| s.to_string());
            let mut c = VerificationCheck::new(
                SYNTHETIC_KIND,
                "inconclusive",
                format!(
                    "The {side} query returned different results on two runs over identical data \
                     (seed {seed}), so the comparison proves nothing."
                ),
            );
            c.evidence = e;
            c
        }
        ResultEquivalenceStatus::Error => {
            // the harness message can quote statements: report only the side
            let detail = if outcome.reason.starts_with("the synthetic schema") {
                "Synthetic check was not run: the synthetic schema is not usable.".to_string()
            } else {
                let side = if outcome.reason.starts_with("left") {
                    "original"
                } else {
                    "rewritten"
                };
                let seed = outcome
                    .failing_seed
                    .map_or_else(|| "unknown".to_string(), |s| s.to_string());
                format!(
                    "The {side} query could not be executed locally on synthetic data (seed {seed}); \
                     no comparison was made."
                )
            };
            let mut c = VerificationCheck::new(SYNTHETIC_KIND, "not_run", detail);
            c.evidence = e;
            c
        }
    }
}

/// Opt in to synthetic-data evidence for a changed result.
///
/// Runs the original and rewritten SQL over seeded synthetic tables built from `schema` (table
/// name as written in the SQL -> column -> BigQuery type) and records a `synthetic_results`
/// check: `passed` (the outputs matched on every seed; the label and trust are unchanged),
/// `failed` (a counterexample; the result drops to `unproven`), `inconclusive` (a query returned
/// different results on two runs over identical data) or `not_run` (nothing was compared: the
/// result is unchanged, a rule failed, SQLX cannot be resolved, the schema is unusable, or a query
/// could not be executed). Every outcome carries the seeds and generation parameters.
/// SQLX with matching blocks and literal table references uses the supplied synthetic schema.
/// Dynamic SQLX is never sent to a runner.
///
/// Errors only when no seed is given.
pub fn attach_synthetic_check<T: AttachEvidence>(
    result: &T,
    schema: &SyntheticSchema,
    options: &SyntheticCheckOptions,
) -> Result<T, String> {
    if options.seeds.is_empty() {
        return Err("at least one seed is required".to_string());
    }
    let verification = result.verification();
    let finish = |outcome: &str, detail: &str| -> T {
        let mut check = VerificationCheck::new(SYNTHETIC_KIND, outcome, detail);
        check.evidence = evidence(options, &[], None);
        result.with_verification(with_check(verification, check))
    };
    if result.rule_failed() {
        return Ok(finish(
            "not_run",
            "Synthetic check was skipped because the rewrite failed.",
        ));
    }
    if result.input_sql() == result.output_sql() {
        return Ok(finish(
            "not_run",
            "Synthetic check was skipped because the output did not change.",
        ));
    }
    let (mut before, mut after) = (result.input_sql(), result.output_sql());
    let bodies;
    if kumosql_sql::looks_like_sqlx(before) || kumosql_sql::looks_like_sqlx(after) {
        let prepare = || {
            let left = Input::new(before)?;
            let right = Input::new(after)?;
            if !left.same_blocks(&right) {
                return None;
            }
            let resolver = resolver(schema.keys());
            let query = |input: Input<'_>| {
                let sql = input.static_sql(&resolver, None)?;
                kumosql_sql::validate_readonly_query_with_max(&sql, usize::MAX).ok()?;
                Some(sql)
            };
            Some((query(left)?, query(right)?))
        };
        let Some(pair) = prepare() else {
            return Ok(finish(
                "not_run",
                "Synthetic check was skipped because SQLX could not be resolved to comparable queries.",
            ));
        };
        bodies = pair;
        (before, after) = (&bodies.0, &bodies.1);
    }
    if schema.is_empty() {
        return Ok(finish(
            "not_run",
            "Synthetic check was not run: the synthetic schema is not usable.",
        ));
    }
    let outcome = check_result_equivalence_with_runner(
        before,
        after,
        schema,
        options.facts.as_ref(),
        &options.seeds,
        options.runner.as_ref(),
    );
    Ok(result.with_verification(with_check(verification, record(&outcome, options))))
}
