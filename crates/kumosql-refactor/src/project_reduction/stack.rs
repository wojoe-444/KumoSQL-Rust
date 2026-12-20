//! Stack transformations, then prove the final project against the original in one step.
//!
//! A real clean-up is several steps: reduce, then extract a repeated query into a shared model,
//! then maybe edit by hand. Each tool proves a step against *its own* starting state, so the final
//! project is never proved against the original. A **plan** lists the steps in order
//! ([`PlanDocument`], documented by the JSON Schema `kumosql schema apply-plan` prints under
//! `$defs.plan`). [`apply_plan`] applies them in memory, one after the other, and then proves
//! every kept output of the *final* state against the *original* files with
//! [`verify_states`](super::verify::verify_states).
//!
//! # Soundness
//!
//! The verdicts of the result come only from that last proof of final-against-original. The
//! verdict a step reports for itself (`step_verdict`) is information about that step's own
//! start and end states; it is never combined into the answer. Two steps that are each proved
//! against their own start can still leave a project that differs from the original (the first
//! step's output was not equal to the original, or a hand edit sits between them); the final
//! proof sees that, because it never looks at the steps.
//!
//! # Steps
//!
//! * `reduce`: [`reduce_files`] on the current state with the plan's keep list, applied when it
//!   verified (otherwise the step reports `not_applied` and the state is unchanged). Takes
//!   `exclude_moves` and `pin`.
//! * `extract_shared_model`: [`crate::shared_models::extract_shared_model`] for one repeated
//!   query group (`group`: its id), or `"all"` for every extractable group, one after the other.
//! * `edit`: replace, add (text) or delete (`null`) whole files. This is a hand edit written down
//!   in the plan; nothing about it is trusted, the final proof decides whether it kept the outputs.
//!
//! Nothing is written. [`PlanRun::apply`] writes the final state into a copy of the project, only
//! when the caller asks and only when every kept output is proved (or unchanged) under the admission policy of the run.

use serde::{Deserialize, Serialize};

use super::verify::{file_changes, verify_loaded, Verification};
use super::*;
use crate::shared_models::{extract_shared_model, repeated_ctes, ExtractOptions};

/// The `schema` member of a plan file.
pub const PLAN_SCHEMA: &str = "kumosql/plan/v1";

/// The most steps a plan may hold.
pub const MAX_STEPS: usize = 32;

/// The most groups one `"group": "all"` step extracts.
const MAX_GROUPS_PER_STEP: usize = 25;

/// A plan: the outputs to keep, and the steps to apply in order.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Outputs that must stay (names or paths, `auto` as for `reduce --keep`).
    #[serde(default)]
    pub keep: Vec<String>,
    pub steps: Vec<PlanStep>,
}

/// One transformation of a plan.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlanStep {
    Reduce {
        #[serde(default)]
        exclude_moves: Vec<String>,
        #[serde(default)]
        pin: Vec<String>,
        /// `false`: only delete what no kept output needs.
        #[serde(default = "yes")]
        rewrite: bool,
        #[serde(default = "yes")]
        factor: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_table_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_seconds: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_attempts: Option<u64>,
    },
    ExtractSharedModel {
        /// A group id from `shared-models`, or `all`.
        group: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// Smallest query (in syntax nodes) worth extracting (default 12).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_nodes: Option<usize>,
    },
    Edit {
        /// Path to the new text, or `null` to delete the file.
        files: BTreeMap<String, Option<String>>,
    },
}

fn yes() -> bool {
    true
}

impl PlanStep {
    pub fn op(&self) -> &'static str {
        match self {
            PlanStep::Reduce { .. } => "reduce",
            PlanStep::ExtractSharedModel { .. } => "extract_shared_model",
            PlanStep::Edit { .. } => "edit",
        }
    }
}

/// Read a plan file's text. Refuses anything that is not a valid plan, without echoing it.
pub fn parse_plan(text: &str) -> Result<PlanDocument, ReductionError> {
    let plan: PlanDocument = serde_json::from_str(text)
        .map_err(|e| ReductionError(format!("the plan is not valid: {}", short(&e.to_string()))))?;
    if let Some(schema) = &plan.schema {
        if schema != PLAN_SCHEMA {
            return Err(ReductionError(format!(
                "the plan's schema must be {PLAN_SCHEMA}"
            )));
        }
    }
    if plan.steps.is_empty() {
        return Err(ReductionError("the plan has no steps".into()));
    }
    if plan.steps.len() > MAX_STEPS {
        return Err(ReductionError(format!(
            "the plan has more than {MAX_STEPS} steps"
        )));
    }
    for (index, step) in plan.steps.iter().enumerate() {
        let bad = |why: &str| ReductionError(format!("step {}: {why}", index + 1));
        match step {
            PlanStep::Reduce {
                new_table_type,
                max_seconds,
                ..
            } => {
                if new_table_type
                    .as_deref()
                    .is_some_and(|t| !matches!(t, "view" | "table"))
                {
                    return Err(bad("new_table_type must be view or table"));
                }
                if max_seconds.is_some_and(|s| !(1.0..=3600.0).contains(&s)) {
                    return Err(bad("max_seconds must be from 1 to 3600"));
                }
            }
            PlanStep::ExtractSharedModel { group, kind, .. } => {
                if group.trim().is_empty() {
                    return Err(bad("name the group to extract, or all"));
                }
                if kind
                    .as_deref()
                    .is_some_and(|k| !crate::shared_models::KINDS.contains(&k))
                {
                    return Err(bad("kind must be view or table"));
                }
            }
            PlanStep::Edit { files } => {
                if files.is_empty() {
                    return Err(bad("an edit step names at least one file"));
                }
                for path in files.keys() {
                    kumosql_core::paths::validate_relative_project_path(path)
                        .map_err(|e| bad(&e.to_string()))?;
                }
            }
        }
    }
    Ok(plan)
}

fn short(text: &str) -> String {
    text.chars().take(160).collect()
}

/// What one step did.
#[derive(Debug, Clone, PartialEq)]
pub struct StepReport {
    /// 1-based position in the plan.
    pub index: usize,
    pub op: &'static str,
    /// `applied`, `no_change` or `not_applied`.
    pub status: &'static str,
    /// The step's own verdict about itself against its own start (`reduce`, `extract_shared_model`):
    /// information only, never part of the final answer.
    pub step_verdict: Option<String>,
    pub changed_files: Vec<String>,
    pub notes: Vec<String>,
    /// Step-specific details: the moves of a reduce, the groups of an extraction.
    pub detail: Value,
}

impl StepReport {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"index": self.index, "op": self.op, "status": self.status,
                             "changed_files": self.changed_files, "notes": self.notes,
                             "detail": self.detail});
        if let Some(verdict) = &self.step_verdict {
            out["step_verdict"] = json!(verdict);
        }
        out
    }
}

/// The result of running a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRun {
    pub steps: Vec<StepReport>,
    /// The final state proved against the original.
    pub verification: Verification,
    /// The final state's files.
    pub result: BTreeMap<String, String>,
}

impl PlanRun {
    /// The original -> final change as one unified diff.
    pub fn patch(&self) -> String {
        self.verification.patch()
    }

    /// Write the final state into `root`, a copy of the original project. This is the only
    /// function here that edits files, through [`ProjectReduction::apply`]: it refuses unless
    /// every kept output is `proven` outright, checks every path first, and writes nothing when
    /// any target changed since the plan ran.
    pub fn apply(&self, root: &Path) -> Result<(), ReductionError> {
        if !self.verification.verified() {
            return Err(ReductionError(
                "not every kept output of the final state is proved against the original; nothing was written".into(),
            ));
        }
        ProjectReduction {
            verified: true,
            files: self.verification.files.clone(),
            ..ProjectReduction::default()
        }
        .apply(root)
    }
}

fn apply_changes(state: &mut BTreeMap<String, String>, changes: &[FileChange]) {
    for change in changes {
        if change.action == "delete" {
            state.remove(&change.path);
        } else {
            state.insert(change.path.clone(), change.after.clone());
        }
    }
}

fn changed_paths(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    file_changes(before, after)
        .into_iter()
        .map(|c| c.path)
        .collect()
}

/// Apply `plan` to `files` (the original project) in memory and prove the final state against
/// the original. `keep` adds to the plan's own keep list. Nothing is read or written.
pub fn apply_plan(
    files: BTreeMap<String, String>,
    plan: &PlanDocument,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<PlanRun, ReductionError> {
    let keep: Vec<String> =
        crate::util::dedup_keep_order(plan.keep.iter().chain(keep.iter()).cloned());
    if keep.is_empty() && options.keep_policy.keep_file.is_none() {
        return Err(ReductionError(
            "name at least one output to keep, in the plan or with --keep".into(),
        ));
    }
    let original = load_project_with_graph(
        files,
        None,
        options.compiled_graph.as_ref(),
        options.generated_marker.as_deref(),
        options.generated_header_lines,
    )?;
    let mut state = original.files.clone();
    let mut steps = Vec::new();
    for (index, step) in plan.steps.iter().enumerate() {
        let before = state.clone();
        let mut report = StepReport {
            index: index + 1,
            op: step.op(),
            status: "applied",
            step_verdict: None,
            changed_files: Vec::new(),
            notes: Vec::new(),
            detail: Value::Null,
        };
        match step {
            PlanStep::Reduce {
                exclude_moves,
                pin,
                rewrite,
                factor,
                new_table_type,
                max_seconds,
                max_attempts,
            } => {
                let mut step_options = options.clone();
                step_options.exclude_moves = exclude_moves.clone();
                step_options.pin = pin.clone();
                step_options.rewrite = *rewrite;
                step_options.factor = *factor;
                step_options.resume = None;
                if let Some(kind) = new_table_type {
                    step_options.new_table_type = kind.clone();
                }
                if let Some(seconds) = max_seconds {
                    step_options.max_seconds = *seconds;
                }
                if max_attempts.is_some() {
                    step_options.max_attempts = *max_attempts;
                }
                let reduction = reduce_files(state.clone(), &keep, &step_options)?;
                report.step_verdict = Some(reduction.verdict().to_string());
                let json = reduction.to_json();
                let mut detail = json!({"moves": reduction.moves});
                for key in ["move_details", "excluded_moves", "pinned"] {
                    if !json[key].is_null() {
                        detail[key] = json[key].clone();
                    }
                }
                report.detail = detail;
                report.notes = reduction.notes.clone();
                if reduction.verified {
                    apply_changes(&mut state, &reduction.files);
                } else {
                    report.status = "not_applied";
                    report.notes.push(
                        "the reduction did not verify against its own start, so it was not applied"
                            .into(),
                    );
                }
            }
            PlanStep::ExtractSharedModel {
                group,
                name,
                kind,
                min_nodes,
            } => {
                let mut extracted = Vec::new();
                let mut failed = false;
                // `all` is the groups the step starts with, each once: extracting a group
                // writes a new repeated shape of its own, which is not for this step to chase
                let all = group == "all";
                let ids: Vec<String> = if all {
                    let pipeline = kumosql_pipeline::load_from_files(&state, None)
                        .map_err(|e| ReductionError(e.to_string()))?;
                    repeated_ctes(&pipeline, &state, min_nodes.unwrap_or(12))
                        .into_iter()
                        .filter(|g| g.extractable())
                        .map(|g| g.id)
                        .take(MAX_GROUPS_PER_STEP)
                        .collect()
                } else {
                    vec![group.clone()]
                };
                for id in ids {
                    let opts = ExtractOptions {
                        name: if all { None } else { name.clone() },
                        kind: kind.clone(),
                        min_nodes: *min_nodes,
                        ..ExtractOptions::default()
                    };
                    match extract_shared_model(&state, &id, &opts) {
                        Ok(patch) if patch.diagnostics.is_empty() => {
                            extracted.push(json!({"group": id, "model": patch.name,
                                "file": patch.new_file, "step_verdict": patch.verdict()}));
                            state.extend(patch.files.clone());
                        }
                        Ok(patch) => {
                            failed = true;
                            report.notes.extend(patch.diagnostics.clone());
                            break;
                        }
                        // an earlier extraction of the same step used this group up
                        Err(_) if all && !extracted.is_empty() => {
                            report.notes.push(format!(
                                "group {id} no longer exists after the groups before it were extracted"
                            ));
                        }
                        Err(error) => {
                            failed = true;
                            report.notes.push(error.to_string());
                            break;
                        }
                    }
                }
                report.step_verdict = extracted
                    .iter()
                    .map(|e| e["step_verdict"].as_str().unwrap_or("unknown").to_string())
                    .max_by_key(|v| match v.as_str() {
                        "proven" => 0,
                        "proven_with_assumptions" => 1,
                        "unknown" => 2,
                        _ => 3,
                    });
                report.detail = json!({"extracted": extracted});
                if failed {
                    // all or nothing: a half-applied step is not what the plan says
                    state = before.clone();
                    report.status = "not_applied";
                } else if extracted.is_empty() {
                    report.status = "no_change";
                    report
                        .notes
                        .push("no repeated query group to extract".into());
                }
            }
            PlanStep::Edit { files } => {
                for (path, text) in files {
                    match text {
                        Some(text) => {
                            state.insert(path.clone(), text.clone());
                        }
                        None => {
                            state.remove(path);
                        }
                    }
                }
                report.detail = json!({"files": files.keys().collect::<Vec<_>>()});
            }
        }
        report.changed_files = changed_paths(&before, &state);
        if report.status == "applied" && report.changed_files.is_empty() {
            report.status = "no_change";
        }
        steps.push(report);
    }
    let verification = verify_loaded(&original, state.clone(), &keep, options)?;
    Ok(PlanRun {
        steps,
        verification,
        result: state,
    })
}
