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
use kumosql::refactor::pipeline_equivalence::{inlined, prover_schema, resolve_model};

use std::collections::BTreeSet;

use crate::format::{Case, Mode, LEFT_MODEL, RIGHT_MODEL};

/// How long one prover call may take before it counts as timed out.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(20);

/// Everything the prover is given for one case in one mode.
pub struct ModeInput {
    pub mode: Mode,
    pub left_sql: String,
    pub right_sql: String,
    pub schema: Option<ProverSchema>,
    /// The project models read through (inlined into both queries), by pipeline key. Empty in
    /// `sql` and `schema` mode, whatever the case defines.
    pub inlined_models: Vec<String>,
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

/// The project models a query reads, directly or through other models, by pipeline key.
fn models_read(pipeline: &Pipeline, start: &[&str]) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<String> = start.iter().map(|s| s.to_string()).collect();
    while let Some(key) = todo.pop() {
        let Some(model) = pipeline.models.get(&key) else {
            continue;
        };
        let Ok(query) = kumosql::sql::parser::parse_query(&model.sql) else {
            continue;
        };
        for table in query.referenced_tables() {
            if let Some(found) = pipeline.resolve(&table.key()) {
                if pipeline.models.contains_key(&found)
                    && found != LEFT_MODEL
                    && found != RIGHT_MODEL
                    && seen.insert(found.clone())
                {
                    todo.push(found);
                }
            }
        }
    }
    seen
}

/// Assertion-free project definitions: the case's tables as declared project sources and its
/// upstream models as project models, read through the refactor crate's pipeline adapter. The
/// two queries become models of the project so any upstream model they read is inlined.
///
/// The adapter refuses a case it cannot read with certainty, so a model is never silently left
/// as a plain table: every model must be read by a query (a misspelled name would otherwise
/// leave the declared table in place), must be readable, and must return the columns the schema
/// declares for its table.
fn project_input(case: &Case) -> Result<(String, String, ProverSchema, Vec<String>), String> {
    if case.project_models.is_empty() {
        return Ok((
            case.left_sql.clone(),
            case.right_sql.clone(),
            names_and_types(case),
            Vec::new(),
        ));
    }
    // The pipeline resolves project names case-insensitively. Refuse an
    // inlining that could replace a distinct physical source with a model.
    let mut sqls = vec![case.left_sql.as_str(), case.right_sql.as_str()];
    sqls.extend(case.project_models.values().map(String::as_str));
    let names = crate::shape::physical_names(&sqls);
    let mut seen = std::collections::BTreeMap::new();
    for name in case
        .schema
        .keys()
        .chain(case.project_models.keys())
        .chain(&names)
    {
        let folded = name.to_lowercase();
        if folded == LEFT_MODEL
            || folded == RIGHT_MODEL
            || seen.insert(folded, name).is_some_and(|old| old != name)
        {
            return Err(format!("project names collide after case folding: {name}"));
        }
    }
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
    // Pipeline resolution may also drop a leading qualifier. Do not let
    // "other.dim" read a model declared only as "dim".
    let known: BTreeSet<_> = case
        .schema
        .keys()
        .chain(case.project_models.keys())
        .cloned()
        .collect();
    for name in names {
        let physical = crate::shape::table_key(&name, &known)?;
        let project = pipeline.resolve(&name);
        if project.as_ref().is_some_and(|key| key != &physical)
            || (project.is_none() && known.contains(&physical))
        {
            return Err(format!(
                "project resolution disagrees with the schema for {name}"
            ));
        }
    }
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
    let mut stated = BTreeSet::new();
    for name in case.project_models.keys() {
        let key = resolve_model(&pipeline, name)?;
        if let Some(declared) = case.schema.get(name) {
            let declared: Vec<String> = declared.keys().cloned().collect();
            let returned: Vec<String> = pipeline
                .output_columns(&key)
                .iter()
                .map(|c| c.to_lowercase())
                .collect();
            if returned.is_empty() || returned.iter().any(|c| c == "*") {
                return Err(format!(
                    "the columns of project model {name} cannot be read, so they cannot be compared with its schema"
                ));
            }
            if returned != declared {
                return Err(format!(
                    "project model {name} returns {returned:?}, but the schema declares {declared:?}"
                ));
            }
        }
        stated.insert(key);
    }
    let used = models_read(&pipeline, &[LEFT_MODEL, RIGHT_MODEL]);
    if let Some(unused) = stated.iter().find(|k| !used.contains(*k)) {
        return Err(format!(
            "project model {unused} is read by neither query, so it would not be inlined"
        ));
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
        used.into_iter().collect(),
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
    if !case.name_gaps.is_empty() {
        return Err(format!(
            "table names the prover cannot tell apart: {}",
            case.name_gaps.join("; ")
        ));
    }
    let (left_sql, right_sql, schema, inlined_models) = match mode {
        Mode::Sql => (
            case.left_sql.clone(),
            case.right_sql.clone(),
            None,
            Vec::new(),
        ),
        Mode::Schema => (
            case.left_sql.clone(),
            case.right_sql.clone(),
            Some(names_and_types(case)),
            Vec::new(),
        ),
        Mode::Project => {
            let (l, r, schema, models) = project_input(case)?;
            (l, r, Some(schema), models)
        }
        Mode::Contracts => {
            // facts the adapter cannot express make the whole mode unsupported: running with
            // the rest would answer a different question than the case asks
            if !case.contract_gaps.is_empty() {
                return Err(format!(
                    "the contracts adapter cannot take this case: {}",
                    case.contract_gaps.join("; ")
                ));
            }
            if case.contracts.is_empty() {
                return Err("the case states no explicit contract facts".into());
            }
            let (l, r, schema, models) = project_input(case)?;
            (l, r, Some(with_contracts(case, schema)), models)
        }
    };
    Ok(ModeInput {
        mode,
        left_sql,
        right_sql,
        schema,
        inlined_models,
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
