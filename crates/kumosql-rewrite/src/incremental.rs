//! Rewrite rules applied one at a time, each step verified against the last proven text.
//!
//! [`apply_rules`](crate::apply_rules) verifies every step too, but a step the prover cannot
//! settle taints the whole chain, so the caller falls back to the original text. This module keeps
//! the proven part instead: rules run in their given order, and after each one the new text is
//! compared with the text of the last accepted step. An accepted step (the output is unchanged or
//! proven equivalent and admitted by the policy) becomes the new current text. A rule whose output
//! is not accepted is **skipped**: it is recorded in [`IncrementalResult::skipped`] with its typed
//! reason, and the remaining rules continue from the last accepted text. The result is the
//! composition of accepted steps only, so equivalence follows by transitivity, and a skipped rule
//! can never leak into the output.
//!
//! # Bound on the work
//!
//! A rule is applied to the whole text, so the unit of acceptance is one rule application.
//! The canonical order repeats until a full pass changes nothing, at most [`MAX_PASSES`] passes;
//! any other sequence runs once. Each application runs the rule once and verifies it once (one
//! prover call per changed statement), so a call performs at most `MAX_PASSES * rules` rule
//! applications. A rule skipped on some text is not retried until the text has changed, which
//! keeps a pass that changes nothing from repeating work. A canonical run that reaches the pass
//! limit stops there; the output is still the composition of accepted steps, so it is sound, only
//! possibly not at a fixed point. Time and work limits inside the prover (the [`ProveOptions`]
//! budgets) apply to every verification as they do elsewhere; a step that exhausts one is skipped
//! with the `timeout` or `budget` reason.

use std::collections::BTreeMap;
use std::sync::Arc;

use kumosql_prover::admission::AdmissionPolicy;
use kumosql_prover::assumptions::AssumptionCategory;
use kumosql_prover::{ProveOptions, VerdictReason};
use serde::Serialize;

use crate::engine::{default_registry, RegistryError, RewriteRule, RuleOutput, RuleRegistry};
use crate::rewrite::{
    canonical_rule_order, combine_steps, result_from_output_authorized, verify_rewrite_admitting,
    Authorized, PipelineResult, RewriteResult, Verification,
};

/// The most passes of the canonical order one call runs.
pub const MAX_PASSES: usize = 16;

/// What the prover may use, and what the caller authorizes, for each verified step.
#[derive(Debug, Clone, Default)]
pub struct IncrementalOptions {
    /// Prover options: the schema, declared keys, NOT NULL columns and budgets.
    pub prove: ProveOptions,
    /// What automatic use may rely on beyond an unconditional proof.
    pub policy: AdmissionPolicy,
    /// Admit the execution assumptions too (`--admit execution`).
    pub admit_execution: bool,
    /// Also try to prove a step by congruence when the whole-statement proof fails
    /// (`--congruence`, see [`kumosql_prover::prove_by_congruence`]).
    ///
    /// Same tie-breaking (`--same-tie-breaking`) is [`ProveOptions::same_tie_breaking`] of
    /// [`prove`](Self::prove); [`admit_execution`](Self::admit_execution) implies it.
    pub congruence: bool,
}

/// Why a rule's output was not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipStatus {
    /// The prover could not show the output equivalent, or the proof needs a premise the policy
    /// does not authorize.
    Unproven,
    /// The prover found the output not equivalent.
    Refuted,
    /// The rule did not complete (an unsupported construct, a parse problem).
    Failed,
}

/// A rule whose output was not kept, and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SkippedRule {
    pub rule: String,
    /// The 1-based pass of the canonical order that tried it (1 for any other sequence).
    pub pass: usize,
    pub status: SkipStatus,
    /// A fixed description of the outcome. It never quotes the query.
    pub reason: String,
    /// The typed reason an unproven step stayed open: a closed code, where, and what would settle
    /// it (literals redacted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<VerdictReason>,
}

/// A premise that keeps an [`UnadmittedRewrite`] from being admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingPremise {
    /// The rule whose step needs it.
    pub rule: String,
    /// A stable name such as `runtime_errors`, `unique_key` or `tie_breaking`.
    pub code: String,
    pub premise: String,
    /// The `--admit` category that admits it; `null` when none does.
    pub admit: Option<String>,
    /// A read-only query that returns no rows when the premise holds, for a premise that names
    /// what to read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_sql: Option<String>,
}

/// A rewrite that was found but is **not** proven and admitted. See [`unadmitted_rewrite`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnadmittedRewrite {
    /// The input with every unrefuted rule step applied. Unproven: never apply it unchecked.
    pub sql: String,
    /// `not_admitted` when every step has a proof that rests on premises the policy does not
    /// authorize; `unproven` when some step has no proof.
    pub status: UnadmittedStatus,
    /// The rules that changed `sql`, in order.
    pub rules: Vec<String>,
    pub missing_premises: Vec<MissingPremise>,
    /// The `--admit` categories that, added to the current policy, make this exact `sql` the
    /// proven output (checked by running it). Empty when no category does.
    pub admit: Vec<String>,
    /// Why each step was not kept. Never quotes the query.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnadmittedStatus {
    NotAdmitted,
    Unproven,
}

/// The outcome of [`apply_rules_incremental`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IncrementalResult {
    /// The accepted steps in order, verified together as one chain. `sql` is the composition.
    pub pipeline: PipelineResult,
    /// The rules whose output was not kept, in the order they were tried.
    pub skipped: Vec<SkippedRule>,
}

impl IncrementalResult {
    /// The text after every accepted step. It is the input when nothing was accepted.
    pub fn sql(&self) -> &str {
        &self.pipeline.sql
    }

    /// The verification of the output against the input: that of the chain of accepted steps,
    /// or, when nothing was accepted and a rule was skipped, why the first skipped rule was.
    pub fn verification(&self) -> &Verification {
        &self.pipeline.verification
    }

    /// The rules that changed the text, in the order they were accepted.
    pub fn applied_rules(&self) -> Vec<String> {
        self.pipeline
            .steps
            .iter()
            .filter(|s| s.input_sql != s.sql)
            .map(|s| s.rule.clone())
            .collect()
    }

    /// Every accepted step is trusted and the output differs from the input only by them.
    /// A skipped rule does not make the output untrusted: it is not part of it.
    pub fn success(&self) -> bool {
        self.pipeline.success()
    }
}

fn skipped(step: &RewriteResult, pass: usize) -> SkippedRule {
    let (status, reason) = if !step.rule_success {
        let codes: Vec<&str> = step.diagnostics.iter().map(|d| d.code.as_str()).collect();
        let reason = if codes.is_empty() {
            "the rule did not complete".to_string()
        } else {
            format!("the rule did not complete ({})", codes.join(", "))
        };
        (SkipStatus::Failed, reason)
    } else if refuted(step) {
        (
            SkipStatus::Refuted,
            "the prover found the rule's output not equivalent to its input".to_string(),
        )
    } else {
        (SkipStatus::Unproven, step.verification.reason.clone())
    };
    SkippedRule {
        rule: step.rule.clone(),
        pass,
        status,
        reason,
        unknown_reason: step
            .verification
            .unknown_reason
            .clone()
            .map(|r| r.within(&format!("rule {}", step.rule))),
    }
}

fn refuted(step: &RewriteResult) -> bool {
    step.verification
        .details
        .iter()
        .any(|d| d.contains(": refuted:"))
}

fn proof_evidence<'a>(step: &'a RewriteResult, key: &str) -> Option<&'a serde_json::Value> {
    step.verification
        .checks
        .iter()
        .find(|c| c.kind == "equivalence_proof")?
        .evidence
        .get(key)
}

/// Whether an unaccepted step's text may be shown as an unproven candidate: a guard outside the
/// prover (a changed `ORDER BY`, script structure, a dynamic expression) did not refuse it.
fn offerable(step: &RewriteResult) -> bool {
    proof_evidence(step, "structural").is_none()
}

fn apply_checked(rule: &dyn RewriteRule, sql: &str, options: &IncrementalOptions) -> RewriteResult {
    let output: RuleOutput = rule.apply(sql);
    result_from_output_authorized(
        rule.name(),
        sql,
        output,
        &options.prove,
        &options.policy,
        Authorized {
            execution: options.admit_execution,
            congruence: options.congruence,
        },
    )
}

/// The rewrite the rules find but [`apply_rules_incremental`] does not return: `sql` with every
/// unrefuted rule step applied, the premises that step-by-step admission misses, and the `--admit`
/// categories that would grant them. `None` when every step was proven and admitted, or nothing
/// more was found.
///
/// The result is never proven or admitted output. `proven` is the SQL the incremental run returned.
pub fn unadmitted_rewrite<S: AsRef<str>>(
    names: &[S],
    sql: &str,
    proven: &str,
    options: &IncrementalOptions,
) -> Result<Option<UnadmittedRewrite>, RegistryError> {
    let registry = default_registry();
    let rules: Vec<Arc<dyn RewriteRule>> = names
        .iter()
        .map(|n| registry.get(n.as_ref()))
        .collect::<Result<_, _>>()?;
    let canonical = names.iter().map(AsRef::as_ref).eq(canonical_rule_order());
    let mut current = sql.to_string();
    let mut applied = Vec::new();
    let mut blocked_steps = Vec::new();
    for _ in 0..if canonical { MAX_PASSES } else { 1 } {
        let mut changed = false;
        for rule in &rules {
            let step = apply_checked(rule.as_ref(), &current, options);
            if !step.rule_success || step.sql == step.input_sql {
                continue;
            }
            if !step.success() && (refuted(&step) || !offerable(&step)) {
                continue;
            }
            changed = true;
            current.clone_from(&step.sql);
            applied.push(step.rule.clone());
            if !step.success() {
                blocked_steps.push(step);
            }
        }
        if !changed {
            break;
        }
    }
    if blocked_steps.is_empty() || current == proven || current == sql {
        return Ok(None);
    }
    // steps that are each unproven must not add up to a refuted change
    let whole = verify_rewrite_admitting(sql, &current, None, &options.prove, &options.policy);
    // (a refutation needs no execution assumption or congruence, so neither is passed)
    if whole.details.iter().any(|d| d.contains(": refuted:")) {
        return Ok(None);
    }
    let mut missing_premises: Vec<MissingPremise> = Vec::new();
    let mut reasons = Vec::new();
    let mut all_proven = true;
    for step in &blocked_steps {
        let blocked = proof_evidence(step, "blocked_premises")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // a step with no proof leaves an unknown reason that is not about its premises
        let proofs = proof_evidence(step, "proofs").and_then(|v| v.as_array());
        all_proven &= proofs.is_some_and(|proofs| {
            proofs.iter().all(|p| {
                matches!(
                    p["outcome"].as_str(),
                    Some("unconditional" | "scoped" | "conditional")
                ) && p["missing"].as_array().is_none_or(Vec::is_empty)
            })
        });
        for entry in blocked {
            let text = |key: &str| entry[key].as_str().map(str::to_owned);
            let premise = MissingPremise {
                rule: step.rule.clone(),
                code: text("code").unwrap_or_default(),
                premise: text("premise").unwrap_or_default(),
                admit: text("admit"),
                check_sql: text("check_sql"),
            };
            if !missing_premises
                .iter()
                .any(|m| m.premise == premise.premise && m.admit == premise.admit)
            {
                missing_premises.push(premise);
            }
        }
        for detail in &step.verification.details {
            let reason = format!("{}: {detail}", step.rule);
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
    }
    let admit = categories_that_admit(names, sql, &current, options, &missing_premises)?;
    Ok(Some(UnadmittedRewrite {
        sql: current,
        status: if all_proven {
            UnadmittedStatus::NotAdmitted
        } else {
            UnadmittedStatus::Unproven
        },
        rules: applied,
        missing_premises,
        admit,
        reasons,
    }))
}

/// The categories of `missing` when authorizing them makes `candidate` the proven output.
fn categories_that_admit<S: AsRef<str>>(
    names: &[S],
    sql: &str,
    candidate: &str,
    options: &IncrementalOptions,
    missing: &[MissingPremise],
) -> Result<Vec<String>, RegistryError> {
    let wanted: Vec<String> = [
        AssumptionCategory::Universal,
        AssumptionCategory::Execution,
        AssumptionCategory::Data,
    ]
    .iter()
    .map(|c| c.as_str().to_string())
    .filter(|c| missing.iter().any(|m| m.admit.as_ref() == Some(c)))
    .collect();
    if wanted.is_empty() {
        return Ok(wanted);
    }
    let has = |c: AssumptionCategory| wanted.iter().any(|w| w == c.as_str());
    let mut wider = options.clone();
    wider.policy.accept_error_scope |= has(AssumptionCategory::Universal);
    wider.policy.authorized_facts |= has(AssumptionCategory::Data);
    wider.policy.authorized_column_types |= has(AssumptionCategory::Data);
    wider.admit_execution |= has(AssumptionCategory::Execution);
    Ok(
        if apply_rules_incremental(names, sql, &wider)?.sql() == candidate {
            wanted
        } else {
            Vec::new()
        },
    )
}

/// [`apply_rules_incremental_in`] with the built-in registry.
pub fn apply_rules_incremental<S: AsRef<str>>(
    names: &[S],
    sql: &str,
    options: &IncrementalOptions,
) -> Result<IncrementalResult, RegistryError> {
    apply_rules_incremental_in(default_registry(), names, sql, options)
}

/// Apply rules of `registry` in order, keeping each step the prover accepts and skipping the
/// rest. See the [module documentation](self) for the guarantee and the bound on the work.
pub fn apply_rules_incremental_in<S: AsRef<str>>(
    registry: &RuleRegistry,
    names: &[S],
    sql: &str,
    options: &IncrementalOptions,
) -> Result<IncrementalResult, RegistryError> {
    let rules: Vec<Arc<dyn RewriteRule>> = names
        .iter()
        .map(|n| registry.get(n.as_ref()))
        .collect::<Result<_, _>>()?;
    let canonical =
        registry.has_builtins && names.iter().map(AsRef::as_ref).eq(canonical_rule_order());
    let passes = if canonical { MAX_PASSES } else { 1 };
    let mut steps: Vec<RewriteResult> = Vec::new();
    // each skip with the number of accepted steps before it
    let mut skips: Vec<(SkippedRule, usize)> = Vec::new();
    // the text a rule was last skipped on: the same text gives the same answer
    let mut blocked: BTreeMap<usize, String> = BTreeMap::new();
    let mut first_skipped: Option<RewriteResult> = None;
    let mut current = sql.to_string();
    for pass in 0..passes {
        let start = steps.len();
        let mut changed = false;
        for (index, rule) in rules.iter().enumerate() {
            if blocked.get(&index) == Some(&current) {
                continue;
            }
            let step = apply_checked(rule.as_ref(), &current, options);
            if step.success() {
                blocked.remove(&index);
                if step.sql != step.input_sql {
                    changed = true;
                    current.clone_from(&step.sql);
                }
                steps.push(step);
            } else {
                blocked.insert(index, current.clone());
                skips.push((skipped(&step, pass + 1), steps.len()));
                first_skipped.get_or_insert(step);
            }
        }
        if !canonical {
            break;
        }
        if !changed {
            // a pass that changes nothing adds no evidence; the first pass is always kept
            if pass > 0 {
                steps.truncate(start);
            }
            break;
        }
    }
    // A rule retried on a newer text is listed once, by its last attempt, and a skip that a later
    // accepted step of the same rule superseded is not a skip of the result.
    let mut seen = std::collections::BTreeSet::new();
    let mut listed: Vec<SkippedRule> = skips
        .into_iter()
        .rev()
        .filter(|(skip, at)| {
            let superseded = steps
                .iter()
                .skip(*at)
                .any(|s| s.rule == skip.rule && s.sql != s.input_sql);
            !superseded && seen.insert(skip.rule.clone())
        })
        .map(|(skip, _)| skip)
        .collect();
    listed.reverse();
    let mut pipeline = combine_steps(sql, steps);
    if pipeline.steps.iter().all(|s| s.sql == s.input_sql) {
        // nothing was accepted: say why the first rule that could have changed the text did not
        if let Some(step) = first_skipped {
            pipeline.verification = step.verification.clone();
            pipeline.verification.unknown_reason = step
                .verification
                .unknown_reason
                .clone()
                .map(|r| r.within(&format!("rule {}", step.rule)));
        }
    }
    Ok(IncrementalResult {
        pipeline,
        skipped: listed,
    })
}
