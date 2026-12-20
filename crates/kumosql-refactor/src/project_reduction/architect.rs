//! `plan-refactor`: a dry-run architectural planner that writes a `kumosql/plan/v1` plan.
//!
//! [`plan_refactor`] tries four stages on the project in memory, in order, each on the state the
//! stages before it left:
//!
//! 1. **Stand-ins** (`replace_stand_in`): the supplied stand-in contracts, under Data admission.
//!    A contract that is refused (no admission, a contract that does not state equal rows, no
//!    compliant reader) comes back in [`PlanRefactor::stand_in_checks`] with its read-only check
//!    SQL.
//! 2. **Cubes** (`apply_cube_plan`): shared cubes planned over the aggregate models (or the
//!    supplied request), kept only when some consumer is rewritten and the plan does not cost
//!    more than computing every output from its base tables.
//! 3. **Shared models** (`extract_shared_model`): every extractable repeated `WITH` table.
//!    Near-duplicate selects ([`kumosql_analysis::duplicates::near_duplicate_selects`]) are
//!    reported as opportunities; only exact repeats are factored.
//! 4. **Dead upstream** (`reduce` with `rewrite: false`): every model no kept output (and no
//!    table of a usage export) needs any more is dropped.
//!
//! A stage enters the plan only when it changed the state and the state it leaves still proves
//! every kept output against the original. The assembled plan is then run once more from the
//! original through [`apply_plan_with`], whose single final proof is the answer: the same plan
//! given to `apply-plan` gives the same final state and the same verdicts. Nothing is written.

use kumosql_analysis::duplicates::near_duplicate_selects;

use super::stack::{
    apply_plan_with, PlanDocument, PlanInputs, PlanRun, PlanStep, Runner, StandInContracts,
    PLAN_SCHEMA,
};
use super::*;
use crate::shared_models::repeated_ctes;

/// What [`plan_refactor`] reads besides the project and the keep list. Everything is parsed by
/// the caller; nothing is read here.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlanRefactorInputs {
    /// Stand-in contracts. Those in `by_path` are named in the plan's `replace_stand_in` step
    /// (by the path as given), so the plan reads them again on its own.
    pub stand_ins: StandInContracts,
    /// A `kumosql/cube-plan-request/v1` request for the cube stage; without one the outputs are
    /// derived from the aggregate models.
    pub cube_request: Option<Value>,
    pub existing_schemas: Vec<String>,
    pub existing_names: Vec<String>,
    pub existing_tags: Vec<String>,
    /// A convention file's rules, as a JSON object.
    pub conventions: Option<Value>,
    /// Tag to when it runs.
    pub schedules: BTreeMap<String, String>,
}

/// The result of [`plan_refactor`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRefactor {
    /// The plan: the stages that went in, in order. `None` when no stage changed the project.
    pub plan: Option<PlanDocument>,
    /// The plan run from the original, with its final proof.
    pub run: PlanRun,
    /// What each stage found and whether it went into the plan.
    pub stages: Vec<Value>,
    pub notes: Vec<String>,
}

const MIN_NODES: usize = 12;
const NEAR_THRESHOLD: f64 = 0.7;
const MAX_NEAR_CLUSTERS: usize = 25;

/// Plan an architectural refactoring of `files` around `keep`. See the module documentation.
pub fn plan_refactor(
    files: BTreeMap<String, String>,
    keep: &[String],
    options: &ReduceOptions,
    inputs: &PlanRefactorInputs,
) -> Result<PlanRefactor, ReductionError> {
    let keep: Vec<String> = crate::util::dedup_keep_order(keep.iter().cloned());
    if keep.is_empty() && options.keep_policy.keep_file.is_none() {
        return Err(ReductionError(
            "name at least one output to keep, with --keep".into(),
        ));
    }
    let original = load_project_with_graph(
        files.clone(),
        None,
        options.compiled_graph.as_ref(),
        options.generated_marker.as_deref(),
        options.generated_header_lines,
    )?;
    let plan_inputs = PlanInputs {
        stand_ins: inputs.stand_ins.clone(),
    };
    let mut runner = Runner {
        keep: &keep,
        options,
        inputs: &plan_inputs,
        premises: Vec::new(),
        checks: Vec::new(),
        rewrites: Vec::new(),
    };
    let mut state = original.files.clone();
    let mut steps: Vec<PlanStep> = Vec::new();
    let mut stages: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let none = |_: &Value| -> Option<&'static str> { None };

    // 1. stand-ins
    if inputs.stand_ins.is_empty() {
        stages.push(
            json!({"stage": "stand_ins", "op": "replace_stand_in", "included": false,
                           "reason": "no_input", "notes": ["no stand-in contract was supplied"]}),
        );
    } else {
        let step = PlanStep::ReplaceStandIn {
            contract: "all".into(),
            stand_ins: inputs.stand_ins.by_path.keys().cloned().collect(),
        };
        stages.push(run_stage(
            &original,
            &mut runner,
            &mut state,
            &mut steps,
            "stand_ins",
            step,
            json!({}),
            &none,
        )?);
    }

    // 2. cubes
    let cube_step = PlanStep::ApplyCubePlan {
        request: inputs.cube_request.clone(),
        existing_schemas: inputs.existing_schemas.clone(),
        existing_names: inputs.existing_names.clone(),
        existing_tags: inputs.existing_tags.clone(),
        conventions: inputs.conventions.clone(),
        schedules: inputs.schedules.clone(),
    };
    let costs_more = |detail: &Value| {
        detail["savings"]["savings"]
            .as_f64()
            .is_some_and(|s| s < 0.0)
            .then_some("no_savings")
    };
    stages.push(run_stage(
        &original,
        &mut runner,
        &mut state,
        &mut steps,
        "cube_plan",
        cube_step,
        json!({}),
        &costs_more,
    )?);

    // 3. shared models: exact repeats are factored, near duplicates reported
    let pipeline = kumosql_pipeline::load_from_files(&state, None)
        .map_err(|e| ReductionError(e.to_string()))?;
    let repeated: Vec<Value> = repeated_ctes(&pipeline, &state, MIN_NODES)
        .into_iter()
        .map(|g| json!({"group": g.id, "extractable": g.extractable()}))
        .collect();
    let near: Vec<Value> = near_duplicate_selects(&pipeline, MIN_NODES, NEAR_THRESHOLD)
        .into_iter()
        .take(MAX_NEAR_CLUSTERS)
        .map(|c| {
            let mut models: Vec<String> = c
                .variants
                .iter()
                .flat_map(|v| v.occurrences.iter().map(|(m, _)| m.clone()))
                .collect();
            models.sort();
            models.dedup();
            json!({"kind": c.kind, "variants": c.variants.len(), "models": models,
                   "min_similarity": (c.min_similarity() * 1000.0).round() / 1000.0})
        })
        .collect();
    let opportunities = json!({"repeated_ctes": repeated, "near_duplicates": near});
    if repeated.iter().any(|g| g["extractable"] == true) {
        let step = PlanStep::ExtractSharedModel {
            group: "all".into(),
            name: None,
            kind: None,
            min_nodes: None,
        };
        stages.push(run_stage(
            &original,
            &mut runner,
            &mut state,
            &mut steps,
            "shared_models",
            step,
            json!({"opportunities": opportunities}),
            &none,
        )?);
    } else {
        stages.push(
            json!({"stage": "shared_models", "op": "extract_shared_model",
                           "included": false, "reason": "no_input",
                           "notes": ["no extractable repeated WITH table"],
                           "opportunities": opportunities}),
        );
    }

    // 4. dead upstream
    let sweep = PlanStep::Reduce {
        exclude_moves: Vec::new(),
        pin: Vec::new(),
        rewrite: false,
        factor: false,
        new_table_type: None,
        max_seconds: None,
        max_attempts: None,
    };
    stages.push(run_stage(
        &original,
        &mut runner,
        &mut state,
        &mut steps,
        "dead_upstream",
        sweep,
        json!({}),
        &none,
    )?);

    let plan = (!steps.is_empty()).then(|| PlanDocument {
        schema: Some(PLAN_SCHEMA.to_string()),
        keep: keep.clone(),
        steps,
    });
    let run = match &plan {
        Some(plan) => apply_plan_with(files, plan, &[], options, &plan_inputs)?,
        None => {
            notes.push("no stage changed the project, so the plan has no steps".into());
            let verification = verify_loaded_plain(&original, &keep, options)?;
            PlanRun {
                steps: Vec::new(),
                verification,
                result: original.files.clone(),
                stand_in_checks: runner.checks.clone(),
                stand_in_rewrites: Vec::new(),
            }
        }
    };
    if run.result != state {
        notes.push(
            "running the plan from the original did not end in the state the stages reached".into(),
        );
    }
    let mut run = run;
    // the checks of the stages that did not enter the plan are reported too
    for check in runner.checks {
        if !run.stand_in_checks.contains(&check) {
            run.stand_in_checks.push(check);
        }
    }
    Ok(PlanRefactor {
        plan,
        run,
        stages,
        notes,
    })
}

/// Try one stage on `state`: it enters the plan (and `state` moves on) only when it applied, its
/// gate lets it through, and the state it leaves still proves every kept output against the
/// original.
#[allow(clippy::too_many_arguments)]
fn run_stage(
    original: &Project,
    runner: &mut Runner<'_>,
    state: &mut BTreeMap<String, String>,
    steps: &mut Vec<PlanStep>,
    name: &str,
    step: PlanStep,
    extra: Value,
    gate: &dyn Fn(&Value) -> Option<&'static str>,
) -> Result<Value, ReductionError> {
    let mut trial = state.clone();
    let premises = runner.premises.len();
    let report = runner.run(steps.len() + 1, &step, &mut trial)?;
    let mut row = json!({"stage": name, "op": step.op(), "status": report.status,
                         "changed_files": report.changed_files, "notes": report.notes,
                         "detail": report.detail});
    if let Some(verdict) = &report.step_verdict {
        row["step_verdict"] = json!(verdict);
    }
    if let Value::Object(map) = extra {
        for (k, v) in map {
            row[k] = v;
        }
    }
    let refused = if report.status != "applied" {
        Some(if report.status == "no_change" {
            "no_change"
        } else {
            "not_applied"
        })
    } else if let Some(why) = gate(&row["detail"]) {
        Some(why)
    } else {
        let proof = runner.prove(original, trial.clone())?;
        if !proof.verified() {
            row["unproved"] = json!(proof
                .outputs
                .iter()
                .filter(|o| !o.holds())
                .map(|o| json!({"model": o.model, "label": o.label, "reason": o.reason}))
                .collect::<Vec<_>>());
        }
        (!proof.verified()).then_some("not_proved")
    };
    match refused {
        Some(why) => {
            runner.premises.truncate(premises);
            row["included"] = json!(false);
            row["reason"] = json!(why);
        }
        None => {
            *state = trial;
            steps.push(step);
            row["included"] = json!(true);
        }
    }
    Ok(row)
}

fn verify_loaded_plain(
    original: &Project,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<super::verify::Verification, ReductionError> {
    super::verify::verify_loaded(original, original.files.clone(), keep, options)
}
