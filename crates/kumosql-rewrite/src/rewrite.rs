//! Apply registered rewrite rules and check every output for equivalence.
//!
//! Every changed output is compared with its input by the equivalence prover of
//! `kumosql-prover`. Each result carries one evidence label ([`VerificationStatus`]) and separate
//! records ([`VerificationCheck`]) for the checks that support it. Only `unchanged` and `proven`
//! are trusted for automatic acceptance; a rule that did not complete is `failed`. Unknown is
//! always preferred to wrong: anything the prover cannot establish is `unproven`.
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

use std::collections::BTreeSet;
use std::sync::Arc;

use indexmap::IndexMap;
use kumosql_bq::{BqTransport, TokenProvider};
use kumosql_prover::{prove_equivalent, EquivalenceStatus, ProveOptions};
use kumosql_sql::ast::*;
use serde::Serialize;
use serde_json::{json, Value};

use crate::engine::{
    default_registry, RegistryError, RewriteRule, RuleDiagnostic, RuleOutput, RuleRegistry,
};
use crate::format::layout_only_change;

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
    /// `synthetic_results`, `rewrite`.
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
}

impl Verification {
    pub fn new(status: VerificationStatus, reason: impl Into<String>) -> Self {
        Verification {
            status,
            reason: reason.into(),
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
        Verification {
            status,
            reason: reason.into(),
            details,
            checks,
        }
    }

    /// Only `unchanged` and `proven` are trusted for automatic acceptance.
    pub fn trusted(&self) -> bool {
        matches!(
            self.status,
            VerificationStatus::Unchanged | VerificationStatus::Proven
        )
    }

    /// The same JSON shape for pipeline and per-rule results.
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status.as_str(),
            "reason": self.reason,
            "details": self.details,
            "checks": self.checks.iter().map(VerificationCheck::to_json).collect::<Vec<_>>(),
        })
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

/// Calls of functions a script creates, with their exact spelling (routine names are case
/// sensitive), or `None` when the text does not parse.
fn created_function_calls(sql: &str) -> Option<Vec<String>> {
    let statements = kumosql_sql::parse_statements(sql).ok()?;
    let mut created: BTreeSet<String> = BTreeSet::new();
    for s in &statements {
        if let Statement::CreateFunction(f) = s {
            created.insert(f.name.dotted().to_ascii_uppercase());
        }
    }
    let mut calls = Vec::new();
    if created.is_empty() {
        return Some(calls);
    }
    for s in &statements {
        s.walk_exprs(|e| {
            if let Expr::Function(f) = e {
                if created.contains(&f.name.dotted().to_ascii_uppercase()) {
                    calls.push(f.name.dotted());
                }
            }
        });
    }
    Some(calls)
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
}

fn verify_sql(
    before: &str,
    after: &str,
    dynamic: &[String],
    options: &ProveOptions,
    notes: &mut ProofNotes,
) -> Result<(), Vec<String>> {
    if layout_only_change(before, after) {
        if before != after
            && dynamic
                .iter()
                .any(|s| before.contains(s) || after.contains(s))
        {
            // layout in the template is not layout in the compiled SQL: an expansion can end in
            // a line comment, so moving a newline next to it changes what the comment swallows
            return Err(vec![
                "the layout changed in a statement holding a Dataform expression other than ref() or self(), \
                 whose expansion can be a comment; compile the SQLX to prove a change to this statement"
                    .to_string(),
            ]);
        }
        notes.methods.push("layout".to_string());
        return Ok(());
    }
    if dynamic
        .iter()
        .any(|s| before.matches(s.as_str()).count() != after.matches(s.as_str()).count())
    {
        return Err(vec![
            "a Dataform expression other than ref() or self() was dropped, added or repeated; \
             compile the SQLX to prove a change to this statement"
                .to_string(),
        ]);
    }
    match (
        created_function_calls(before),
        created_function_calls(after),
    ) {
        (Some(a), Some(b)) if a == b => {}
        (None, _) | (_, None) => {}
        _ => {
            return Err(vec![
            "a call to a function the script creates changed (function names are case sensitive)"
                .to_string(),
        ])
        }
    }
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
    if (left_script || right_script)
        && kumosql_sql::scripts::script_skeleton(before)
            != kumosql_sql::scripts::script_skeleton(after)
    {
        return Err(vec![
            "script structure changed: control flow, conditions or declarations outside the queries differ"
                .to_string(),
        ]);
    }
    let mut problems = Vec::new();
    for (index, (old, new)) in left.iter().zip(&right).enumerate() {
        let (old_shell, old_query) = statement_shell(old);
        let (new_shell, new_query) = statement_shell(new);
        if old_shell != new_shell {
            problems.push(format!("statement {index}: text outside the query changed"));
            continue;
        }
        let (Some(old_query), Some(new_query)) = (old_query, new_query) else {
            continue;
        };
        if old_query == new_query {
            continue;
        }
        let old_sql = kumosql_sql::printer::query_to_sql(&old_query);
        let new_sql = kumosql_sql::printer::query_to_sql(&new_query);
        if !dynamic.is_empty()
            && dynamic
                .iter()
                .any(|s| old_sql.contains(s.as_str()) || new_sql.contains(s.as_str()))
        {
            // a masked expression reads as one name, but it can expand to several operators,
            // a clause or nothing, and can name a CTE the masked text never mentions
            problems.push(format!(
                "statement {index}: it holds a Dataform expression other than ref() or self(), \
                 which can expand to any SQL; compile the SQLX to prove a change to this statement"
            ));
            continue;
        }
        if let Some(t) = unknown_type(&old_query).or_else(|| unknown_type(&new_query)) {
            problems.push(format!(
                "statement {index}: the query would not run on BigQuery: unknown type {t}"
            ));
            continue;
        }
        // the prover compares result bags; a rewrite must also keep ordering
        if old_query.order_by != new_query.order_by {
            problems.push(format!("statement {index}: final ORDER BY changed"));
            continue;
        }
        let proof = prove_equivalent(&old_sql, &new_sql, options);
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

fn verify_sqlx(
    before: &str,
    after: &str,
    options: &ProveOptions,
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
        let (Ok(l), Ok(r), Ok(mut dl), Ok(dr)) = masked else {
            problems.push("SQLX interpolations could not be masked".to_string());
            continue;
        };
        dl.extend(dr);
        dl.sort();
        dl.dedup();
        if let Err(p) = verify_sql(&l, &r, &dl, options, notes) {
            problems.extend(p);
        }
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
    let sqlx = kumosql_sql::looks_like_sqlx(before) || kumosql_sql::looks_like_sqlx(after);
    let accepted = !sqlx && layout_only_change(before, after);
    let detail = if accepted {
        "only whitespace and the case of keywords and built-in names changed; every comment was kept"
    } else {
        "the formatting step changed tokens or comments, not only layout"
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
pub fn verify_rewrite_with(
    before: &str,
    after: &str,
    planner_check: Option<VerificationCheck>,
    options: &ProveOptions,
) -> Verification {
    verify_inner(before, after, planner_check, true, &[], None, options)
}

fn verify_inner(
    before: &str,
    after: &str,
    planner_check: Option<VerificationCheck>,
    rewrite_succeeded: bool,
    failure_details: &[String],
    rule: Option<&str>,
    options: &ProveOptions,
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
            verify_sqlx(before, after, options, &mut notes)
        } else {
            verify_sql(before, after, &[], options, &mut notes)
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
    if ok && matches!(planner_outcome, None | Some("passed") | Some("not_run")) {
        return Verification::with(
            VerificationStatus::Proven,
            "every changed statement was proven equivalent",
            Vec::new(),
            checks,
        );
    }
    if planner_outcome == Some("passed") {
        return Verification::with(
            VerificationStatus::PlannerChecked,
            "the planner check passed, but equivalence could not be proven",
            problems,
            checks,
        );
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
    Verification::with(
        VerificationStatus::Unproven,
        "equivalence could not be proven for every changed statement",
        problems,
        checks,
    )
}

// ------------------------------------------------------------------ applying rules

/// Verify a rule's output and wrap it as a [`RewriteResult`].
pub fn result_from_output(
    rule: &str,
    sql: &str,
    output: RuleOutput,
    options: &ProveOptions,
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
    let joined = |base: Verification, checks: &[VerificationCheck]| -> Verification {
        let mut all = checks.to_vec();
        all.extend(base.checks);
        Verification::with(base.status, base.reason, base.details, all)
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
        );
        joined(base, &step_checks)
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
        Verification::with(
            VerificationStatus::Proven,
            "every step was unchanged or proven equivalent",
            Vec::new(),
            step_checks.clone(),
        )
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
/// another CTE with a single reader, so inlining comes after both. Rules that re-render a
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
        let after = ["deduplicate_ctes", "remove_unused_ctes"]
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
