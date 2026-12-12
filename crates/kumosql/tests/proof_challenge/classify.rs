//! What one database says about a successful proof, and what the pair's run adds up to.
//!
//! Classes, per database, in order of precedence:
//!
//! | Class | Meaning |
//! |---|---|
//! | `unsupported` | The evaluator declined either side. Nothing is learned |
//! | `analysis_error` | The evaluator rejects either side before running it. Reported apart |
//! | `both_errors` | Both sides raised a SQL runtime error. Two failures supply no row evidence |
//! | `one_sided_error` | One side failed and the other succeeded. Outside the successful-results scope: it refutes interchangeability, never the scoped theorem |
//! | `agree` | Both succeeded and the requested observation agrees. Finite agreement is never proof |
//! | `names_case_only` | Agreement except for output names differing only by case (a documented observation gap) |
//! | `nondeterministic`, `inexact` | A difference the evaluator itself marks as an uncontrolled choice or an inexact float reduction. Inconclusive |
//! | `out_of_domain` | A difference on a database that violates a checkable premise of the proof. Not a refutation of the restricted theorem |
//! | `undecided_premise` | A difference where no checkable premise is violated but some premise cannot be checked on data. Inconclusive |
//! | `in_domain` | A difference on a database where every premise was checked to hold. A checked counterexample to the proof |

use std::collections::BTreeMap;

use kumosql::prover::ProverSchema;

use crate::execute::{compare, run, Observation, Side};
use crate::generate::{Rows, Shape};
use crate::premises::{self, Premise, State};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbClass {
    Unsupported(String),
    AnalysisError(String),
    BothErrors,
    OneSidedError {
        failing: &'static str,
        /// A checkable premise is violated too: the database is outside the domain anyway.
        out_of_domain: bool,
    },
    Agree,
    NamesCaseOnly,
    Nondeterministic,
    Inexact,
    OutOfDomain {
        observation: &'static str,
        /// Indexes of violated premises.
        violated: Vec<usize>,
    },
    UndecidedPremise {
        observation: &'static str,
        undecided: Vec<usize>,
    },
    InDomain {
        observation: &'static str,
    },
}

impl DbClass {
    pub fn name(&self) -> &'static str {
        match self {
            DbClass::Unsupported(_) => "unsupported",
            DbClass::AnalysisError(_) => "analysis_error",
            DbClass::BothErrors => "both_errors",
            DbClass::OneSidedError { .. } => "one_sided_error",
            DbClass::Agree => "agree",
            DbClass::NamesCaseOnly => "names_case_only",
            DbClass::Nondeterministic => "nondeterministic",
            DbClass::Inexact => "inexact",
            DbClass::OutOfDomain { .. } => "out_of_domain",
            DbClass::UndecidedPremise { .. } => "undecided_premise",
            DbClass::InDomain { .. } => "in_domain",
        }
    }

    /// What the shrinker must preserve: the class, the observation kind and which premises are
    /// violated or undecided (not the free-text messages).
    pub fn signature(&self) -> String {
        match self {
            DbClass::OneSidedError {
                failing,
                out_of_domain,
            } => {
                format!("one_sided_error:{failing}:{out_of_domain}")
            }
            DbClass::OutOfDomain {
                observation,
                violated,
            } => {
                format!("out_of_domain:{observation}:{violated:?}")
            }
            DbClass::UndecidedPremise {
                observation,
                undecided,
            } => {
                format!("undecided_premise:{observation}:{undecided:?}")
            }
            DbClass::InDomain { observation } => format!("in_domain:{observation}"),
            other => other.name().to_string(),
        }
    }
}

/// The question the proof answered, and everything needed to check one database against it.
pub struct Question<'a> {
    pub left_sql: &'a str,
    pub right_sql: &'a str,
    pub ordered: bool,
    pub compare_names: bool,
    pub premises: &'a [Premise],
    /// The schema the prover received, for declared facts.
    pub schema: Option<&'a ProverSchema>,
    pub shapes: &'a [Shape],
}

/// One database checked.
#[derive(Debug, Clone)]
pub struct Checked {
    pub class: DbClass,
    pub left: Side,
    pub right: Side,
    pub states: Vec<State>,
}

pub fn check(q: &Question, rows: &Rows) -> Checked {
    let db = rows.to_database(q.shapes);
    let left = run(q.left_sql, &db);
    let right = run(q.right_sql, &db);
    let states: Vec<State> = q
        .premises
        .iter()
        .map(|p| premises::state(p, q.schema, q.shapes, rows))
        .collect();
    let violated: Vec<usize> = states
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, State::Violated(_)))
        .map(|(i, _)| i)
        .collect();
    let undecided: Vec<usize> = states
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, State::Undecided(_)))
        .map(|(i, _)| i)
        .collect();
    let class = match (&left, &right) {
        (Side::Unsupported(m), _) | (_, Side::Unsupported(m)) => DbClass::Unsupported(m.clone()),
        (Side::Invalid(m), _) | (_, Side::Invalid(m)) => DbClass::AnalysisError(m.clone()),
        (Side::Error(_), Side::Error(_)) => DbClass::BothErrors,
        (Side::Error(_), Side::Ok(_)) => DbClass::OneSidedError {
            failing: "left",
            out_of_domain: !violated.is_empty(),
        },
        (Side::Ok(_), Side::Error(_)) => DbClass::OneSidedError {
            failing: "right",
            out_of_domain: !violated.is_empty(),
        },
        (Side::Ok(l), Side::Ok(r)) => {
            let obs = compare(l, r, q.ordered, q.compare_names);
            match obs {
                Observation::Agree => DbClass::Agree,
                Observation::NamesCaseOnly(_) => DbClass::NamesCaseOnly,
                _ if !l.deterministic || !r.deterministic => DbClass::Nondeterministic,
                Observation::Rows(_) | Observation::Order if l.inexact || r.inexact => {
                    DbClass::Inexact
                }
                obs if !violated.is_empty() => DbClass::OutOfDomain {
                    observation: obs.name(),
                    violated: violated.clone(),
                },
                obs if !undecided.is_empty() => DbClass::UndecidedPremise {
                    observation: obs.name(),
                    undecided: undecided.clone(),
                },
                obs => DbClass::InDomain {
                    observation: obs.name(),
                },
            }
        }
    };
    Checked {
        class,
        left,
        right,
        states,
    }
}

/// What the automatic-acceptance gate said about the same change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    /// `Verification::trusted()` of `verify_rewrite_with`, or the planted gate.
    pub admitted: bool,
    /// The verification status, for the report.
    pub status: String,
}

/// The pair's verdict, in order of precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A checked difference on a database where every premise holds. Fails the run.
    InDomainCounterexample,
    /// The gate admitted the change automatically, and a checked difference exists on an
    /// admissible input outside the proof's own restriction: a premise only the prover chose
    /// (NaN, an external or unknown text) or the successful-results scope. Fails the run.
    UnsafeAdmission(String),
    /// The gate admitted the change, and every difference violates a declared premise the
    /// caller supplied. Reported apart: whether declarations may authorize a change is #302.
    AdmittedOnDeclaredPremise,
    /// Differences only outside the proof's domain, and the gate refused. The restriction is
    /// real and was respected.
    RestrictionRespected,
    /// No difference anywhere it could be checked. Never a proof.
    FiniteAgreement,
    /// Differences only where nothing could be decided (undecided premises, nondeterminism,
    /// inexact reductions) and the gate refused.
    Inconclusive,
    /// No database was compared.
    Unsupported,
}

impl Verdict {
    pub fn name(&self) -> &'static str {
        match self {
            Verdict::InDomainCounterexample => "in_domain_counterexample",
            Verdict::UnsafeAdmission(_) => "unsafe_admission",
            Verdict::AdmittedOnDeclaredPremise => "admitted_on_declared_premise",
            Verdict::RestrictionRespected => "restriction_respected",
            Verdict::FiniteAgreement => "finite_agreement",
            Verdict::Inconclusive => "inconclusive",
            Verdict::Unsupported => "unsupported",
        }
    }

    pub fn fails(&self) -> bool {
        matches!(
            self,
            Verdict::InDomainCounterexample | Verdict::UnsafeAdmission(_)
        )
    }
}

/// Per class: how many databases, and the first one (index) that showed it.
#[derive(Debug, Clone, Default)]
pub struct Tally {
    pub counts: BTreeMap<&'static str, usize>,
    pub first: BTreeMap<String, usize>,
    pub examined: usize,
}

impl Tally {
    pub fn add(&mut self, index: usize, class: &DbClass) {
        self.examined += 1;
        *self.counts.entry(class.name()).or_insert(0) += 1;
        self.first.entry(class.signature()).or_insert(index);
    }

    pub fn count(&self, name: &str) -> usize {
        self.counts.get(name).copied().unwrap_or(0)
    }

    pub fn compared(&self) -> usize {
        self.examined
            - self.count("unsupported")
            - self.count("analysis_error")
            - self.count("both_errors")
    }
}

/// Combine the databases of one pair with the gate's answer.
pub fn verdict(
    tally: &Tally,
    classes: &[DbClass],
    premises: &[Premise],
    admission: &Admission,
) -> Verdict {
    if tally.count("in_domain") > 0 {
        return Verdict::InDomainCounterexample;
    }
    let mut unsafe_reasons = Vec::new();
    let mut declared_only = false;
    let mut outside = false;
    for class in classes {
        match class {
            DbClass::OneSidedError {
                out_of_domain: false,
                failing,
            } => {
                outside = true;
                unsafe_reasons.push(format!(
                    "a runtime error on the {failing} side only, on an input where every checkable premise holds (successful-results scope)"
                ));
            }
            DbClass::OutOfDomain { violated, .. } => {
                outside = true;
                let external: Vec<&str> = violated
                    .iter()
                    .filter(|&&i| !premises[i].authorized)
                    .map(|&i| premises[i].text.as_str())
                    .collect();
                if external.is_empty() {
                    declared_only = true;
                } else {
                    unsafe_reasons.push(format!(
                        "a difference where only the prover's own premise fails: {}",
                        external.join("; ")
                    ));
                }
            }
            DbClass::UndecidedPremise { undecided, .. } => {
                outside = true;
                if undecided.iter().any(|&i| !premises[i].authorized) {
                    unsafe_reasons.push(
                        "a difference under a premise the data cannot check and the caller did not supply".into(),
                    );
                }
            }
            DbClass::OneSidedError {
                out_of_domain: true,
                ..
            } => outside = true,
            _ => {}
        }
    }
    unsafe_reasons.sort();
    unsafe_reasons.dedup();
    if admission.admitted && !unsafe_reasons.is_empty() {
        return Verdict::UnsafeAdmission(unsafe_reasons.join(" | "));
    }
    if admission.admitted && declared_only {
        return Verdict::AdmittedOnDeclaredPremise;
    }
    if tally.compared() == 0 && tally.count("one_sided_error") == 0 {
        return Verdict::Unsupported;
    }
    let inconclusive =
        tally.count("undecided_premise") + tally.count("nondeterministic") + tally.count("inexact");
    if outside && tally.count("out_of_domain") + tally.count("one_sided_error") > 0 {
        return Verdict::RestrictionRespected;
    }
    if inconclusive > 0 {
        return Verdict::Inconclusive;
    }
    Verdict::FiniteAgreement
}
