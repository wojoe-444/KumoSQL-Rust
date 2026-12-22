//! Typed assumptions, a configurable admission policy and error preservation, layered on top of
//! [`crate::admission`].
//!
//! [`crate::admission::assess`] and [`crate::admission::decide`] keep their verified behavior.
//! This module reads their result: [`assess_assumptions`] adds the error-preservation analysis
//! ([`crate::error_preservation`]) and types every premise as an [`Assumption`] with a category,
//! code and subject; [`AssumptionReport::decide`] applies an [`AssumptionPolicy`] by marking the
//! premises the policy admits as discharged in a copy of the assessment, running the unchanged
//! [`crate::admission::decide`] on it, and naming the rule behind each reason.
//!
//! Premise kinds map to categories as follows. `universal`: the successful-results scope
//! (runtime errors are not modeled). `execution`: float aggregation order, same tie-breaking,
//! deterministic routines, exact arithmetic, stable-per-query calls (`stable_query`: both sides
//! see one value of `CURRENT_DATE`-style calls). `data`: declared columns, types, keys, NOT NULL,
//! foreign keys, no NaN, name resolution that depends on column types. `user`: a text the
//! prover does not recognize, which no policy admits unless it lists `user`.

use serde::{Deserialize, Serialize};

use crate::admission::{
    assess, decide, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, Discharge, Premise,
    PremiseKind, ProofAssessment, ProofOutcome,
};
use crate::canonical::{
    is_using_premise, ERRORS_ASSUMPTION, FLOAT_AGGREGATION_ASSUMPTION, NAN_ASSUMPTION,
    QUALIFIED_ASSUMPTION, ROUTINE_ASSUMPTION, USING_ASSUMPTION,
};
use crate::equivalence::{EquivalenceResult, ProveOptions};
use crate::error_preservation::{analyze, ErrorPreservation, PRESERVED_REASON};
use crate::schema::{DECLARED_FACTS_NOTE, EXACT_VALUE_PREMISE};
use crate::smt::SAME_TIE_BREAKING_ASSUMPTION;
use crate::star_columns::star_columns_subject;

/// What kind of thing an assumption is, which is what an [`AssumptionPolicy`] admits by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionCategory {
    /// Only inputs on which both queries succeed are compared; runtime errors are not modeled.
    Universal,
    /// How BigQuery executes the queries.
    Execution,
    /// What the data and the declarations say.
    Data,
    /// Something the prover does not recognize: a caller's lemma or known difference.
    User,
}

impl AssumptionCategory {
    pub const ALL: [AssumptionCategory; 4] = [
        AssumptionCategory::Universal,
        AssumptionCategory::Execution,
        AssumptionCategory::Data,
        AssumptionCategory::User,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AssumptionCategory::Universal => "universal",
            AssumptionCategory::Execution => "execution",
            AssumptionCategory::Data => "data",
            AssumptionCategory::User => "user",
        }
    }
}

impl std::str::FromStr for AssumptionCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        AssumptionCategory::ALL
            .into_iter()
            .find(|c| c.as_str() == s.trim())
            .ok_or_else(|| {
                format!("unknown assumption category `{s}`: use universal, execution, data or user")
            })
    }
}

/// The category of a premise kind.
pub fn category_of(kind: PremiseKind) -> AssumptionCategory {
    match kind {
        PremiseKind::SuccessfulResultsScope | PremiseKind::ClosedEvaluation => {
            AssumptionCategory::Universal
        }
        PremiseKind::FloatAggregationOrder
        | PremiseKind::SameTieBreaking
        | PremiseKind::Routine
        | PremiseKind::ExactArithmetic
        | PremiseKind::StableQuery => AssumptionCategory::Execution,
        PremiseKind::DeclaredType
        | PremiseKind::DeclaredFact
        | PremiseKind::NoNan
        | PremiseKind::NameResolution => AssumptionCategory::Data,
        PremiseKind::Unrecognized => AssumptionCategory::User,
    }
}

/// How an [`Assumption`] stands for the proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionStatus {
    /// Established by the bound inputs (declared types and columns).
    Input,
    /// Proved for every admissible input by a structural check.
    Proved,
    /// Restricts the claim to the inputs where it holds.
    Scope,
    /// Holds only if something outside the inputs is true.
    External,
}

/// One assumption a proof rests on, typed so tooling can act on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assumption {
    pub category: AssumptionCategory,
    /// A stable name such as `runtime_errors`, `deterministic_routines`, `not_null`.
    pub code: String,
    /// The table, column or function it concerns, if any.
    pub subject: Option<String>,
    /// The recorded text, verbatim.
    pub text: String,
    pub status: AssumptionStatus,
    /// How a proved assumption was discharged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

impl Assumption {
    /// An open assumption of a calling analysis, with the category the caller gives it.
    pub fn declared(
        category: AssumptionCategory,
        code: &str,
        subject: Option<String>,
        text: impl Into<String>,
    ) -> Self {
        Assumption {
            category,
            code: code.to_string(),
            subject,
            text: text.into(),
            status: AssumptionStatus::External,
            by: None,
        }
    }

    /// The assumption of a premise.
    pub fn of_premise(p: &Premise) -> Self {
        let (code, subject) = code_and_subject(p.kind, &p.text);
        let (status, by) = match &p.discharge {
            Discharge::Input => (AssumptionStatus::Input, None),
            Discharge::Proved(by) => (AssumptionStatus::Proved, Some(by.clone())),
            Discharge::Scope => (AssumptionStatus::Scope, None),
            Discharge::External => (AssumptionStatus::External, None),
        };
        Assumption {
            category: category_of(p.kind),
            code: code.to_string(),
            subject,
            text: p.text.clone(),
            status,
            by,
        }
    }
}

fn is_declared_key_note(text: &str) -> bool {
    text.contains(" is unique in ") && text.ends_with(" (declared key)")
}

fn exact_value_subject(text: &str) -> Option<String> {
    let suffix = format!(" {EXACT_VALUE_PREMISE}");
    let subject = text.strip_suffix(&suffix)?.trim();
    (!subject.is_empty()).then(|| subject.to_string())
}

fn is_prover_data_note(text: &str) -> bool {
    text == DECLARED_FACTS_NOTE || is_declared_key_note(text) || exact_value_subject(text).is_some()
}

/// Classify a recorded text without a proof: the category, code and subject the prover gives
/// it, still open. A text the prover did not record is `user` with the code `unclassified`.
pub fn classify_text(text: &str) -> Assumption {
    let kind = if text == ERRORS_ASSUMPTION {
        PremiseKind::SuccessfulResultsScope
    } else if text == crate::admission::CLOSED_EVALUATION_NOTE {
        PremiseKind::ClosedEvaluation
    } else if text == NAN_ASSUMPTION {
        PremiseKind::NoNan
    } else if text == FLOAT_AGGREGATION_ASSUMPTION {
        PremiseKind::FloatAggregationOrder
    } else if text == SAME_TIE_BREAKING_ASSUMPTION {
        PremiseKind::SameTieBreaking
    } else if text == ROUTINE_ASSUMPTION {
        PremiseKind::Routine
    } else if crate::volatile::is_stable_query_assumption(text) {
        PremiseKind::StableQuery
    } else if is_using_premise(text) || text == QUALIFIED_ASSUMPTION {
        PremiseKind::NameResolution
    } else if is_prover_data_note(text) || star_columns_subject(text).is_some() {
        PremiseKind::DeclaredFact
    } else {
        PremiseKind::Unrecognized
    };
    Assumption::of_premise(&Premise {
        kind,
        text: text.to_string(),
        discharge: Discharge::External,
    })
}

// A premise's code and subject are read from the kind and, for declared facts, from the shape of
// the text the schema registry wrote. Only labels depend on this: a text that does not fit gets
// a generic code and no subject, and admission never reads it.
fn code_and_subject(kind: PremiseKind, text: &str) -> (&'static str, Option<String>) {
    let before = |marker: &str| text.split(marker).next().map(str::to_string);
    match kind {
        PremiseKind::SuccessfulResultsScope => ("runtime_errors", None),
        PremiseKind::ClosedEvaluation => ("closed_evaluation", None),
        PremiseKind::NoNan => ("no_nan", None),
        PremiseKind::FloatAggregationOrder => ("float_aggregation_order", None),
        PremiseKind::SameTieBreaking => ("same_tie_breaking", None),
        PremiseKind::Routine => ("deterministic_routines", None),
        PremiseKind::ExactArithmetic => ("exact_arithmetic", None),
        PremiseKind::StableQuery => ("stable_query", None),
        PremiseKind::NameResolution if is_using_premise(text) => (
            "using_column_types",
            text.strip_prefix(USING_ASSUMPTION)
                .and_then(|rest| rest.strip_prefix(": "))
                .map(str::to_string),
        ),
        PremiseKind::NameResolution => ("qualified_name_resolution", None),
        PremiseKind::Unrecognized => match crate::shared_templates::assumption_subject(text) {
            Some(expression) => ("shared_template", Some(expression)),
            None => ("unclassified", None),
        },
        PremiseKind::DeclaredType | PremiseKind::DeclaredFact => {
            if text == DECLARED_FACTS_NOTE {
                ("declared_facts", None)
            } else if let Some(table) = star_columns_subject(text) {
                ("star_columns", Some(table))
            } else if text.ends_with(" has exactly its declared columns (declared)") {
                ("declared_columns", before(" has exactly"))
            } else if text.contains(" holds exact NUMERIC values") {
                ("exact_numeric_type", before(" holds "))
            } else if text.ends_with(" values (declared type)")
                || text.ends_with(crate::schema::USING_TYPE_SUFFIX)
            {
                ("declared_type", before(" holds "))
            } else if text.ends_with(" is NOT NULL (declared)") {
                ("not_null", before(" is NOT NULL"))
            } else if text.ends_with(" is not NaN (declared)") {
                ("not_nan", before(" is not NaN"))
            } else if let Some(column) = exact_value_subject(text) {
                ("exact_value_comparison", Some(column))
            } else if text.ends_with("(declared key)") {
                let table = text
                    .split(" is unique in ")
                    .nth(1)
                    .map(|t| t.trim_end_matches(" (declared key)").to_string());
                ("unique_key", table)
            } else if text.ends_with("(declared foreign key)") {
                ("foreign_key", before("("))
            } else if kind == PremiseKind::DeclaredType {
                ("declared_type", None)
            } else {
                ("declared_fact", None)
            }
        }
    }
}

/// The categories a policy admits wholesale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
pub struct CategorySet {
    pub universal: bool,
    pub execution: bool,
    pub data: bool,
    pub user: bool,
}

impl CategorySet {
    pub fn contains(&self, category: AssumptionCategory) -> bool {
        match category {
            AssumptionCategory::Universal => self.universal,
            AssumptionCategory::Execution => self.execution,
            AssumptionCategory::Data => self.data,
            AssumptionCategory::User => self.user,
        }
    }

    pub fn with(mut self, category: AssumptionCategory) -> Self {
        match category {
            AssumptionCategory::Universal => self.universal = true,
            AssumptionCategory::Execution => self.execution = true,
            AssumptionCategory::Data => self.data = true,
            AssumptionCategory::User => self.user = true,
        }
        self
    }
}

impl std::str::FromStr for CategorySet {
    type Err = String;

    /// A comma-separated list such as `universal,execution`; empty is the empty set.
    fn from_str(s: &str) -> Result<Self, String> {
        let mut set = CategorySet::default();
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            set = set.with(part.parse()?);
        }
        Ok(set)
    }
}

/// What a policy does with data assumptions a proof consumed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataRule {
    /// Do not admit them (the default).
    #[default]
    Refuse,
    /// Admit them as declared: the caller vouches that the data satisfies its declarations.
    Authorize,
    /// Admit them only once a check has shown they hold. KumoSQL runs no checks, so this
    /// refuses with [`AdmissionCode::Refused`] pointing at the check SQL; a caller that has run
    /// the check decides again with [`DataRule::Authorize`].
    RequireCheckSql,
}

impl std::str::FromStr for DataRule {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "refuse" => Ok(DataRule::Refuse),
            "authorize" => Ok(DataRule::Authorize),
            "require_check_sql" => Ok(DataRule::RequireCheckSql),
            other => Err(format!(
                "unknown data rule `{other}`: use refuse, authorize or require_check_sql"
            )),
        }
    }
}

/// Which assumptions automatic use may rely on, by category. A plain typed value, so a
/// configuration file can supply it later. The default admits nothing, which is the strict
/// behavior of [`AdmissionPolicy::default`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AssumptionPolicy {
    /// Categories admitted wholesale.
    pub admit: CategorySet,
    /// What to do with data assumptions when `admit.data` is not set.
    pub data: DataRule,
}

impl AssumptionPolicy {
    /// A policy from the text of a flag or a configuration value: `admit` is a comma-separated
    /// list of categories, `data` one of `refuse`, `authorize`, `require_check_sql`.
    pub fn parse(admit: &str, data: Option<&str>) -> Result<Self, String> {
        Ok(AssumptionPolicy {
            admit: admit.parse()?,
            data: data.map(str::parse).transpose()?.unwrap_or_default(),
        })
    }

    fn data_rule(&self) -> DataRule {
        if self.admit.data {
            DataRule::Authorize
        } else {
            self.data
        }
    }
}

/// An admission decision with the rule behind each reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDecision {
    pub admission: Admission,
    /// The rules that admitted or refused, in order and without repeats: proof rules
    /// (`proof.unconditional`, `proof.witness`, ...) and policy rules (`admit.universal`,
    /// `admit.execution`, `admit.user`, `data.authorize`, `data.refuse`,
    /// `data.require_check_sql`).
    pub rules: Vec<String>,
}

/// An assessment read through the assumption layer.
#[derive(Debug, Clone)]
pub struct AssumptionReport {
    /// The unchanged [`crate::admission::assess`] result.
    pub assessment: ProofAssessment,
    /// Whether both queries fail on the same inputs.
    pub error_preservation: ErrorPreservation,
    /// The assessment with the runtime-error caveat discharged when errors are preserved.
    adjusted: ProofAssessment,
}

/// [`crate::admission::assess`] plus the error-preservation analysis of the pair.
pub fn assess_assumptions(
    left: &str,
    right: &str,
    result: &EquivalenceResult,
    options: &ProveOptions,
) -> AssumptionReport {
    let assessment = assess(left, right, result, options);
    let parse = |sql: &str| {
        if kumosql_sql::looks_like_sqlx(sql) {
            return None;
        }
        kumosql_sql::parse_query(sql).ok()
    };
    let error_preservation = match (parse(left), parse(right)) {
        (Some(l), Some(r)) => analyze(&l, &r),
        _ => ErrorPreservation::unanalyzed(),
    };
    let mut adjusted = assessment.clone();
    // Classify prover-generated data notes (declared keys, exact-value comparison assumptions,
    // and the declared-facts summary note) under `Data` in the policy layer without weakening
    // `crate::admission::assess`, which keeps untyped exact-value premises unrecognized.
    for p in &mut adjusted.premises {
        if p.kind == PremiseKind::Unrecognized
            && p.discharge == Discharge::External
            && is_prover_data_note(&p.text)
        {
            p.kind = PremiseKind::DeclaredFact;
        }
    }
    if error_preservation.preserved {
        for p in &mut adjusted.premises {
            if p.kind == PremiseKind::SuccessfulResultsScope && p.discharge == Discharge::Scope {
                p.discharge = Discharge::Proved(PRESERVED_REASON.to_string());
            }
        }
        // With its only scope gone the proof is unconditional again, as for a pair that cannot fail.
        if adjusted.outcome == ProofOutcome::Scoped
            && adjusted.observation.names
            && !adjusted.observation.order_change_ignored
            && !adjusted
                .premises
                .iter()
                .any(|p| p.discharge == Discharge::Scope)
        {
            adjusted.outcome = ProofOutcome::Unconditional;
        }
    }
    AssumptionReport {
        assessment,
        error_preservation,
        adjusted,
    }
}

fn dropped(p: &Premise) -> bool {
    p.kind == PremiseKind::SuccessfulResultsScope
        && matches!(&p.discharge, Discharge::Proved(by) if by == PRESERVED_REASON)
}

impl AssumptionReport {
    /// Add an assumption of a layer around the prover, such as the shared column list of a star
    /// over an undeclared table ([`crate::star_columns`]). The text must be one
    /// [`classify_text`] types as `data` (that is how the policy and the output label it). It is
    /// external until a policy admits it, so an unconditional proof becomes conditional on it.
    /// A pair that is not proven keeps its outcome.
    pub fn with_data_assumption(mut self, text: impl Into<String>) -> Self {
        let premise = Premise {
            kind: PremiseKind::DeclaredFact,
            text: text.into(),
            discharge: Discharge::External,
        };
        for a in [&mut self.assessment, &mut self.adjusted] {
            if a.premises.iter().any(|p| p.text == premise.text) {
                continue;
            }
            a.premises.push(premise.clone());
            if matches!(
                a.outcome,
                ProofOutcome::Unconditional | ProofOutcome::Scoped
            ) {
                a.outcome = ProofOutcome::Conditional;
            }
        }
        self
    }

    /// Whether the runtime-error caveat was dropped because both queries evaluate the same
    /// potentially failing expressions over the same rows.
    pub fn error_caveat_dropped(&self) -> bool {
        self.adjusted.premises.iter().any(dropped)
    }

    /// The proof outcome after the runtime-error caveat is judged: the one `decide` uses.
    pub fn outcome(&self) -> ProofOutcome {
        self.adjusted.outcome
    }

    /// The typed assumptions that remain (the dropped caveat is not one of them).
    pub fn assumptions(&self) -> Vec<Assumption> {
        self.adjusted
            .premises
            .iter()
            .filter(|p| !dropped(p))
            .map(Assumption::of_premise)
            .collect()
    }

    /// The admission decision under `policy`: the unchanged [`decide`] on an assessment where the
    /// premises the policy admits are discharged, with the rule named for every reason.
    pub fn decide(&self, policy: &AssumptionPolicy) -> PolicyDecision {
        self.decide_assuming(policy, &[])
    }

    /// As [`decide`](Self::decide), also admitting the declared-fact premises whose text is in
    /// `assumed`: the facts an enabled assertion states, assumed to pass (for example the
    /// `premise` of an applied, asserted contract fact). Each is named
    /// with the rule `data.assume_assertion`. The note that declared facts hold in the data is
    /// admitted with them only when every declared fact the proof consumes is assumed. The
    /// outcome is unchanged (a proof resting on them stays conditional), nothing is verified, and
    /// under `require_check_sql` they still need their check.
    pub fn decide_assuming(&self, policy: &AssumptionPolicy, assumed: &[String]) -> PolicyDecision {
        let mut a = self.adjusted.clone();
        let consumed: Vec<&Premise> = a
            .premises
            .iter()
            .filter(|p| {
                p.discharge == Discharge::External
                    && p.kind == PremiseKind::DeclaredFact
                    && p.text != DECLARED_FACTS_NOTE
            })
            .collect();
        let note_assumed =
            !consumed.is_empty() && consumed.iter().all(|p| assumed.contains(&p.text));
        let is_assumed = |p: &Premise| {
            p.kind == PremiseKind::DeclaredFact
                && (assumed.contains(&p.text) || (note_assumed && p.text == DECLARED_FACTS_NOTE))
        };
        let mut relied: Vec<(String, &'static str)> = Vec::new();
        let mut check_required: Vec<String> = Vec::new();
        let rule_of = |c: AssumptionCategory| match c {
            AssumptionCategory::Universal => "admit.universal",
            AssumptionCategory::Execution => "admit.execution",
            AssumptionCategory::Data => "admit.data",
            AssumptionCategory::User => "admit.user",
        };
        for p in &mut a.premises {
            if p.discharge != Discharge::External {
                continue;
            }
            let category = category_of(p.kind);
            let rule = match category {
                AssumptionCategory::Data => match policy.data_rule() {
                    DataRule::Authorize => Some("data.authorize"),
                    DataRule::RequireCheckSql => {
                        check_required.push(p.text.clone());
                        None
                    }
                    DataRule::Refuse if is_assumed(p) => Some("data.assume_assertion"),
                    DataRule::Refuse => None,
                },
                other if policy.admit.contains(other) => Some(rule_of(other)),
                _ => None,
            };
            if let Some(rule) = rule {
                relied.push((p.text.clone(), rule));
                p.discharge = Discharge::Input;
            }
        }
        let base = AdmissionPolicy {
            accept_error_scope: policy.admit.universal,
            ..AdmissionPolicy::default()
        };
        let mut admission = decide(&a, &base);
        let mut rules: Vec<String> = Vec::new();
        let mut push = |r: &str| {
            if !rules.iter().any(|x| x == r) {
                rules.push(r.to_string());
            }
        };
        if admission.permitted {
            let all_clean = relied.is_empty()
                && !self
                    .adjusted
                    .premises
                    .iter()
                    .any(|p| p.discharge == Discharge::Scope)
                && a.outcome == ProofOutcome::Unconditional;
            push(if all_clean {
                "proof.unconditional"
            } else {
                "policy.premises_admitted"
            });
            for (text, rule) in &relied {
                admission.reasons.push(AdmissionReason::new(
                    AdmissionCode::AuthorizedPremise,
                    text.clone(),
                ));
                push(rule);
            }
            if self
                .adjusted
                .premises
                .iter()
                .any(|p| p.discharge == Discharge::Scope)
            {
                push("admit.universal");
            }
        } else {
            for reason in &mut admission.reasons {
                let premise = self
                    .adjusted
                    .premises
                    .iter()
                    .find(|p| p.text == reason.detail);
                match (reason.code, premise) {
                    (AdmissionCode::ExternalPremise, Some(p)) => {
                        if check_required.contains(&p.text) {
                            reason.code = AdmissionCode::Refused;
                            reason.detail = format!(
                                "a data assumption needs a passing check before it is admitted: {}",
                                p.text
                            );
                            push("data.require_check_sql");
                        } else if category_of(p.kind) == AssumptionCategory::Data {
                            push("data.refuse");
                        } else {
                            push(rule_of(category_of(p.kind)));
                        }
                    }
                    (AdmissionCode::OutOfScope, _)
                        if reason
                            .detail
                            .starts_with("only inputs on which both queries succeed") =>
                    {
                        push("admit.universal")
                    }
                    (code, _) => push(match code {
                        AdmissionCode::Witness => "proof.witness",
                        AdmissionCode::UnmetCondition => "proof.conditional",
                        AdmissionCode::Unsupported => "proof.unsupported",
                        AdmissionCode::TimedOut => "proof.timed_out",
                        AdmissionCode::Inconclusive => "proof.inconclusive",
                        AdmissionCode::ExternalPremise => "premise.external",
                        AdmissionCode::OutOfScope => "scope.limited",
                        _ => "check.refused",
                    }),
                }
            }
        }
        PolicyDecision { admission, rules }
    }
}
