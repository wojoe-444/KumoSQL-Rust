//! What each input mode may see, and the one place that hands it to the prover.
//!
//! Every run builds its [`ModeInput`] from the case alone, so no state survives from one run to
//! the next. The input of a mode holds only the facts that mode allows; [`ModeInput::facts`]
//! reports them so a test can show nothing leaks downward.

use std::time::{Duration, Instant};

use kumosql::pipeline::Pipeline;
use kumosql::prover::{
    prove_equivalent, EquivalenceResult, ProveOptions, ProverSchema, TableSchema,
};
use kumosql::refactor::pipeline_equivalence::{inlined, prover_schema};

use crate::format::{Case, Mode};

/// How long one prover call may take before it counts as timed out.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(20);

/// The model names the two sides of a case take inside the project adapter.
const LEFT_MODEL: &str = "four_mode_case_left";
const RIGHT_MODEL: &str = "four_mode_case_right";

/// Everything the prover is given for one case in one mode.
pub struct ModeInput {
    pub mode: Mode,
    pub left_sql: String,
    pub right_sql: String,
    pub schema: Option<ProverSchema>,
}

/// The kinds of declared facts a schema carries, by table.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub has_schema: bool,
    pub typed_columns: usize,
    pub not_null: usize,
    pub unique_keys: usize,
    pub foreign_keys: usize,
}

impl ModeInput {
    pub fn facts(&self) -> Facts {
        let Some(schema) = &self.schema else {
            return Facts::default();
        };
        let mut facts = Facts {
            has_schema: true,
            ..Facts::default()
        };
        for table in schema.tables.values() {
            facts.typed_columns += table.types.len();
            facts.not_null += table.not_null.len();
            facts.unique_keys += table.unique_keys.len();
            facts.foreign_keys += table.foreign_keys.len();
        }
        facts
    }
}

/// Names and types only: no NOT NULL, key or foreign-key facts.
fn names_and_types(case: &Case) -> ProverSchema {
    let mut schema = ProverSchema::new();
    for (table, columns) in &case.schema {
        schema.add_table(
            table,
            TableSchema::new(columns.keys()).with_types(columns.iter()),
        );
    }
    schema
}

/// Assertion-free project definitions: the case's tables as declared project sources and its
/// upstream models as project models, read through the refactor crate's pipeline adapter. The
/// two queries become models of the project so any upstream model they read is inlined.
fn project_input(case: &Case) -> Result<(String, String, ProverSchema), String> {
    let source_schema = case
        .schema
        .iter()
        .map(|(table, columns)| (table.clone(), columns.clone()))
        .collect();
    let mut queries: Vec<(String, String)> = case
        .project_models
        .iter()
        .map(|(name, sql)| (name.clone(), sql.clone()))
        .collect();
    queries.push((LEFT_MODEL.into(), case.left_sql.clone()));
    queries.push((RIGHT_MODEL.into(), case.right_sql.clone()));
    let pipeline = Pipeline::from_queries(queries, Some(source_schema));
    let schema = prover_schema(&pipeline);
    // the in-memory project has no assertions, so nothing in it may state a key or NOT NULL
    assert!(
        pipeline.source_unique_keys.is_empty()
            && pipeline
                .models
                .values()
                .all(|m| m.non_null.is_empty() && m.unique_keys.is_empty()),
        "the project of {} must be assertion-free",
        case.id
    );
    if case.project_models.is_empty() {
        return Ok((case.left_sql.clone(), case.right_sql.clone(), schema));
    }
    let read = |key: &str, side: &str| {
        inlined(&pipeline, key, &[])
            .map(|(sql, _)| sql)
            .ok_or_else(|| {
                format!("the {side} query cannot be read with the project models inlined")
            })
    };
    Ok((
        read(LEFT_MODEL, "left")?,
        read(RIGHT_MODEL, "right")?,
        schema,
    ))
}

/// Overlay the explicit contract facts of a case on a schema.
fn with_contracts(case: &Case, mut schema: ProverSchema) -> ProverSchema {
    let c = &case.contracts;
    for (table, columns) in &c.not_null {
        schema.add_table(table, TableSchema::default().with_not_null(columns));
    }
    for (table, keys) in &c.unique_keys {
        let mut t = TableSchema::default();
        for key in keys {
            t = t.with_unique_key(key);
        }
        schema.add_table(table, t);
    }
    for (table, fks) in &c.foreign_keys {
        let mut t = TableSchema::default();
        for fk in fks {
            t = t.with_foreign_key(&fk.columns, &fk.parent, &fk.parent_columns);
        }
        schema.add_table(table, t);
    }
    schema
}

/// The input of a case in a mode, or why the mode cannot take the case.
pub fn input(case: &Case, mode: Mode) -> Result<ModeInput, String> {
    let (left_sql, right_sql, schema) = match mode {
        Mode::Sql => (case.left_sql.clone(), case.right_sql.clone(), None),
        Mode::Schema => (
            case.left_sql.clone(),
            case.right_sql.clone(),
            Some(names_and_types(case)),
        ),
        Mode::Project => {
            let (l, r, schema) = project_input(case)?;
            (l, r, Some(schema))
        }
        Mode::Contracts => {
            if case.contracts.is_empty() {
                return Err("the case states no explicit contract facts".into());
            }
            let (l, r, schema) = project_input(case)?;
            (l, r, Some(with_contracts(case, schema)))
        }
    };
    Ok(ModeInput {
        mode,
        left_sql,
        right_sql,
        schema,
    })
}

/// The prover as a function, so a test can stand in a wrong one and see the runner object.
pub trait Prover {
    fn prove(&self, input: &ModeInput) -> EquivalenceResult;
}

/// The public prover API with default options except for the schema and a time limit. Name checks
/// stay on.
pub struct PublicProver;

impl Prover for PublicProver {
    fn prove(&self, input: &ModeInput) -> EquivalenceResult {
        let options = ProveOptions {
            schema: input.schema.clone(),
            timeout: Some(RUN_TIMEOUT),
            ..ProveOptions::default()
        };
        assert!(options.compare_names, "name checks stay on by default");
        prove_equivalent(&input.left_sql, &input.right_sql, &options)
    }
}

/// One finished run.
pub struct Run {
    pub input: Result<ModeInput, String>,
    pub result: Option<EquivalenceResult>,
    pub latency: Duration,
}

pub fn run(prover: &dyn Prover, case: &Case, mode: Mode) -> Run {
    let started = Instant::now();
    match input(case, mode) {
        Ok(input) => {
            let result = prover.prove(&input);
            Run {
                input: Ok(input),
                result: Some(result),
                latency: started.elapsed(),
            }
        }
        Err(why) => Run {
            input: Err(why),
            result: None,
            latency: started.elapsed(),
        },
    }
}
