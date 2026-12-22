//! Apply registered rewrite rules and check every output for equivalence.
//!
//! Every changed output is compared with its input by the equivalence prover of
//! `kumosql-prover`. Each result carries one evidence label ([`VerificationStatus`]) and separate
//! records ([`VerificationCheck`]) for the checks that support it. Automatic acceptance is one
//! decision, [`Verification::admission`]: an unchanged output, or a change whose every statement
//! has a proof [`kumosql_prover::admission`] admits under the [`AdmissionPolicy`]. By default only
//! an unconditional proof is admitted: a proof that consumes an external premise (a declared key,
//! no NaN, tie breaking) or holds only where both queries succeed is reported with its outcome and
//! premises, labelled `unproven` and refused. A rule that did not complete is `failed`. Unknown is
//! always preferred to wrong: anything the prover cannot establish is `unproven`.
//!
//! `proven` is reported only together with a permitted admission, so callers that read the label
//! (or [`Verification::trusted`], [`RewriteResult::success`], [`PipelineResult::success`]) keep
//! their meaning. A [`Verification`] built by hand with [`Verification::new`] is not admitted
//! unless it is `unchanged`.
//!
//! Statements are checked pairwise. For `CREATE ... AS` and `INSERT ... SELECT` the statement
//! around the query must be unchanged and the queries proven equivalent; other statements must
//! be identical. A change confined to layout (whitespace and the case of keywords and built-in
//! names, comments kept) is proven for any statement. A final `ORDER BY` must not change (the
//! prover compares result bags). Dataform SQLX is checked by requiring config/js/operation blocks
//! to be identical and treating each `${...}` interpolation as an opaque name identified by its
//! text; a changed statement holding an expression other than `ref()`/`resolve()`/`self()` is
//! unproven until the SQLX is compiled. In a script, only the queries may change: control flow,
//! conditions and declarations must read the same.
//!
//! Planner evidence ([`attach_planner_check`], BigQuery dry runs through a transport the caller
//! supplies) and synthetic-data evidence ([`crate::synthetic_check::attach_synthetic_check`]) are
//! strictly opt in; ordinary rewriting never leaves the process.

use std::sync::Arc;

use indexmap::IndexMap;
use kumosql_bq::{BqTransport, TokenProvider};
use kumosql_prover::admission::{
    Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, Discharge, PremiseKind,
    ProofAssessment,
};
use kumosql_prover::assumptions::{category_of, Assumption, AssumptionCategory};
use kumosql_prover::canonical::is_using_premise;
use kumosql_prover::{
    prove_equivalent, using_type_check, EquivalenceStatus, ProveOptions, VerdictReason,
};
use kumosql_sql::ast::*;
use serde::Serialize;
use serde_json::{json, Value};

use crate::engine::{
    default_registry, RegistryError, RewriteRule, RuleDiagnostic, RuleOutput, RuleRegistry,
};
use crate::format::layout_only_change;

#[cfg(test)]
#[path = "rewrite/lean.rs"]
mod lean;

/// Rules whose every changed statement must also pass a checker that shares no code with the
/// rule or the prover. The table belongs to this acceptance layer, keyed by rule name, so a rule
/// cannot opt out; such a step is accepted only if both the prover and the independent checker
/// accept it.
pub const INDEPENDENT_CHECK_RULES: &[(&str, &str)] = &[("format_sql", "layout")];

/// The kind of an independent checker's record.
pub const INDEPENDENT_CHECK: &str = "independent_check";

fn independent_family(rule: &str) -> Option<&'static str> {
    INDEPENDENT_CHECK_RULES
        .iter()
        .find(|(name, _)| *name == rule)
        .map(|(_, family)| *family)
}

/// The single evidence label of a rewrite result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Unchanged,
    Proven,
    PlannerChecked,
    Unproven,
    Failed,
}

impl VerificationStatus {
    pub const ALL: [VerificationStatus; 5] = [
        VerificationStatus::Unchanged,
        VerificationStatus::Proven,
        VerificationStatus::PlannerChecked,
        VerificationStatus::Unproven,
        VerificationStatus::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            VerificationStatus::Unchanged => "unchanged",
            VerificationStatus::Proven => "proven",
            VerificationStatus::PlannerChecked => "planner_checked",
            VerificationStatus::Unproven => "unproven",
            VerificationStatus::Failed => "failed",
        }
    }
}

impl std::fmt::Display for VerificationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One independently reported check supporting an evidence label.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VerificationCheck {
    /// `change_detection`, `equivalence_proof`, `independent_check`, `planner`,
    /// `synthetic_results`, `rewrite`, `step_continuity`.
    pub kind: String,
    /// `passed`, `failed`, `not_proven`, `not_run`, `inconclusive`, `refuted`.
    pub outcome: String,
    pub detail: String,
    /// Structured evidence, in a fixed key order.
    pub evidence: IndexMap<String, Value>,
}

impl VerificationCheck {
    pub fn new(kind: &str, outcome: &str, detail: impl Into<String>) -> Self {
        VerificationCheck {
            kind: kind.to_string(),
            outcome: outcome.to_string(),
            detail: detail.into(),
            evidence: IndexMap::new(),
        }
    }

    pub fn with_evidence(mut self, key: &str, value: Value) -> Self {
        self.evidence.insert(key.to_string(), value);
        self
    }

    /// A planner record (the only kind [`verify_rewrite`] accepts as `planner_check`).
    pub fn planner(outcome: &str, detail: impl Into<String>) -> Self {
        VerificationCheck::new("planner", outcome, detail)
    }

    pub fn evidence_str(&self, key: &str) -> Option<&str> {
        self.evidence.get(key).and_then(Value::as_str)
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "kind": self.kind,
            "outcome": self.outcome,
            "detail": self.detail,
        });
        if !self.evidence.is_empty() {
            out["evidence"] = Value::Object(
                self.evidence
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            );
        }
        out
    }
}

/// An evidence label with the reason, details and checks behind it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Verification {
    pub status: VerificationStatus,
    pub reason: String,
    pub details: Vec<String>,
    pub checks: Vec<VerificationCheck>,
    /// The one decision whether the output may replace the input automatically.
    pub admission: Admission,
    /// For `unproven` and `planner_checked`: a typed reason, where, and what would settle it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<VerdictReason>,
}

/// What a label alone permits: an unchanged output, nothing else.
fn label_admission(status: VerificationStatus, reason: &str) -> Admission {
    if status == VerificationStatus::Unchanged {
        Admission::permit(AdmissionReason::new(
            AdmissionCode::Unchanged,
            "output is identical to input",
        ))
    } else {
        Admission::refuse(AdmissionReason::new(AdmissionCode::Refused, reason))
    }
}

impl Verification {
    /// What the equivalence proof rests on, as its check records it.
    pub fn assumptions(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for check in &self.checks {
            let listed = check.evidence.get("assumptions").and_then(Value::as_array);
            for text in listed.into_iter().flatten().filter_map(Value::as_str) {
                if !out.iter().any(|have| have == text) {
                    out.push(text.to_string());
                }
            }
        }
        out
    }

    /// A label without an admitted proof: only `unchanged` is admitted.
    pub fn new(status: VerificationStatus, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Verification {
            admission: label_admission(status, &reason),
            unknown_reason: None,
            status,
            reason,
            details: Vec::new(),
            checks: Vec::new(),
        }
    }

    fn with(
        status: VerificationStatus,
        reason: impl Into<String>,
        details: Vec<String>,
        checks: Vec<VerificationCheck>,
    ) -> Self {
        let reason = reason.into();
        Verification {
            admission: label_admission(status, &reason),
            unknown_reason: None,
            status,
            reason,
            details,
            checks,
        }
    }

    /// Attach the typed reason a result is not proven.
    pub fn with_unknown_reason(mut self, reason: Option<VerdictReason>) -> Self {
        self.unknown_reason = reason;
        self
    }

    /// Attach an admission decided elsewhere, for example by a caller's own verifier. The caller
    /// owns that decision: a `proven` label is trusted only with a permitted admission.
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = admission;
        self
    }

    /// The output may replace the input automatically: [`Verification::admission`] permits it
    /// (and the label is `unchanged` or `proven`).
    pub fn trusted(&self) -> bool {
        self.admission.permitted
            && matches!(
                self.status,
                VerificationStatus::Unchanged | VerificationStatus::Proven
            )
    }

    /// The same JSON shape for pipeline and per-rule results.
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "status": self.status.as_str(),
            "reason": self.reason,
            "details": self.details,
            "checks": self.checks.iter().map(VerificationCheck::to_json).collect::<Vec<_>>(),
            "admission": self.admission,
        });
        if let Some(reason) = &self.unknown_reason {
            out["unknown_reason"] = json!(reason);
        }
        out
    }
}

/// The output of one rule, with its verification.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RewriteResult {
    pub rule: String,
    pub input_sql: String,
    pub sql: String,
    pub changes: usize,
    pub diagnostics: Vec<RuleDiagnostic>,
    pub verification: Verification,
    pub rule_success: bool,
}

impl RewriteResult {
    /// The rule ran cleanly and its output is unchanged or proven equivalent.
    pub fn success(&self) -> bool {
        self.rule_success && self.verification.trusted()
    }
}

/// The output of several rules applied in sequence.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PipelineResult {
    pub input_sql: String,
    pub sql: String,
    pub steps: Vec<RewriteResult>,
    pub verification: Verification,
}

impl PipelineResult {
    pub fn success(&self) -> bool {
        self.steps.iter().all(|s| s.rule_success) && self.verification.trusted()
    }
}

/// What evidence attachments and the evidence summary read from a result.
pub trait EvidenceSource {
    fn input_sql(&self) -> &str;
    fn output_sql(&self) -> &str;
    fn verification(&self) -> &Verification;
    /// A rule of the result did not complete.
    fn rule_failed(&self) -> bool;
}

/// A result whose verification can be replaced (planner and synthetic evidence).
pub trait AttachEvidence: EvidenceSource + Clone {
    fn with_verification(&self, verification: Verification) -> Self;
}

impl EvidenceSource for RewriteResult {
    fn input_sql(&self) -> &str {
        &self.input_sql
    }
    fn output_sql(&self) -> &str {
        &self.sql
    }
    fn verification(&self) -> &Verification {
        &self.verification
    }
    fn rule_failed(&self) -> bool {
        !self.rule_success || self.verification.status == VerificationStatus::Failed
    }
}

impl AttachEvidence for RewriteResult {
    fn with_verification(&self, verification: Verification) -> Self {
        RewriteResult {
            verification,
            ..self.clone()
        }
    }
}

impl EvidenceSource for PipelineResult {
    fn input_sql(&self) -> &str {
        &self.input_sql
    }
    fn output_sql(&self) -> &str {
        &self.sql
    }
    fn verification(&self) -> &Verification {
        &self.verification
    }
    fn rule_failed(&self) -> bool {
        self.steps.iter().any(|s| !s.rule_success)
            || self.verification.status == VerificationStatus::Failed
    }
}

impl AttachEvidence for PipelineResult {
    fn with_verification(&self, verification: Verification) -> Self {
        PipelineResult {
            verification,
            ..self.clone()
        }
    }
}

// ------------------------------------------------------------------ statement checks

/// A statement with its query replaced by `SELECT 1`, and the query (`None` for statements
/// whose whole text must match).
fn statement_shell(statement: &Statement) -> (Statement, Option<Query>) {
    let placeholder = || {
        Box::new(Query::from_select(Select::new(vec![SelectItem::expr(
            Expr::Literal(Literal::int(1)),
            None,
        )])))
    };
    let mut shell = statement.clone();
    let query = match &mut shell {
        Statement::Query(q) => Some(std::mem::replace(&mut **q, *placeholder())),
        Statement::CreateTable(c) => match c.query.take() {
            Some(q) => {
                c.query = Some(placeholder());
                Some(*q)
            }
            None => None,
        },
        Statement::CreateView(c) => Some(*std::mem::replace(&mut c.query, placeholder())),
        Statement::Insert(i) => match &mut i.source {
            InsertSource::Query(q) => Some(*std::mem::replace(q, placeholder())),
            InsertSource::Values(_) => None,
        },
        _ => None,
    };
    (shell, query)
}

/// Type names BigQuery would reject (`INT32`, `UUID`, ...): nothing to preserve.
fn unknown_type(query: &Query) -> Option<String> {
    let mut found = None;
    let mut copy = query.clone();
    kumosql_sql::walk_query_exprs_mut(&mut copy, &mut |e| {
        if let Expr::Cast { data_type, .. } = e {
            if let Some(name) = other_type(data_type) {
                found.get_or_insert(name);
            }
        }
    });
    found
}

fn other_type(t: &DataType) -> Option<String> {
    match t {
        DataType::Other(name) => Some(name.clone()),
        DataType::Array(inner) | DataType::Range(inner) => other_type(inner),
        DataType::Struct(fields) => fields.iter().find_map(|f| other_type(&f.data_type)),
        _ => None,
    }
}

fn script_statements(sql: &str) -> Result<(Vec<Statement>, bool), String> {
    match kumosql_sql::scripts::block_statements(sql) {
        Some(Ok(statements)) => Ok((statements, true)),
        Some(Err(e)) => Err(e.to_string()),
        None => kumosql_sql::parse_statements(sql)
            .map(|s| (s, false))
            .map_err(|e| e.to_string()),
    }
}

/// Facts about the proofs a verification rested on.
#[derive(Default)]
struct ProofNotes {
    methods: Vec<String>,
    assumptions: Vec<String>,
    /// Conditions an unproven statement would be equivalent under (unmet obligations), each with
    /// its statement index.
    conditions: Vec<Value>,
    /// Per changed statement: the proof outcome, its premises and the admission decision.
    proofs: Vec<Value>,
    /// The conjunction of every changed statement's admission.
    admission: Option<Admission>,
    /// Why the first statement that was not proven stayed open.
    reason: Option<VerdictReason>,
    /// Each premise that kept a changed statement from being admitted.
    blocked: Vec<Value>,
    /// A guard outside the prover refused the change, so no premise could make it safe.
    structural: bool,
}

impl ProofNotes {
    fn admit(&mut self, admission: Admission) {
        self.admission = Some(match self.admission.take() {
            Some(a) => a.and(admission),
            None => admission,
        });
    }
}

// Input::pair binds references only when both documents have the same
// interpolation set. A rewrite can legitimately remove the last use of
// a relation (e.g. dropping an unused CTE). Keep comparing the opaque
// content sentinels for such edits.
fn same_references((left, right): (&str, &str)) -> bool {
    let names = |sql: &str| {
        kumosql_sql::mask_sqlx(sql).ok().map(|m| {
            m.restorations
                .into_iter()
                .map(|r| r.original)
                .collect::<std::collections::BTreeSet<_>>()
        })
    };
    matches!((names(left), names(right)), (Some(a), Some(b)) if a == b)
}

/// What the caller of a rewrite authorizes beyond the [`AdmissionPolicy`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Authorized {
    /// The execution assumptions (`--admit execution`).
    pub(crate) execution: bool,
    /// The congruence proof (`--congruence`).
    pub(crate) congruence: bool,
}

/// The prover's answer under `options`, then by congruence when that is allowed and needed.
fn prove_statement(
    before: &str,
    after: &str,
    options: &ProveOptions,
    congruence: bool,
) -> kumosql_prover::EquivalenceResult {
    let proof = prove_equivalent(before, after, options);
    if congruence && !proof.timed_out && proof.status != EquivalenceStatus::Proven {
        let congruent = kumosql_prover::prove_by_congruence(
            before,
            after,
            &kumosql_prover::CongruenceOptions::new(options.clone()),
        );
        if congruent.congruence && congruent.result.status == EquivalenceStatus::Proven {
            return congruent.result;
        }
    }
    proof
}

/// Grant the same tie-breaking premise to a step that leaves every tie-dependent site as it was
/// (see [`kumosql_prover::grant_same_tie_breaking`]). Declared keys count only when authorized.
fn grant_ties(
    assessment: &mut ProofAssessment,
    before: &str,
    after: &str,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
) -> Vec<AdmissionReason> {
    let mut facts = options
        .schema
        .as_ref()
        .map(kumosql_prover::ProverSchema::tie_facts)
        .unwrap_or_default();
    if !policy.authorized_facts {
        facts = kumosql_prover::TieFacts {
            types: facts.types,
            ..Default::default()
        };
    }
    kumosql_prover::grant_same_tie_breaking(assessment, before, after, &facts)
}

fn verify_sql(
    before: &str,
    after: &str,
    sqlx_source: Option<(&str, &str)>,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
    authorized: Authorized,
    notes: &mut ProofNotes,
) -> Result<(), Vec<String>> {
    if layout_only_change(before, after) {
        notes.methods.push("layout".to_string());
        notes.admit(Admission::permit(AdmissionReason::new(
            AdmissionCode::Proven,
            "only layout changed: the same tokens in the same order",
        )));
        return Ok(());
    }
    notes.structural = true;
    let (left, left_script) =
        script_statements(before).map_err(|e| vec![format!("strict parse failed: {e}")])?;
    let (right, right_script) =
        script_statements(after).map_err(|e| vec![format!("strict parse failed: {e}")])?;
    if left.len() != right.len() {
        return Err(vec![format!(
            "statement count changed from {} to {}",
            left.len(),
            right.len()
        )]);
    }
    if !kumosql_prover::equivalence::script_routine_calls_match(&left, &right) {
        return Err(vec![
            "a call to a function the script creates changed (function names are case sensitive)"
                .to_string(),
        ]);
    }
    if (left_script || right_script) && !kumosql_sql::scripts::same_script_structure(before, after)
    {
        return Err(vec![
            "script structure changed: control flow, conditions or declarations outside the queries differ"
                .to_string(),
        ]);
    }
    notes.structural = false;
    let mut problems = Vec::new();
    for (index, (old, new)) in left.iter().zip(&right).enumerate() {
        let (old_shell, old_query) = statement_shell(old);
        let (new_shell, new_query) = statement_shell(new);
        if old_shell != new_shell {
            notes.structural = true;
            problems.push(format!("statement {index}: text outside the query changed"));
            continue;
        }
        let (Some(old_query), Some(new_query)) = (old_query, new_query) else {
            continue;
        };
        if old_query == new_query {
            continue;
        }
        if let Some(t) = unknown_type(&old_query).or_else(|| unknown_type(&new_query)) {
            notes.structural = true;
            problems.push(format!(
                "statement {index}: the query would not run on BigQuery: unknown type {t}"
            ));
            continue;
        }
        // the prover compares result bags; a rewrite must also keep ordering
        if old_query.order_by != new_query.order_by {
            notes.structural = true;
            problems.push(format!("statement {index}: final ORDER BY changed"));
            continue;
        }
        // The masked AST still guards statement shape and ordering. Preserve
        // static table references for schema lookup and proof evidence.
        let printed;
        let (old_sql, new_sql) = match sqlx_source {
            Some(pair)
                if left.len() == 1
                    && !left_script
                    && !right_script
                    && matches!((old, new), (Statement::Query(_), Statement::Query(_)))
                    && same_references(pair) =>
            {
                pair
            }
            _ => {
                printed = (
                    kumosql_sql::printer::query_to_sql(&old_query),
                    kumosql_sql::printer::query_to_sql(&new_query),
                );
                (printed.0.as_str(), printed.1.as_str())
            }
        };
        // tied rows are broken alike when the caller says so; `--admit execution` says so too
        let mut proof_options = options.clone();
        proof_options.same_tie_breaking |= authorized.execution;
        let proof = prove_statement(old_sql, new_sql, &proof_options, authorized.congruence);
        if proof.status == EquivalenceStatus::Unknown && notes.reason.is_none() {
            notes.reason = proof
                .unknown_reason
                .clone()
                .map(|r| r.within(&format!("statement {index}")));
        }
        let assessment =
            kumosql_prover::admission::assess(old_sql, new_sql, &proof, &proof_options);
        let mut judged = assessment.clone();
        let mut granted = if proof_options.same_tie_breaking {
            grant_ties(&mut judged, old_sql, new_sql, &proof_options, policy)
        } else {
            Vec::new()
        };
        if authorized.execution {
            granted.extend(kumosql_prover::admission::grant_execution_premises(
                &mut judged,
            ));
        }
        let mut admission = kumosql_prover::admission::decide(&judged, policy);
        if admission.permitted {
            admission.reasons.extend(granted);
        } else {
            // whether assuming same tie-breaking would prove this step: then report what that
            // proof needs, not the bare tie-breaking refusal
            let alike = (!proof_options.same_tie_breaking && !judged.deterministic)
                .then(|| {
                    let mut options = proof_options.clone();
                    options.same_tie_breaking = true;
                    let proof = prove_statement(old_sql, new_sql, &options, authorized.congruence);
                    if proof.status != EquivalenceStatus::Proven {
                        return None;
                    }
                    let mut assessment =
                        kumosql_prover::admission::assess(old_sql, new_sql, &proof, &options);
                    let granted = grant_ties(&mut assessment, old_sql, new_sql, &options, policy);
                    (!granted.is_empty()).then_some(assessment)
                })
                .flatten();
            match &alike {
                Some(assessment) => {
                    notes
                        .blocked
                        .extend(blocked_premises(index, assessment, policy));
                    notes.blocked.push(json!({
                        "statement_index": index,
                        "code": "tie_breaking",
                        "premise": "a result depends on how BigQuery breaks ties",
                        "admit": AssumptionCategory::Execution.as_str(),
                    }));
                }
                None => notes
                    .blocked
                    .extend(blocked_premises(index, &judged, policy)),
            }
        }
        for reason in &mut admission.reasons {
            reason.detail = format!("statement {index}: {}", reason.detail);
        }
        notes.proofs.push(json!({
            "statement_index": index,
            "outcome": assessment.outcome,
            "observation": assessment.observation,
            "premises": assessment.premises,
            "missing": assessment.missing,
            "unresolved": assessment.unresolved,
            "deterministic": assessment.deterministic,
            "deterministic_given_facts": assessment.deterministic_given_facts,
            "permitted": admission.permitted,
            "reasons": admission.reasons,
        }));
        notes.admit(admission.clone());
        if proof.status == EquivalenceStatus::Proven && !admission.permitted {
            let reasons: Vec<String> = admission.reasons.iter().map(|r| r.detail.clone()).collect();
            problems.push(format!(
                "statement {index}: proven only as a {} result, which automatic use does not admit ({})",
                assessment.outcome.as_str(),
                reasons.join("; ")
            ));
            continue;
        }
        if proof.status == EquivalenceStatus::Proven {
            if let Some(m) = &proof.proof_method {
                if !notes.methods.contains(m) {
                    notes.methods.push(m.clone());
                }
            }
            for a in proof.assumptions {
                if !notes.assumptions.contains(&a) {
                    notes.assumptions.push(a);
                }
            }
            continue;
        }
        for condition in &proof.conditions {
            let mut entry = json!(condition);
            entry["statement_index"] = json!(index);
            notes.conditions.push(entry);
        }
        let label = if proof.status == EquivalenceStatus::NotEquivalent {
            "refuted"
        } else {
            "not proven"
        };
        let detail = proof.diagnostics.join("; ");
        problems.push(if detail.is_empty() {
            format!("statement {index}: {label}: {}", proof.reason)
        } else {
            format!("statement {index}: {label}: {} ({detail})", proof.reason)
        });
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The premises of `assessment` that `policy` does not authorize, each with the `--admit`
/// category that would (`null` when none does).
fn blocked_premises(
    index: usize,
    assessment: &ProofAssessment,
    policy: &AdmissionPolicy,
) -> Vec<Value> {
    let entry = |code: &str, premise: &str, admit: Option<AssumptionCategory>| {
        json!({
            "statement_index": index,
            "code": code,
            "premise": premise,
            "admit": admit.map(AssumptionCategory::as_str),
        })
    };
    let mut out = Vec::new();
    for premise in &assessment.premises {
        let admit = match (&premise.discharge, premise.kind) {
            (Discharge::Input | Discharge::Proved(_), _) => continue,
            (Discharge::Scope, _) if policy.accept_error_scope => continue,
            (Discharge::Scope, _) => Some(AssumptionCategory::Universal),
            (Discharge::External, PremiseKind::DeclaredFact) if policy.authorized_facts => continue,
            (Discharge::External, PremiseKind::DeclaredFact) => Some(AssumptionCategory::Data),
            (Discharge::External, PremiseKind::NameResolution)
                if is_using_premise(&premise.text) =>
            {
                if policy.authorized_column_types {
                    continue;
                }
                Some(AssumptionCategory::Data)
            }
            (Discharge::External, kind) => Some(category_of(kind))
                .filter(|category| *category == AssumptionCategory::Execution),
        };
        let code = Assumption::of_premise(premise).code;
        let mut found = entry(&code, &premise.text, admit);
        if let Some(sql) = using_type_check(&premise.text) {
            found["check_sql"] = json!(sql);
        }
        out.push(found);
    }
    for condition in &assessment.missing {
        out.push(entry("unmet_condition", &condition.text, None));
    }
    if !assessment.deterministic
        && !(policy.authorized_facts && assessment.deterministic_given_facts)
    {
        out.push(entry(
            "tie_breaking",
            "a result depends on how BigQuery breaks ties",
            assessment
                .deterministic_given_facts
                .then_some(AssumptionCategory::Data),
        ));
    }
    out
}

fn verify_sqlx(
    before: &str,
    after: &str,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
    authorized: Authorized,
    notes: &mut ProofNotes,
) -> Result<(), Vec<String>> {
    let (left, right) = match (
        kumosql_sql::split_sqlx_sections(before),
        kumosql_sql::split_sqlx_sections(after),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return Err(vec![format!("SQLX could not be split: {e}")]),
    };
    let kinds = |s: &[kumosql_sql::SqlxSection]| -> Vec<kumosql_sql::sqlx::SqlxSectionKind> {
        s.iter().map(|x| x.kind.clone()).collect()
    };
    if kinds(&left) != kinds(&right) {
        return Err(vec!["SQLX section layout changed".to_string()]);
    }
    let mut problems = Vec::new();
    for (old, new) in left.iter().zip(&right) {
        if old.is_block() {
            if old.text != new.text {
                notes.structural = true;
                problems.push("a SQLX config/js/operations block changed".to_string());
            }
            continue;
        }
        if old.text == new.text || (old.text.trim().is_empty() && new.text.trim().is_empty()) {
            continue;
        }
        let masked = (
            kumosql_sql::sqlx::mask_sqlx_by_content(&old.text),
            kumosql_sql::sqlx::mask_sqlx_by_content(&new.text),
            kumosql_sql::sqlx::dynamic_sentinels(&old.text),
            kumosql_sql::sqlx::dynamic_sentinels(&new.text),
        );
        let (Ok(l), Ok(r), Ok(dl), Ok(dr)) = masked else {
            notes.structural = true;
            problems.push("SQLX interpolations could not be masked".to_string());
            continue;
        };
        // Masking can turn different programs into equal trees. An expansion
        // ending in a line comment makes even a single newline significant.
        // Guard changed sections before either layout or AST comparisons.
        if !dl.is_empty() || !dr.is_empty() {
            notes.structural = true;
            problems.push(
                "a dynamic Dataform expression can change how surrounding SQL is parsed".into(),
            );
            continue;
        }
        let source =
            (l != old.text || r != new.text).then_some((old.text.as_str(), new.text.as_str()));
        // a structural refusal of an earlier section stays
        let structural = notes.structural;
        if let Err(p) = verify_sql(&l, &r, source, options, policy, authorized, notes) {
            problems.extend(p);
        }
        notes.structural |= structural;
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The independent layout check of a formatting step: a token-level comparison that shares no
/// code with the prover.
fn layout_check(before: &str, after: &str, rule: &str) -> VerificationCheck {
    let accepted = layout_only_change(before, after);
    let detail = if accepted {
        "only whitespace and the case of keywords and built-in names changed; every comment was kept"
    } else {
        "the formatting step changed tokens, comments, SQLX blocks or interpolations"
    };
    VerificationCheck::new(
        INDEPENDENT_CHECK,
        if accepted { "passed" } else { "failed" },
        format!("statement 0: {detail}"),
    )
    .with_evidence("family", json!("layout"))
    .with_evidence("rule", json!(rule))
    .with_evidence("statement_index", json!(0))
}

/// Check a rewrite and return one label with the evidence supporting it.
///
/// A caller may attach a planner check when one has run. Planner evidence is reported separately
/// from the proof: it can yield `planner_checked` when no proof is available, but that label is
/// not trusted for automatic acceptance, and a failed planner check prevents `proven`.
pub fn verify_rewrite(
    before: &str,
    after: &str,
    planner_check: Option<VerificationCheck>,
) -> Verification {
    verify_rewrite_with(before, after, planner_check, &ProveOptions::default())
}

/// [`verify_rewrite`] with prover options (declared keys and NOT NULL columns, an oracle).
/// Declared facts are evidence for the proof, not authorization: a proof that consumes them is
/// reported and refused. Use [`verify_rewrite_admitting`] to authorize them.
pub fn verify_rewrite_with(
    before: &str,
    after: &str,
    planner_check: Option<VerificationCheck>,
    options: &ProveOptions,
) -> Verification {
    verify_rewrite_admitting(
        before,
        after,
        planner_check,
        options,
        &AdmissionPolicy::default(),
    )
}

/// [`verify_rewrite_with`] under an explicit [`AdmissionPolicy`]: what the caller authorizes for
/// this operation beyond an unconditional proof (its declared facts, the successful-results
/// scope).
pub fn verify_rewrite_admitting(
    before: &str,
    after: &str,
    planner_check: Option<VerificationCheck>,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
) -> Verification {
    verify_inner(
        before,
        after,
        planner_check,
        true,
        &[],
        None,
        options,
        policy,
        Authorized::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_inner(
    before: &str,
    after: &str,
    planner_check: Option<VerificationCheck>,
    rewrite_succeeded: bool,
    failure_details: &[String],
    rule: Option<&str>,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
    authorized: Authorized,
) -> Verification {
    let planner_check = planner_check.map(|mut c| {
        // only planner records may be passed as planner evidence
        c.kind = "planner".to_string();
        c
    });
    let mut checks = Vec::new();
    let failure = |checks: &mut Vec<VerificationCheck>| -> Vec<String> {
        let details: Vec<String> = if failure_details.is_empty() {
            vec!["The rewrite rule did not complete successfully.".to_string()]
        } else {
            failure_details.to_vec()
        };
        checks.push(VerificationCheck::new(
            "rewrite",
            "failed",
            details.join("; "),
        ));
        details
    };
    if before == after {
        checks.push(VerificationCheck::new(
            "change_detection",
            "passed",
            "Output is identical to input.",
        ));
        if let Some(p) = &planner_check {
            checks.push(p.clone());
        }
        if !rewrite_succeeded {
            let details = failure(&mut checks);
            return Verification::with(
                VerificationStatus::Failed,
                "the rewrite rule did not complete successfully",
                details,
                checks,
            );
        }
        if let Some(p) = planner_check.as_ref().filter(|p| p.outcome == "failed") {
            return Verification::with(
                VerificationStatus::Unproven,
                "the planner check failed",
                vec![p.detail.clone()],
                checks,
            );
        }
        return Verification::with(
            VerificationStatus::Unchanged,
            "output is identical to input",
            Vec::new(),
            checks,
        );
    }

    let mut notes = ProofNotes::default();
    let mut independent: Vec<VerificationCheck> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    if let Some(rule) = rule.filter(|r| independent_family(r).is_some()) {
        let check = layout_check(before, after, rule);
        if check.outcome == "failed" {
            problems.push(format!(
                "the independent layout check refused the change: {}",
                check.detail
            ));
        }
        independent.push(check);
    }
    if problems.is_empty() {
        let outcome = if kumosql_sql::looks_like_sqlx(before) || kumosql_sql::looks_like_sqlx(after)
        {
            verify_sqlx(before, after, options, policy, authorized, &mut notes)
        } else {
            verify_sql(before, after, None, options, policy, authorized, &mut notes)
        };
        if let Err(p) = outcome {
            problems.extend(p);
        }
    }
    let ok = problems.is_empty();
    let detail = if ok {
        "Every changed statement was proven equivalent.".to_string()
    } else {
        problems.join("; ")
    };
    let mut proof = VerificationCheck::new(
        "equivalence_proof",
        if ok { "passed" } else { "not_proven" },
        detail,
    );
    if ok {
        proof = proof
            .with_evidence("methods", json!(notes.methods))
            .with_evidence("assumptions", json!(notes.assumptions));
    }
    if !notes.conditions.is_empty() {
        proof = proof.with_evidence("conditions", Value::Array(notes.conditions));
    }
    if !notes.blocked.is_empty() {
        proof = proof.with_evidence("blocked_premises", Value::Array(notes.blocked));
    }
    // a guard outside the prover refused: no admission makes such a change safe
    if notes.structural || independent.iter().any(|c| c.outcome == "failed") {
        proof = proof.with_evidence("structural", json!(true));
    }
    if !notes.proofs.is_empty() {
        proof = proof.with_evidence("proofs", Value::Array(notes.proofs));
    }
    let admission = notes.admission.unwrap_or_else(|| {
        Admission::permit(AdmissionReason::new(
            AdmissionCode::Proven,
            "every changed statement parses to the same statement",
        ))
    });
    checks.push(proof);
    checks.extend(independent);
    checks.push(
        planner_check
            .clone()
            .unwrap_or_else(|| VerificationCheck::planner("not_run", "No planner check was run.")),
    );

    if !rewrite_succeeded {
        let details = failure(&mut checks);
        return Verification::with(
            VerificationStatus::Failed,
            "the rewrite rule did not complete successfully",
            details,
            checks,
        );
    }
    let planner_outcome = planner_check.as_ref().map(|p| p.outcome.as_str());
    if ok
        && admission.permitted
        && matches!(planner_outcome, None | Some("passed") | Some("not_run"))
    {
        return Verification::with(
            VerificationStatus::Proven,
            "every changed statement was proven equivalent",
            Vec::new(),
            checks,
        )
        .with_admission(admission);
    }
    let unknown = notes.reason.take().or_else(|| {
        problems
            .iter()
            .find(|p| !p.contains(": refuted:"))
            .map(|p| VerdictReason::from_text(p, "rewrite"))
    });
    if planner_outcome == Some("passed") {
        return Verification::with(
            VerificationStatus::PlannerChecked,
            "the planner check passed, but equivalence could not be proven",
            problems,
            checks,
        )
        .with_unknown_reason(unknown);
    }
    if planner_outcome == Some("failed") {
        let detail = planner_check.map(|p| p.detail).unwrap_or_default();
        return Verification::with(
            VerificationStatus::Unproven,
            "the planner check failed",
            vec![detail],
            checks,
        );
    }
    let refused = Verification::with(
        VerificationStatus::Unproven,
        "equivalence could not be proven for every changed statement",
        problems,
        checks,
    )
    .with_unknown_reason(unknown);
    if admission.permitted {
        refused
    } else {
        refused.with_admission(admission)
    }
}

// ------------------------------------------------------------------ applying rules

/// Verify a rule's output and wrap it as a [`RewriteResult`].
pub fn result_from_output(
    rule: &str,
    sql: &str,
    output: RuleOutput,
    options: &ProveOptions,
) -> RewriteResult {
    result_from_output_admitting(rule, sql, output, options, &AdmissionPolicy::default())
}

/// [`result_from_output`] under an explicit [`AdmissionPolicy`]: what the caller authorizes for
/// this operation beyond an unconditional proof.
pub fn result_from_output_admitting(
    rule: &str,
    sql: &str,
    output: RuleOutput,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
) -> RewriteResult {
    result_from_output_authorized(rule, sql, output, options, policy, Authorized::default())
}

/// [`result_from_output_admitting`] with what else the caller authorizes.
pub(crate) fn result_from_output_authorized(
    rule: &str,
    sql: &str,
    output: RuleOutput,
    options: &ProveOptions,
    policy: &AdmissionPolicy,
    authorized: Authorized,
) -> RewriteResult {
    let failure_details: Vec<String> = output
        .diagnostics
        .iter()
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect();
    let success = output.success();
    let verification = verify_inner(
        sql,
        &output.sql,
        None,
        success,
        &failure_details,
        Some(rule),
        options,
        policy,
        authorized,
    );
    RewriteResult {
        rule: rule.to_string(),
        input_sql: sql.to_string(),
        sql: output.sql,
        changes: output.changes,
        diagnostics: output.diagnostics,
        verification,
        rule_success: success,
    }
}

/// Apply one rule instance (a custom rule, or a differently configured built-in) and verify it.
pub fn apply_rule_instance(rule: &dyn RewriteRule, sql: &str) -> RewriteResult {
    apply_rule_instance_with(rule, sql, &ProveOptions::default())
}

/// [`apply_rule_instance`] with prover options.
pub fn apply_rule_instance_with(
    rule: &dyn RewriteRule,
    sql: &str,
    options: &ProveOptions,
) -> RewriteResult {
    let output = rule.apply(sql);
    result_from_output(rule.name(), sql, output, options)
}

/// Apply one built-in rule and verify its output.
pub fn apply_rule(name: &str, sql: &str) -> Result<RewriteResult, RegistryError> {
    apply_rule_in(default_registry(), name, sql)
}

/// Apply one rule of `registry` and verify its output.
pub fn apply_rule_in(
    registry: &RuleRegistry,
    name: &str,
    sql: &str,
) -> Result<RewriteResult, RegistryError> {
    let rule = registry.get(name)?;
    Ok(apply_rule_instance(rule.as_ref(), sql))
}

/// Apply built-in rules in order, verifying every step and the end-to-end result.
/// The full [`canonical_rule_order`] repeats until no step changes the text. Other
/// sequences run once, including explicitly requested pairs of inverse rules.
pub fn apply_rules<S: AsRef<str>>(names: &[S], sql: &str) -> Result<PipelineResult, RegistryError> {
    apply_rules_in(default_registry(), names, sql)
}

/// Apply rules of `registry` in order, verifying every step and the end-to-end result.
pub fn apply_rules_in<S: AsRef<str>>(
    registry: &RuleRegistry,
    names: &[S],
    sql: &str,
) -> Result<PipelineResult, RegistryError> {
    let rules: Vec<Arc<dyn RewriteRule>> = names
        .iter()
        .map(|n| registry.get(n.as_ref()))
        .collect::<Result<_, _>>()?;
    let mut steps = Vec::new();
    let mut current = sql.to_string();
    let canonical =
        registry.has_builtins && names.iter().map(AsRef::as_ref).eq(canonical_rule_order());
    // Later rules can expose earlier ones (e.g. removing DISTINCT makes two CTEs
    // identical). Keep the evidence for every productive pass, including its order.
    // Bound unexpected oscillation and fail closed instead of returning a partial edit.
    const MAX_PASSES: usize = 16;
    for pass in 0..MAX_PASSES {
        let start = steps.len();
        for rule in &rules {
            let step = apply_rule_instance(rule.as_ref(), &current);
            current.clone_from(&step.sql);
            steps.push(step);
        }
        if !canonical || steps[start..].iter().any(|s| !s.rule_success) {
            break;
        }
        if steps[start..]
            .iter()
            .all(|s| s.changes == 0 && s.input_sql == s.sql)
        {
            if pass > 0 {
                steps.truncate(start);
            }
            break;
        }
        if pass + 1 == MAX_PASSES {
            let diagnostic = RuleDiagnostic::new(
                -1,
                "transform_error",
                "the canonical rewrite did not reach a fixed point",
            );
            steps.push(result_from_output(
                "canonical_rule_order",
                &current,
                RuleOutput::unchanged(sql, 0, 0, vec![diagnostic]),
                &ProveOptions::default(),
            ));
        }
    }
    Ok(combine_steps(sql, steps))
}

/// The verification of a chain of verified steps (each step's input is the previous output).
/// The first step must start at `sql`. A gap anywhere in the chain prevents trust.
///
/// Every step's checks are kept (planner checks marked `scope: step`). A failed step fails the
/// chain; a safeguarded step that was not accepted makes the chain untrusted even if a later
/// step undoes it; a chain of trusted steps is proven; otherwise the end-to-end pair is proven
/// directly, and a failed step planner check prevents trust.
pub fn combine_steps(sql: &str, steps: Vec<RewriteResult>) -> PipelineResult {
    let current = steps
        .last()
        .map(|s| s.sql.clone())
        .unwrap_or_else(|| sql.to_string());
    let step_checks: Vec<VerificationCheck> = steps
        .iter()
        .flat_map(|step| {
            step.verification.checks.iter().map(move |check| {
                let mut c = check.clone();
                c.detail = format!("{}: {}", step.rule, check.detail);
                if c.kind == "planner" {
                    c.evidence.shift_remove("scope");
                    c.evidence.shift_remove("rule");
                    c.evidence.insert("scope".into(), json!("step"));
                    c.evidence.insert("rule".into(), json!(step.rule));
                }
                c
            })
        })
        .collect();
    let rule_succeeded = steps.iter().all(|s| s.rule_success);
    let gap = std::iter::once(sql)
        .chain(steps.iter().map(|s| s.sql.as_str()))
        .zip(&steps)
        .position(|(expected, step)| step.input_sql != expected);
    let mut failure_details: Vec<String> = steps
        .iter()
        .filter(|s| !s.rule_success)
        .flat_map(|s| {
            s.diagnostics
                .iter()
                .map(move |d| format!("{}: {}: {}", s.rule, d.code, d.message))
        })
        .collect();
    if failure_details.is_empty() {
        failure_details = steps
            .iter()
            .filter(|s| !s.rule_success)
            .map(|s| format!("{}: {}", s.rule, s.verification.reason))
            .collect();
    }
    let mut refused: Vec<String> = step_checks
        .iter()
        .filter(|c| c.kind == INDEPENDENT_CHECK && c.outcome == "failed")
        .map(|c| c.detail.clone())
        .collect();
    if refused.is_empty() {
        refused = steps
            .iter()
            .filter(|s| {
                independent_family(&s.rule).is_some() && s.rule_success && !s.verification.trusted()
            })
            .map(|s| format!("{}: {}", s.rule, s.verification.reason))
            .collect();
    }
    let planner_failure = step_checks
        .iter()
        .find(|c| c.kind == "planner" && c.outcome == "failed")
        .cloned();
    let joined = |mut base: Verification, checks: &[VerificationCheck]| -> Verification {
        let mut all = checks.to_vec();
        all.append(&mut base.checks);
        base.checks = all;
        base
    };
    let verification = if !rule_succeeded {
        let base = verify_inner(
            sql,
            &current,
            None,
            false,
            &failure_details,
            None,
            &ProveOptions::default(),
            &AdmissionPolicy::default(),
            Authorized::default(),
        );
        joined(base, &step_checks)
    } else if let Some(index) = gap {
        let detail = format!("step {index} does not start at the expected input");
        let mut checks = step_checks.clone();
        checks.push(VerificationCheck::new("step_continuity", "failed", &detail));
        Verification::with(
            VerificationStatus::Unproven,
            "the rewrite steps do not form a continuous chain",
            vec![detail],
            checks,
        )
    } else if !refused.is_empty() {
        // neither a later step that undoes the change nor an end-to-end proof (by the same
        // prover the checker guards) can rescue a safeguarded step that was not accepted
        Verification::with(
            VerificationStatus::Unproven,
            "a safeguarded step was not accepted, so the pipeline is not trusted even if later steps undo it",
            refused,
            step_checks.clone(),
        )
    } else if current == sql {
        let base = verify_rewrite(sql, &current, None);
        match &planner_failure {
            Some(p) => {
                let mut all = step_checks.clone();
                all.extend(base.checks);
                Verification::with(
                    VerificationStatus::Unproven,
                    "the planner check failed",
                    vec![p.detail.clone()],
                    all,
                )
            }
            None => joined(base, &step_checks),
        }
    } else if planner_failure.is_none() && steps.iter().all(|s| s.verification.trusted()) {
        // every step was admitted, so the chain is: equivalence and its premises compose
        let admission = steps
            .iter()
            .map(|s| s.verification.admission.clone())
            .reduce(Admission::and)
            .unwrap_or_else(|| label_admission(VerificationStatus::Unchanged, ""));
        Verification::with(
            VerificationStatus::Proven,
            "every step was unchanged or proven equivalent",
            Vec::new(),
            step_checks.clone(),
        )
        .with_admission(admission)
    } else {
        // a chain with an unproven step can still be proven directly
        let base = verify_rewrite(sql, &current, None);
        match &planner_failure {
            Some(p) => {
                let mut all = step_checks.clone();
                all.extend(base.checks);
                Verification::with(
                    VerificationStatus::Unproven,
                    "the planner check failed",
                    vec![p.detail.clone()],
                    all,
                )
            }
            None => joined(base, &step_checks),
        }
    };
    let verification = if matches!(
        verification.status,
        VerificationStatus::Unproven | VerificationStatus::PlannerChecked
    ) && verification.unknown_reason.is_none()
    {
        let reason = steps
            .iter()
            .find_map(|s| {
                s.verification
                    .unknown_reason
                    .clone()
                    .map(|r| r.within(&format!("rule {}", s.rule)))
            })
            .unwrap_or_else(|| {
                VerdictReason::from_text(
                    verification.details.first().unwrap_or(&verification.reason),
                    "rewrite",
                )
            });
        verification.with_unknown_reason(Some(reason))
    } else {
        verification
    };
    PipelineResult {
        input_sql: sql.to_string(),
        sql: current,
        steps,
        verification,
    }
}

// ------------------------------------------------------------------ planner evidence

/// Inputs of [`attach_planner_check`] other than the project and the transport.
#[derive(Debug, Clone, Default)]
pub struct PlannerOptions {
    /// The BigQuery location to plan in.
    pub location: Option<String>,
    /// For SQLX: the compiled SQL of both sides (both are required).
    pub compiled_original_sql: Option<String>,
    pub compiled_rewritten_sql: Option<String>,
}

fn planner_evidence(
    check: Option<&kumosql_bq::RewriteCheck>,
    compiled_sql_used: bool,
) -> IndexMap<String, Value> {
    let mut e = IndexMap::new();
    e.insert("scope".into(), json!("end_to_end"));
    e.insert(
        "original_planned".into(),
        json!(check.and_then(|c| c.original_planned())),
    );
    e.insert(
        "rewritten_planned".into(),
        json!(check.and_then(|c| c.rewritten_planned())),
    );
    e.insert(
        "schema_matches".into(),
        json!(check.and_then(|c| c.schema_matches())),
    );
    e.insert(
        "schema_differences".into(),
        json!(check
            .map(|c| c.schema_differences.clone())
            .unwrap_or_default()),
    );
    e.insert(
        "estimated_bytes_delta".into(),
        json!(check.and_then(|c| c.estimated_bytes_delta())),
    );
    e.insert("results_compared".into(), json!(false));
    e.insert("compiled_sql_used".into(), json!(compiled_sql_used));
    e
}

/// Put `planner_check` in place of any earlier end-to-end planner record and relabel.
fn replace_end_to_end_planner_check(
    verification: &Verification,
    planner_check: VerificationCheck,
) -> Verification {
    let mut checks: Vec<VerificationCheck> = verification
        .checks
        .iter()
        .filter(|c| {
            !(c.kind == "planner"
                && ((c.outcome == "not_run" && c.detail == "No planner check was run.")
                    || c.evidence_str("scope") == Some("end_to_end")))
        })
        .cloned()
        .collect();
    let outcome = planner_check.outcome.clone();
    let detail = planner_check.detail.clone();
    checks.push(planner_check);
    if verification.status == VerificationStatus::Failed {
        return Verification {
            checks,
            ..verification.clone()
        };
    }
    if outcome == "failed" {
        return Verification::with(
            VerificationStatus::Unproven,
            "the planner check failed; query result equality was not established",
            vec![detail],
            checks,
        );
    }
    if outcome == "passed" && verification.status == VerificationStatus::Unproven {
        return Verification::with(
            VerificationStatus::PlannerChecked,
            "both queries planned with matching schemas; query result equality was not established",
            verification.details.clone(),
            checks,
        );
    }
    Verification {
        checks,
        ..verification.clone()
    }
}

/// Opt in to planner evidence for a changed result.
///
/// Planner checks compare whether both queries plan and whether their output schemas match; they
/// never compare rows and never establish equivalence. This is the only rewrite entry point that
/// talks to BigQuery, through the transport and token the caller supplies; ordinary rewriting
/// stays offline. SQLX sources need both compiled SQL strings. Only a single `SELECT` on each
/// side is planned; scripts and DML/DDL are reported as not planned.
pub fn attach_planner_check<T, K>(
    result: &T,
    project: &str,
    transport: &dyn BqTransport,
    token: &K,
    options: &PlannerOptions,
) -> Result<T, String>
where
    T: AttachEvidence,
    K: TokenProvider + ?Sized,
{
    if project.trim().is_empty() {
        return Err("a project is required to run a planner check".to_string());
    }
    let before = result.input_sql();
    let after = result.output_sql();
    let verification = result.verification();
    let not_run = |detail: &str, compiled: bool| -> T {
        let mut check = VerificationCheck::planner("not_run", detail);
        check.evidence = planner_evidence(None, compiled);
        result.with_verification(replace_end_to_end_planner_check(verification, check))
    };
    if result.rule_failed() {
        return Ok(not_run(
            "Planner check was skipped because the rewrite failed.",
            false,
        ));
    }
    if before == after {
        return Ok(not_run(
            "Planner check was skipped because the output did not change.",
            false,
        ));
    }
    let compiled_supplied =
        options.compiled_original_sql.is_some() || options.compiled_rewritten_sql.is_some();
    let is_sqlx = kumosql_sql::looks_like_sqlx(before) || kumosql_sql::looks_like_sqlx(after);
    if compiled_supplied && !is_sqlx {
        return Ok(not_run(
            "Planner check was skipped; compiled SQL overrides are only accepted for SQLX.",
            false,
        ));
    }
    let (planner_before, planner_after) = match (
        &options.compiled_original_sql,
        &options.compiled_rewritten_sql,
    ) {
        (Some(a), Some(b)) => (a.as_str(), b.as_str()),
        (None, None) if !is_sqlx => (before, after),
        (None, None) => {
            return Ok(not_run(
                "Planner check was skipped because SQLX must be compiled first; provide both compiled SQL inputs.",
                false,
            ))
        }
        _ => {
            return Ok(not_run(
                "Planner check was skipped; provide both compiled SQL inputs for SQLX.",
                false,
            ))
        }
    };
    if kumosql_sql::looks_like_sqlx(planner_before) || kumosql_sql::looks_like_sqlx(planner_after) {
        return Ok(not_run(
            "Planner check was skipped because the supplied SQLX inputs are not compiled SQL.",
            compiled_supplied,
        ));
    }
    let check = match kumosql_bq::check_rewrite(
        planner_before,
        planner_after,
        project,
        options.location.as_deref(),
        transport,
        token,
    ) {
        Ok(c) => c,
        Err(e) => {
            return Ok(not_run(
                &format!("Planner check was not run: {e}"),
                compiled_supplied,
            ))
        }
    };
    let outcome = check.outcome().as_str();
    let detail = format!("{}; query result equality was not checked", check.reason);
    let mut record = VerificationCheck::planner(outcome, detail);
    record.evidence = planner_evidence(Some(&check), compiled_supplied);
    Ok(result.with_verification(replace_end_to_end_planner_check(verification, record)))
}

// ------------------------------------------------------------------ idempotence and order

/// Whether re-running a rule list on its own output changes it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdempotenceCheck {
    pub rules: Vec<String>,
    pub idempotent: bool,
    pub sql: String,
    pub rerun_sql: String,
    pub rules_that_changed: Vec<String>,
}

impl IdempotenceCheck {
    pub fn to_json(&self) -> Value {
        json!({
            "kind": "idempotence",
            "outcome": if self.idempotent { "passed" } else { "failed" },
            "rules": self.rules,
            "rules_that_changed": self.rules_that_changed,
        })
    }
}

/// Apply `names` to `sql`, then again to the output, and compare the exact text (so formatting
/// oscillation is caught). Running the rules twice doubles the work, so this is opt in.
pub fn check_idempotence<S: AsRef<str>>(
    names: &[S],
    sql: &str,
) -> Result<IdempotenceCheck, RegistryError> {
    check_idempotence_in(default_registry(), names, sql)
}

/// [`check_idempotence`] over the rules of `registry`.
pub fn check_idempotence_in<S: AsRef<str>>(
    registry: &RuleRegistry,
    names: &[S],
    sql: &str,
) -> Result<IdempotenceCheck, RegistryError> {
    let first = apply_rules_in(registry, names, sql)?;
    let second = apply_rules_in(registry, names, &first.sql)?;
    let mut changed: Vec<String> = Vec::new();
    for step in &second.steps {
        if (step.changes > 0 || step.sql != step.input_sql) && !changed.contains(&step.rule) {
            changed.push(step.rule.clone());
        }
    }
    Ok(IdempotenceCheck {
        rules: names.iter().map(|n| n.as_ref().to_string()).collect(),
        idempotent: second.sql == first.sql && changed.is_empty(),
        sql: first.sql,
        rerun_sql: second.sql,
        rules_that_changed: changed,
    })
}

/// The built-in rules that can run together, in an order whose output is a fixed point.
///
/// `lift_subqueries` and `inline_single_use_ctes` are inverses, so a pipeline holding both undoes
/// and redoes its own work on every run: the canonical order keeps the inliner and leaves the
/// lifter (and opt-in rules) to be run on their own. Removing unused and duplicate CTEs can leave
/// another CTE with a single reader, so inlining comes after both, and after unused CTE columns
/// are pruned. Rules that re-render a
/// statement discard the layout `format_sql` produced, so `format_sql` goes last.
pub fn canonical_rule_order() -> Vec<String> {
    canonical_rule_order_in(default_registry())
}

/// [`canonical_rule_order`] for the rules of `registry`.
pub fn canonical_rule_order_in(registry: &RuleRegistry) -> Vec<String> {
    let mut names: Vec<String> = registry
        .rules()
        .filter(|(n, rule)| !matches!(*n, "lift_subqueries" | "format_sql") && !rule.opt_in())
        .map(|(n, _)| n.to_string())
        .collect();
    if let Some(position) = names.iter().position(|n| n == "inline_single_use_ctes") {
        let inliner = names.remove(position);
        // pruning needs the CTE that inlining would turn into a derived table
        let after = [
            "deduplicate_ctes",
            "remove_unused_ctes",
            "prune_unused_cte_columns",
        ]
        .iter()
        .filter_map(|n| names.iter().position(|x| x == n))
        .max();
        let at = after.map_or(0, |i| i + 1);
        names.insert(at, inliner);
    }
    if registry.contains("format_sql") {
        names.push("format_sql".to_string());
    }
    names
}
