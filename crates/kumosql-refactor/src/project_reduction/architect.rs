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
//!
//! # Time budget
//!
//! With [`ReduceOptions::deadline`] (`--max-seconds`) the whole run shares one deadline: every
//! prover call stops at it (a call cut short is "not proved", never a proof), each reduction's
//! search gets only the time left, and the deadline is checked before each stage. A stage it
//! leaves no time for is skipped (`reason: "budget_exhausted"`, listed in
//! [`PlanRefactor::skipped_stages`]); a stage it cuts short is not included, with the same reason.
//! When no time is left for the final run from the original, the plan's verdicts are those of the
//! last included stage's proof, which already proved that same final state against the original.
//! [`PlanRefactor::budget_exhausted`] marks such a partial, best-effort result.

use kumosql_analysis::duplicates::near_duplicate_selects;

use super::stack::{
    PlanDocument, PlanInputs, PlanRun, PlanStep, Runner, StandInContracts, StepReport, PLAN_SCHEMA,
};
use super::verify::Verification;
use super::*;
use crate::shared_models::{repeated_ctes, RepeatedCte};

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
    /// The time budget ([`ReduceOptions::deadline`]) ran out: some stage was skipped or cut short,
    /// or the final run was. The plan is partial and best effort.
    pub budget_exhausted: bool,
    /// The stages the budget left no time to start, in order.
    pub skipped_stages: Vec<String>,
}

/// The row of a stage the time budget left no time to start.
fn skipped_stage(name: &str, op: &str) -> Value {
    json!({"stage": name, "op": op, "included": false, "reason": "budget_exhausted",
           "notes": ["the time budget (--max-seconds) ran out before this stage started"]})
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
    if keep.is_empty() && !options.keep_policy.has_roots() {
        return Err(ReductionError(
            "name at least one keep root: --keep, --keep-file, --usage, --protect-schema or --protect-name".into(),
        ));
    }
    // one deadline for every stage, every proof and the final run
    let _budget = options.deadline_scope();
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
    let mut state_is_original = true;
    let mut steps: Vec<PlanStep> = Vec::new();
    let mut stages: Vec<Value> = Vec::new();
    let notes: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    // the step report and the proof of the last stage that entered the plan
    let mut last: Option<(Vec<StepReport>, Verification)> = None;

    let none = |_: &Value| -> Option<&'static str> { None };

    // 1. stand-ins
    if inputs.stand_ins.is_empty() {
        stages.push(
            json!({"stage": "stand_ins", "op": "replace_stand_in", "included": false,
                           "reason": "no_input", "notes": ["no stand-in contract was supplied"]}),
        );
    } else if options.budget_exhausted() {
        stages.push(skipped_stage("stand_ins", "replace_stand_in"));
        skipped.push("stand_ins".into());
    } else {
        let row = run_stage(
            &original,
            &mut runner,
            &mut state,
            &mut steps,
            &mut last,
            "stand_ins",
            PlanStep::ReplaceStandIn {
                contract: "all".into(),
                stand_ins: inputs.stand_ins.by_path.keys().cloned().collect(),
            },
            json!({}),
            &none,
            state_is_original.then_some(&original.pipeline),
            None,
        )?;
        if row["included"] == true
            && row["changed_files"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            state_is_original = false;
        }
        stages.push(row);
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
    if options.budget_exhausted() {
        stages.push(skipped_stage("cube_plan", cube_step.op()));
        skipped.push("cube_plan".into());
    } else {
        let row = run_stage(
            &original,
            &mut runner,
            &mut state,
            &mut steps,
            &mut last,
            "cube_plan",
            cube_step,
            json!({}),
            &costs_more,
            state_is_original.then_some(&original.pipeline),
            None,
        )?;
        if row["included"] == true
            && row["changed_files"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            state_is_original = false;
        }
        stages.push(row);
    }

    // 3. shared models: exact repeats are factored, near duplicates reported
    if options.budget_exhausted() {
        stages.push(skipped_stage("shared_models", "extract_shared_model"));
        skipped.push("shared_models".into());
    } else {
        shared_models_stage(
            &original,
            &mut runner,
            &mut state,
            &mut state_is_original,
            &mut steps,
            &mut last,
            &mut stages,
        )?;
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
    if options.budget_exhausted() {
        stages.push(skipped_stage("dead_upstream", sweep.op()));
        skipped.push("dead_upstream".into());
    } else {
        let row = run_stage(
            &original,
            &mut runner,
            &mut state,
            &mut steps,
            &mut last,
            "dead_upstream",
            sweep,
            json!({}),
            &none,
            state_is_original.then_some(&original.pipeline),
            None,
        )?;
        stages.push(row);
    }
    finish(
        &keep, options, &original, runner, state, steps, stages, notes, skipped, last,
    )
}

/// Stage 3: factor exact repeated `WITH` tables into shared models; report near duplicates.
fn shared_models_stage(
    original: &Project,
    runner: &mut Runner<'_>,
    state: &mut BTreeMap<String, String>,
    state_is_original: &mut bool,
    steps: &mut Vec<PlanStep>,
    last: &mut Option<(Vec<StepReport>, Verification)>,
    stages: &mut Vec<Value>,
) -> Result<(), ReductionError> {
    let none = |_: &Value| -> Option<&'static str> { None };
    // the analysis below is not a proof, so the deadline is checked between its parts
    let cut_short = |stages: &mut Vec<Value>| {
        let mut row = skipped_stage("shared_models", "extract_shared_model");
        row["notes"] = json!([
            "the time budget (--max-seconds) ran out while repeated queries were being looked for"
        ]);
        stages.push(row);
    };
    let loaded;
    let pipeline: &Pipeline = if *state_is_original {
        &original.pipeline
    } else {
        loaded = kumosql_pipeline::load_from_files(state, None)
            .map_err(|e| ReductionError(e.to_string()))?;
        &loaded
    };
    if runner.options.budget_exhausted() {
        cut_short(stages);
        return Ok(());
    }
    let groups = repeated_ctes(pipeline, state, MIN_NODES);
    let repeated: Vec<Value> = groups
        .iter()
        .map(|g| json!({"group": g.id, "extractable": g.extractable()}))
        .collect();
    if runner.options.budget_exhausted() {
        cut_short(stages);
        return Ok(());
    }
    let near: Vec<Value> = near_duplicate_selects(pipeline, MIN_NODES, NEAR_THRESHOLD)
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
    if runner.options.budget_exhausted() {
        cut_short(stages);
        return Ok(());
    }
    if repeated.iter().any(|g| g["extractable"] == true) {
        let step = PlanStep::ExtractSharedModel {
            group: "all".into(),
            name: None,
            kind: None,
            min_nodes: None,
        };
        let row = run_stage(
            original,
            runner,
            state,
            steps,
            last,
            "shared_models",
            step,
            json!({"opportunities": opportunities}),
            &none,
            Some(pipeline),
            Some(groups),
        )?;
        if row["included"] == true
            && row["changed_files"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            *state_is_original = false;
        }
        stages.push(row);
    } else {
        stages.push(
            json!({"stage": "shared_models", "op": "extract_shared_model",
                           "included": false, "reason": "no_input",
                           "notes": ["no extractable repeated WITH table"],
                           "opportunities": opportunities}),
        );
    }
    Ok(())
}

/// Assemble the plan from the included stages, reusing the last included stage's already-verified
/// proof of the final state against the original.
#[allow(clippy::too_many_arguments)]
fn finish(
    keep: &[String],
    options: &ReduceOptions,
    original: &Project,
    runner: Runner<'_>,
    state: BTreeMap<String, String>,
    steps: Vec<PlanStep>,
    stages: Vec<Value>,
    mut notes: Vec<String>,
    skipped: Vec<String>,
    last: Option<(Vec<StepReport>, Verification)>,
) -> Result<PlanRefactor, ReductionError> {
    let plan = (!steps.is_empty()).then(|| PlanDocument {
        schema: Some(PLAN_SCHEMA.to_string()),
        keep: keep.to_vec(),
        steps,
    });
    let mut run = match (&plan, last) {
        (Some(_), Some((reports, verification))) => {
            if options.budget_exhausted() {
                notes.push(
                    "the time budget (--max-seconds) ran out before the plan was run again from the original: the verdicts are those of the last included stage's proof of the same final state against the original"
                        .into(),
                );
            }
            // the rewrites of the stages that entered the plan, as apply_plan_with lists them
            let rewrites: Vec<Value> = reports
                .iter()
                .filter_map(|r| r.detail["stand_in_rewrites"].as_array())
                .flatten()
                .cloned()
                .collect();
            PlanRun {
                steps: reports,
                verification,
                result: state,
                stand_in_checks: runner.checks.clone(),
                stand_in_rewrites: rewrites,
                budget_exhausted: options.budget_exhausted(),
                skipped_steps: Vec::new(),
            }
        }
        _ => {
            notes.push("no stage changed the project, so the plan has no steps".into());
            let verification = verify_loaded_plain(original, keep, options)?;
            PlanRun {
                steps: Vec::new(),
                verification,
                result: original.files.clone(),
                stand_in_checks: runner.checks.clone(),
                stand_in_rewrites: Vec::new(),
                budget_exhausted: options.budget_exhausted(),
                skipped_steps: Vec::new(),
            }
        }
    };
    // the checks of the stages that did not enter the plan are reported too
    for check in runner.checks {
        if !run.stand_in_checks.contains(&check) {
            run.stand_in_checks.push(check);
        }
    }
    let budget_exhausted = run.budget_exhausted
        || !skipped.is_empty()
        || stages.iter().any(|s| s["reason"] == "budget_exhausted");
    if budget_exhausted {
        notes.push(if skipped.is_empty() {
            "the time budget (--max-seconds) ran out: the plan is partial, a proof cut short counts as not proved".to_string()
        } else {
            format!(
                "the time budget (--max-seconds) ran out: the plan is partial, and these stages did not run: {}",
                skipped.join(", ")
            )
        });
    }
    Ok(PlanRefactor {
        plan,
        run,
        stages,
        notes,
        budget_exhausted,
        skipped_stages: skipped,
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
    last: &mut Option<(Vec<StepReport>, Verification)>,
    name: &str,
    step: PlanStep,
    extra: Value,
    gate: &dyn Fn(&Value) -> Option<&'static str>,
    cached_pipeline: Option<&Pipeline>,
    precomputed_repeated: Option<Vec<RepeatedCte>>,
) -> Result<Value, ReductionError> {
    let mut trial = state.clone();
    let premises = runner.premises.len();
    let report = runner.run_with_cache(
        steps.len() + 1,
        &step,
        &mut trial,
        cached_pipeline,
        precomputed_repeated,
    )?;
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
    let mut proved = None;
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
        let verified = proof.verified();
        proved = Some(proof);
        (!verified).then_some("not_proved")
    };
    match refused {
        Some(why) => {
            runner.premises.truncate(premises);
            row["included"] = json!(false);
            // a stage the deadline cut short says so, whatever it got to
            row["reason"] = json!(if runner.options.budget_exhausted() {
                "budget_exhausted"
            } else {
                why
            });
        }
        None => {
            *state = trial;
            steps.push(step);
            row["included"] = json!(true);
            if let Some(proof) = proved {
                let mut reports = last.take().map(|(r, _)| r).unwrap_or_default();
                reports.push(report);
                *last = Some((reports, proof));
            }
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
