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
//! every kept output against the original. A stage that does not is tried again in parts (one
//! stand-in contract, one cube consumer with the cubes it reads, one repeated `WITH` table at a
//! time), each on the parts already kept, so what stays is proved as one state and a part that
//! needs a dropped one is dropped too. What could not be proved is in
//! [`PlanRefactor::unproven`] with its files and a check query. The assembled plan is then run once more from the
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
    PlanDocument, PlanInputs, PlanRun, PlanStep, Runner, StandInContracts, StepReport, MAX_STEPS,
    PLAN_SCHEMA,
};
use super::verify::{file_changes, Verification};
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
    /// The changes that could not be proved and are left out of the plan:
    /// `{stage, step, after_steps, unproved, files, diff, checks}`. `files` apply to the project
    /// after the first `after_steps` steps of the plan; each check query returns `violations`,
    /// 0 when that output has the same rows as in the original.
    pub unproven: Vec<Value>,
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
    let mut kept = Kept {
        state: original.files.clone(),
        steps: Vec::new(),
        last: None,
        unproven: Vec::new(),
    };
    let mut state_is_original = true;
    let mut stages: Vec<Value> = Vec::new();
    let notes: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();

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
        let paths: Vec<String> = inputs.stand_ins.by_path.keys().cloned().collect();
        let row = run_in_parts(
            &original,
            &mut runner,
            &mut kept,
            "stand_ins",
            PlanStep::ReplaceStandIn {
                contract: "all".into(),
                stand_ins: paths.clone(),
            },
            json!({}),
            &none,
            state_is_original.then_some(&original.pipeline),
            None,
            |_| {
                let ids = crate::util::dedup_keep_order(
                    inputs
                        .stand_ins
                        .shared
                        .iter()
                        .chain(inputs.stand_ins.by_path.values().flatten())
                        .map(|c| c.id.clone()),
                );
                ids.into_iter()
                    .map(|contract| PlanStep::ReplaceStandIn {
                        contract,
                        stand_ins: paths.clone(),
                    })
                    .collect()
            },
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
        let row = run_in_parts(
            &original,
            &mut runner,
            &mut kept,
            "cube_plan",
            cube_step,
            json!({}),
            &costs_more,
            state_is_original.then_some(&original.pipeline),
            None,
            |rejected| {
                rejected.map_or_else(Vec::new, |(state, trial)| consumer_edits(state, trial))
            },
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
            &mut kept,
            &mut state_is_original,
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
        let row = run_in_parts(
            &original,
            &mut runner,
            &mut kept,
            "dead_upstream",
            sweep,
            json!({}),
            &none,
            state_is_original.then_some(&original.pipeline),
            None,
            |_| Vec::new(),
        )?;
        stages.push(row);
    }
    finish(
        &keep, options, &original, runner, kept, stages, notes, skipped,
    )
}

/// Stage 3: factor exact repeated `WITH` tables into shared models; report near duplicates.
fn shared_models_stage(
    original: &Project,
    runner: &mut Runner<'_>,
    kept: &mut Kept,
    state_is_original: &mut bool,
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
        loaded = kumosql_pipeline::load_from_files(&kept.state, None)
            .map_err(|e| ReductionError(e.to_string()))?;
        &loaded
    };
    if runner.options.budget_exhausted() {
        cut_short(stages);
        return Ok(());
    }
    let groups = repeated_ctes(pipeline, &kept.state, MIN_NODES);
    let parts: Vec<PlanStep> = groups
        .iter()
        .filter(|g| g.extractable())
        .map(|g| PlanStep::ExtractSharedModel {
            group: g.id.clone(),
            name: None,
            kind: None,
            min_nodes: None,
        })
        .collect();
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
        let row = run_in_parts(
            original,
            runner,
            kept,
            "shared_models",
            step,
            json!({"opportunities": opportunities}),
            &none,
            Some(pipeline),
            Some(groups),
            |_| parts,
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
    kept: Kept,
    stages: Vec<Value>,
    mut notes: Vec<String>,
    skipped: Vec<String>,
) -> Result<PlanRefactor, ReductionError> {
    let Kept {
        state,
        steps,
        last,
        unproven,
    } = kept;
    if !unproven.is_empty() {
        notes.push(format!(
            "{} change(s) could not be proved and are left out of the plan: see unproven, and run \
             its check queries before applying any by hand",
            unproven.len()
        ));
    }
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
        unproven,
        notes,
        budget_exhausted,
        skipped_stages: skipped,
    })
}

/// The plan so far, and what was left out of it.
struct Kept {
    /// The files after the steps.
    state: BTreeMap<String, String>,
    steps: Vec<PlanStep>,
    /// The step reports and the proof of the last step that entered the plan.
    last: Option<(Vec<StepReport>, Verification)>,
    unproven: Vec<Value>,
}

/// A step that changed the project and was not proved.
struct Rejected {
    trial: BTreeMap<String, String>,
    /// `(output, why it did not hold)`.
    failing: Vec<(String, String)>,
}

/// Try one step on the kept state: it enters the plan (and the state moves on) only when it
/// applied, its gate lets it through, and the state it leaves still proves every kept output
/// against the original.
#[allow(clippy::too_many_arguments)]
fn run_stage(
    original: &Project,
    runner: &mut Runner<'_>,
    kept: &mut Kept,
    name: &str,
    step: PlanStep,
    extra: Value,
    gate: &dyn Fn(&Value) -> Option<&'static str>,
    cached_pipeline: Option<&Pipeline>,
    precomputed_repeated: Option<Vec<RepeatedCte>>,
) -> Result<(Value, Option<Rejected>), ReductionError> {
    let mut trial = kept.state.clone();
    let premises = runner.premises.len();
    let report = runner.run_with_cache(
        kept.steps.len() + 1,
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
    let mut failing = Vec::new();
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
            let unproved: Vec<_> = proof.outputs.iter().filter(|o| !o.holds()).collect();
            row["unproved"] = json!(unproved
                .iter()
                .map(|o| json!({"model": o.model, "label": o.label, "reason": o.reason}))
                .collect::<Vec<_>>());
            failing = unproved
                .iter()
                .map(|o| (o.model.clone(), o.reason.clone()))
                .collect();
        }
        let verified = proof.verified();
        proved = Some(proof);
        (!verified).then_some("not_proved")
    };
    let mut rejected = None;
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
            if why == "not_proved" {
                rejected = Some(Rejected { trial, failing });
            }
        }
        None => {
            kept.state = trial;
            kept.steps.push(step);
            row["included"] = json!(true);
            if let Some(proof) = proved {
                let mut reports = kept.last.take().map(|(r, _)| r).unwrap_or_default();
                reports.push(report);
                kept.last = Some((reports, proof));
            }
        }
    }
    Ok((row, rejected))
}

/// Record a step that was not proved: what it changes and how to check it.
fn leave_out(original: &Project, kept: &mut Kept, name: &str, step: &PlanStep, it: Rejected) {
    let proposed = kumosql_pipeline::load_from_files(&it.trial, None).ok();
    let mut entry = super::unproven::entry(
        &kept.state,
        &it.trial,
        &original.pipeline,
        proposed.as_ref(),
        &it.failing,
    );
    entry["stage"] = json!(name);
    entry["step"] = serde_json::to_value(step).unwrap_or(Value::Null);
    entry["after_steps"] = json!(kept.steps.len());
    entry["unproved"] = json!(it
        .failing
        .iter()
        .map(|(model, reason)| json!({"model": model, "reason": reason}))
        .collect::<Vec<_>>());
    kept.unproven.push(entry);
}

/// [`run_stage`] for a whole stage; when it cannot be proved, or not applied, try the steps
/// `parts` names one at a time (given the kept state and the rejected one, when there is one).
#[allow(clippy::too_many_arguments)]
fn run_in_parts(
    original: &Project,
    runner: &mut Runner<'_>,
    kept: &mut Kept,
    name: &str,
    step: PlanStep,
    extra: Value,
    gate: &dyn Fn(&Value) -> Option<&'static str>,
    cached_pipeline: Option<&Pipeline>,
    precomputed_repeated: Option<Vec<RepeatedCte>>,
    parts: impl FnOnce(Option<(&BTreeMap<String, String>, &BTreeMap<String, String>)>) -> Vec<PlanStep>,
) -> Result<Value, ReductionError> {
    let (mut row, rejected) = run_stage(
        original,
        runner,
        kept,
        name,
        step.clone(),
        extra,
        gate,
        cached_pipeline,
        precomputed_repeated,
    )?;
    let parts = if row["reason"] == "not_proved" || row["reason"] == "not_applied" {
        parts(rejected.as_ref().map(|r| (&kept.state, &r.trial)))
    } else {
        Vec::new()
    };
    if parts.len() < 2 {
        if let Some(it) = rejected {
            leave_out(original, kept, name, &step, it);
        }
        return Ok(row);
    }
    let mut units: Vec<Value> = Vec::new();
    let mut changed: BTreeSet<String> = BTreeSet::new();
    let (mut included, mut dropped) = (0usize, 0usize);
    for part in parts {
        if runner.options.budget_exhausted() || kept.steps.len() >= MAX_STEPS {
            dropped += 1;
            units.push(json!({"step": part, "included": false, "reason": "budget_exhausted"}));
            continue;
        }
        let (unit, rejected) = run_stage(
            original,
            runner,
            kept,
            name,
            part.clone(),
            json!({}),
            gate,
            None,
            None,
        )?;
        let mut entry = json!({"step": part, "included": unit["included"]});
        for field in ["reason", "unproved", "changed_files", "notes"] {
            if !unit[field].is_null() {
                entry[field] = unit[field].clone();
            }
        }
        units.push(entry);
        if unit["included"] == true {
            included += 1;
            changed.extend(
                unit["changed_files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f.as_str().map(str::to_string)),
            );
        } else {
            dropped += 1;
            if let Some(it) = rejected {
                leave_out(original, kept, name, &part, it);
            }
        }
    }
    row["units"] = json!(units);
    if included > 0 {
        row["included"] = json!(true);
        row["status"] = json!("applied");
        row["changed_files"] = json!(changed);
        if let Some(object) = row.as_object_mut() {
            object.remove("unproved");
            object.remove("step_verdict");
            object.remove("detail");
            object.remove("reason");
        }
        if dropped > 0 {
            row["reason"] = json!("partially_proven");
        }
    }
    Ok(row)
}

/// One `edit` step for each model a cube patch rewrites, with the added files it reads (and
/// those that only read them, such as their assertions).
fn consumer_edits(
    state: &BTreeMap<String, String>,
    trial: &BTreeMap<String, String>,
) -> Vec<PlanStep> {
    let Ok(pipeline) = kumosql_pipeline::load_from_files(trial, None) else {
        return Vec::new();
    };
    let changes = file_changes(state, trial);
    let added: BTreeSet<&str> = changes
        .iter()
        .filter(|c| c.action == "add")
        .map(|c| c.path.as_str())
        .collect();
    let key_of = |path: &str| {
        pipeline
            .models
            .iter()
            .find(|(_, m)| m.path.as_deref() == Some(path))
            .map(|(k, _)| k.clone())
    };
    let upstream = pipeline.upstream();
    let mut parts = Vec::new();
    for change in changes.iter().filter(|c| c.action == "modify") {
        let Some(key) = key_of(&change.path) else {
            continue;
        };
        let mut files: BTreeMap<String, Option<String>> =
            BTreeMap::from([(change.path.clone(), trial.get(&change.path).cloned())]);
        let mut todo = vec![key];
        let mut seen = BTreeSet::new();
        while let Some(model) = todo.pop() {
            for parent in upstream.get(&model).into_iter().flatten() {
                let Some(path) = pipeline.models.get(parent).and_then(|m| m.path.as_deref()) else {
                    continue;
                };
                if added.contains(path) && seen.insert(parent.clone()) {
                    files.insert(path.to_string(), trial.get(path).cloned());
                    todo.push(parent.clone());
                }
            }
        }
        for (reader, model) in &pipeline.models {
            let reads_added = upstream
                .get(reader)
                .is_some_and(|parents| parents.iter().any(|p| seen.contains(p)));
            if let Some(path) = model.path.as_deref() {
                if reads_added && added.contains(path) {
                    files.insert(path.to_string(), trial.get(path).cloned());
                }
            }
        }
        parts.push(PlanStep::Edit { files });
    }
    parts
}

fn verify_loaded_plain(
    original: &Project,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<super::verify::Verification, ReductionError> {
    super::verify::verify_loaded(original, original.files.clone(), keep, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each rewritten consumer goes with the cube it reads and that cube's assertion, so dropping
    /// one consumer leaves the other's files complete.
    #[test]
    fn a_cube_patch_splits_by_consumer() {
        let files = |entries: &[(&str, &str)]| -> BTreeMap<String, String> {
            entries
                .iter()
                .map(|(p, t)| (p.to_string(), t.to_string()))
                .collect()
        };
        let base = [
            (
                "workflow_settings.yaml",
                "defaultProject: shop\ndefaultDataset: reporting\n",
            ),
            (
                "definitions/orders.sqlx",
                "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"orders\" }\n",
            ),
            (
                "definitions/a.sqlx",
                "config { type: \"table\" }\nSELECT COUNT(*) AS n FROM ${ref(\"orders\")}\n",
            ),
            (
                "definitions/b.sqlx",
                "config { type: \"table\" }\nSELECT SUM(x) AS s FROM ${ref(\"orders\")}\n",
            ),
        ];
        let state = files(&base);
        let mut trial = state.clone();
        trial.extend(files(&[
            (
                "definitions/a.sqlx",
                "config { type: \"table\" }\nSELECT n FROM ${ref(\"cube_a\")}\n",
            ),
            (
                "definitions/b.sqlx",
                "config { type: \"table\" }\nSELECT s FROM ${ref(\"cube_b\")}\n",
            ),
            (
                "definitions/cube_a.sqlx",
                "config { type: \"table\" }\nSELECT COUNT(*) AS n FROM ${ref(\"orders\")}\n",
            ),
            (
                "definitions/cube_b.sqlx",
                "config { type: \"table\" }\nSELECT SUM(x) AS s FROM ${ref(\"orders\")}\n",
            ),
            (
                "definitions/cube_a_check.sqlx",
                "config { type: \"assertion\" }\nSELECT n FROM ${ref(\"cube_a\")} WHERE n < 0\n",
            ),
        ]));
        let paths: Vec<Vec<String>> = consumer_edits(&state, &trial)
            .into_iter()
            .map(|step| match step {
                PlanStep::Edit { files } => files.into_keys().collect(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            paths,
            [
                vec![
                    "definitions/a.sqlx",
                    "definitions/cube_a.sqlx",
                    "definitions/cube_a_check.sqlx"
                ],
                vec!["definitions/b.sqlx", "definitions/cube_b.sqlx"],
            ]
        );
    }
}
