//! The `apply_cube_plan` step of a plan: plan shared cubes over the current state and apply the
//! SQLX patch of [`crate::cube_sqlx::emit_sqlx`] in memory.
//!
//! The request is the one the step carries, or else one derived from the state: every model
//! that builds a table from one aggregate query
//! ([`kumosql_analysis::cube_existing::existing_cube_from_sql`]) is an output, named by its own
//! key so the emitter finds it as its consumer. Models selected as existing cubes (by schema,
//! name or tag) are what the plan starts from instead. The patch is applied only when at least
//! one consumer is rewritten and the result loads without new problems; only the cubes a
//! rewritten consumer reads (directly or through other cubes) are added.
//!
//! Nothing here is trusted by the plan's answer: the final proof of the plan proves every kept
//! output of the final state against the original.

use kumosql_analysis::cube_existing::{
    existing_cube_from_sql, not_the_query, read_existing_cubes, ExistingSelector, NameContext,
    UnreadCube,
};
use kumosql_analysis::cube_plan::{
    plan_cubes_against, CostModel, CubePlanRequest, CubeSpec, DerivedRequest, CUBE_PLAN_REQUEST,
};
use kumosql_pipeline::conventions::Conventions;

use super::*;

/// What an `apply_cube_plan` step asks for.
pub(super) struct CubeStepInput<'a> {
    pub request: Option<&'a Value>,
    pub existing: ExistingSelector,
    pub conventions: Option<&'a Value>,
    pub schedules: &'a BTreeMap<String, String>,
}

/// What it did.
#[derive(Debug, Default)]
pub(super) struct CubeOutcome {
    /// The files to write into the state; empty when nothing is applied.
    pub files: BTreeMap<String, String>,
    pub detail: Value,
    pub notes: Vec<String>,
    /// `true` when the step was refused (the state stays as it was).
    pub refused: bool,
    pub step_verdict: Option<String>,
}

/// Parse an inline request. Errors name no value.
pub(super) fn parse_request(value: &Value) -> Result<CubePlanRequest, String> {
    let request: CubePlanRequest = serde_json::from_value(value.clone())
        .map_err(|_| format!("request is not a {CUBE_PLAN_REQUEST} request"))?;
    if request.request != CUBE_PLAN_REQUEST {
        return Err(format!("request must be a {CUBE_PLAN_REQUEST} request"));
    }
    Ok(request)
}

/// Parse inline conventions (the convention file's YAML as a JSON object).
pub(super) fn parse_conventions(value: &Value) -> Result<Conventions, String> {
    let text = serde_json::to_string(value).map_err(|_| "conventions are not valid".to_string())?;
    Conventions::parse(&text).map_err(|_| "conventions are not a valid convention file".into())
}

/// The cube-plan request a project makes for itself: every aggregate model that it builds a table
/// from, other than the existing cubes, is an output. The models that are no output come with
/// the reason.
pub fn cube_request_from_models(
    pipeline: &Pipeline,
    existing: &ExistingSelector,
) -> DerivedRequest {
    let names = NameContext::default().without_ambiguous_names(pipeline);
    let mut outputs: Vec<CubeSpec> = Vec::new();
    let mut not_outputs = Vec::new();
    for (key, model) in &pipeline.models {
        if model.disabled || !model.builds_a_table() {
            continue;
        }
        if !existing.is_empty() && existing.matches(model) {
            continue;
        }
        let read = match not_the_query(model) {
            Some(why) => Err(why),
            None => existing_cube_from_sql(key, &model.target.key(), &model.sql, &names),
        };
        match read {
            Ok(cube) => {
                // an output names its model by id; physical column names are for existing cubes
                let mut spec = cube.spec;
                spec.columns.clear();
                outputs.push(spec);
            }
            Err((code, detail)) => not_outputs.push(UnreadCube {
                model: key.clone(),
                code,
                detail,
            }),
        }
    }
    let request = CubePlanRequest {
        request: CUBE_PLAN_REQUEST.to_string(),
        tables: Vec::new(),
        outputs,
        pinned: Vec::new(),
        existing: Vec::new(),
        cost: CostModel::default(),
        shortcuts: Vec::new(),
        sketch_precision: None,
    };
    DerivedRequest {
        request,
        not_outputs,
    }
}

fn rounded(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Plan cubes over `state` and apply the patch, reusing `cached` when the caller already loaded
/// `state`. See the module documentation.
pub(super) fn apply_cube_plan_with_pipeline(
    state: &BTreeMap<String, String>,
    cached: Option<&Pipeline>,
    input: &CubeStepInput<'_>,
) -> Result<CubeOutcome, ReductionError> {
    let mut out = CubeOutcome::default();
    let loaded;
    let pipeline: &Pipeline = match cached {
        Some(p) => p,
        None => {
            loaded = kumosql_pipeline::load_from_files(state, None)
                .map_err(|e| ReductionError(e.to_string()))?;
            &loaded
        }
    };
    let (request, derived) = match input.request {
        Some(value) => (parse_request(value).map_err(ReductionError)?, false),
        None => (
            cube_request_from_models(pipeline, &input.existing).request,
            true,
        ),
    };
    if request.outputs.is_empty() {
        out.notes
            .push("no aggregate output to plan cubes for".into());
        out.detail = json!({"derived_request": derived, "outputs": 0});
        return Ok(out);
    }
    let conventions = input
        .conventions
        .map(parse_conventions)
        .transpose()
        .map_err(ReductionError)?;
    let names = NameContext::from_request(&request);
    let found = read_existing_cubes(pipeline, &input.existing, &names);
    let asked = !input.existing.is_empty();
    let plan = match plan_cubes_against(&request, &found.cubes, &found.unread, &[], asked) {
        Ok(plan) => plan,
        Err(error) => {
            out.refused = true;
            out.notes.push(format!(
                "the cube plan could not be made: {}",
                error.0.chars().take(160).collect::<String>()
            ));
            out.detail = json!({"derived_request": derived, "outputs": request.outputs.len()});
            return Ok(out);
        }
    };
    let sqlx = crate::cube_sqlx::emit_sqlx(&crate::cube_sqlx::EmitInput {
        request: &request,
        plan: &plan,
        pipeline,
        conventions: conventions.as_ref(),
        docs: crate::sqlx_project::Documentation::default(),
        schedules: input.schedules,
    });
    let proven: Vec<&kumosql_analysis::cube_plan::ConsumerVerdict> = sqlx
        .consumers
        .iter()
        .filter(|c| c.verdict == "proven")
        .collect();
    // the cubes a rewritten consumer reads, and the cubes those read
    let intermediate_ids: BTreeSet<&str> = plan
        .intermediates
        .iter()
        .map(|o| o.spec.id.as_str())
        .collect();
    let mut needed: BTreeSet<String> = proven.iter().filter_map(|c| c.cube.clone()).collect();
    loop {
        let more: Vec<String> = plan
            .intermediates
            .iter()
            .filter(|c| needed.contains(&c.spec.id) && c.source != c.spec.id)
            .filter(|c| intermediate_ids.contains(c.source.as_str()))
            .map(|c| c.source.clone())
            .filter(|id| !needed.contains(id))
            .collect();
        if more.is_empty() {
            break;
        }
        needed.extend(more);
    }
    let cube_paths: BTreeMap<String, String> = sqlx
        .cubes
        .iter()
        .filter(|c| c.skipped.is_none())
        .filter_map(|c| c.path.clone().map(|p| (p, c.id.clone())))
        .collect();
    let consumer_paths: BTreeSet<String> = proven.iter().filter_map(|c| c.path.clone()).collect();
    let mut files = BTreeMap::new();
    for file in &sqlx.patch.files {
        let wanted = match cube_paths.get(&file.path) {
            Some(cube) => needed.contains(cube),
            None => consumer_paths.contains(&file.path),
        };
        if wanted {
            files.insert(file.path.clone(), file.contents.clone());
        }
    }
    let cubes: Vec<Value> = sqlx
        .cubes
        .iter()
        .filter(|c| needed.contains(&c.id))
        .map(|c| json!({"id": c.id, "model": c.model, "path": c.path, "type": c.kind}))
        .collect();
    let consumers: Vec<Value> = sqlx
        .consumers
        .iter()
        .map(|c| {
            let mut row = json!({"output": c.output, "verdict": c.verdict});
            for (key, value) in [("model", &c.model), ("path", &c.path), ("cube", &c.cube)] {
                if let Some(v) = value {
                    row[key] = json!(v);
                }
            }
            if let Some(kind) = c.kind {
                row["kind"] = json!(kind);
            }
            if let Some(reason) = &c.reason {
                row["reason"] = json!(reason.code);
            }
            row
        })
        .collect();
    out.detail = json!({
        "derived_request": derived,
        "outputs": request.outputs.len(),
        "cubes": cubes,
        "consumers": consumers,
        "build_order": sqlx.build_order.steps.iter()
            .filter(|s| needed.contains(&s.cube))
            .map(|s| json!({"cube": s.cube, "model": s.model, "after": s.after}))
            .collect::<Vec<_>>(),
        "savings": {"naive_cost": rounded(plan.naive_cost), "planned_cost": rounded(plan.planned_cost),
                    "savings": rounded(plan.savings)},
    });
    if proven.is_empty() || files.is_empty() {
        out.notes
            .push("no consumer could be moved onto a cube of the plan".into());
        return Ok(out);
    }
    let mut next = state.clone();
    next.extend(files.clone());
    match kumosql_pipeline::load_from_files(&next, None) {
        Ok(p) if p.diagnostics.len() <= pipeline.diagnostics.len() => {}
        _ => {
            out.refused = true;
            out.notes
                .push("the project with the cubes does not load cleanly".into());
            return Ok(out);
        }
    }
    out.step_verdict = Some("proven".into());
    out.files = files;
    Ok(out)
}
