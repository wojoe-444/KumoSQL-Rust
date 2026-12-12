//! One challenged proof: the candidate, the gate, and the run over generated databases.

use std::time::Duration;

use kumosql::prover::{EquivalenceResult, ProveOptions, ProverSchema};
use kumosql::rewrite::verify_rewrite_with;

use crate::classify::{check, verdict, Admission, Checked, DbClass, Question, Tally, Verdict};
use crate::generate::{databases, Bounds, Generated, Shape};
use crate::premises::{premises, repair, Premise};

/// How long one prover or gate call may take.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(20);

/// A successful proof selected for challenge, with exactly what the prover was given.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    /// `smoke`, `corpus` (the four-mode corpora), `targeted` or `planted`.
    pub origin: &'static str,
    pub family: String,
    /// The four-mode run mode (`sql`, `schema`, `project`, `contracts`) or `targeted`.
    pub mode: &'static str,
    pub left_sql: String,
    pub right_sql: String,
    /// The tables to generate: name, then (column, type) in order.
    pub tables: Vec<(String, Vec<(String, String)>)>,
    /// The schema the prover received, `None` in SQL-only mode.
    pub schema: Option<ProverSchema>,
    pub ordered: bool,
    pub compare_names: bool,
    pub same_tie_breaking: bool,
    /// Assumption texts the case discharges (four-mode `x_discharged_assumptions`).
    pub discharged: Vec<String>,
    /// The successful result, kept as the prover returned it.
    pub proof: EquivalenceResult,
    pub identity: bool,
    /// The four-mode evidence mode and analyst outcome, or the targeted equivalent. The challenge
    /// reads these and never changes them.
    pub evidence_mode: String,
    pub analyst_outcome: String,
}

impl Candidate {
    pub fn proof_path(&self) -> String {
        self.proof
            .proof_method
            .clone()
            .unwrap_or_else(|| "unrecorded".into())
    }

    pub fn options(&self) -> ProveOptions {
        ProveOptions {
            schema: self.schema.clone(),
            ignore_row_order: !self.ordered,
            compare_names: self.compare_names,
            same_tie_breaking: self.same_tie_breaking,
            timeout: Some(RUN_TIMEOUT),
            ..ProveOptions::default()
        }
    }

    pub fn premises(&self) -> Vec<Premise> {
        premises(&self.proof.assumptions, &self.discharged)
    }

    pub fn shapes(&self) -> Result<Vec<Shape>, String> {
        self.tables
            .iter()
            .map(|(name, cols)| Shape::new(name, cols))
            .collect()
    }
}

/// The automatic-acceptance decision for the same change.
pub trait Gate {
    fn admit(&self, candidate: &Candidate) -> Admission;
}

/// `kumosql::rewrite::verify_rewrite_with(left, right, None, options)` and
/// `Verification::trusted()`: the boolean current callers use for automatic acceptance.
pub struct PublicGate;

impl Gate for PublicGate {
    fn admit(&self, c: &Candidate) -> Admission {
        let v = verify_rewrite_with(&c.left_sql, &c.right_sql, None, &c.options());
        Admission {
            admitted: v.trusted(),
            status: v.status.as_str().to_string(),
        }
    }
}

/// A fixed answer, for planted errors and to read a pair under both gate decisions.
pub struct FixedGate(pub bool);

impl Gate for FixedGate {
    fn admit(&self, _: &Candidate) -> Admission {
        Admission {
            admitted: self.0,
            status: if self.0 {
                "planted_admitted"
            } else {
                "planted_refused"
            }
            .into(),
        }
    }
}

/// The result of challenging one candidate.
#[derive(Debug, Clone)]
pub struct Challenge {
    pub candidate: Candidate,
    pub premises: Vec<Premise>,
    pub admission: Admission,
    pub tally: Tally,
    pub verdict: Verdict,
    /// Why nothing could be generated, when the shapes have no generator.
    pub unsupported: Option<String>,
    /// The first unsupported reason the evaluator gave, if any.
    pub evaluator_unsupported: Option<String>,
    /// The generated databases (kept for shrinking and fixtures) and each one's class.
    pub databases: Vec<Generated>,
    pub classes: Vec<DbClass>,
}

impl Challenge {
    pub fn first(&self, signature_prefix: &str) -> Option<&Generated> {
        self.tally
            .first
            .iter()
            .filter(|(sig, _)| sig.starts_with(signature_prefix))
            .map(|(_, &i)| i)
            .min()
            .map(|i| &self.databases[i])
    }
}

pub fn question<'a>(
    c: &'a Candidate,
    premises: &'a [Premise],
    shapes: &'a [Shape],
) -> Question<'a> {
    Question {
        left_sql: &c.left_sql,
        right_sql: &c.right_sql,
        ordered: c.ordered,
        compare_names: c.compare_names,
        premises,
        schema: c.schema.as_ref(),
        shapes,
    }
}

pub fn generated(
    c: &Candidate,
    premises: &[Premise],
    shapes: &[Shape],
    bounds: Bounds,
) -> Vec<Generated> {
    let schema = c.schema.as_ref();
    databases(shapes, bounds, &|rows| {
        repair(premises, schema, shapes, rows)
    })
}

pub fn challenge(c: &Candidate, gate: &dyn Gate, bounds: Bounds) -> Challenge {
    let premises = c.premises();
    let admission = gate.admit(c);
    let shapes = match c.shapes() {
        Ok(s) => s,
        Err(why) => {
            return Challenge {
                candidate: c.clone(),
                premises,
                admission,
                tally: Tally::default(),
                verdict: Verdict::Unsupported,
                unsupported: Some(why),
                evaluator_unsupported: None,
                databases: Vec::new(),
                classes: Vec::new(),
            }
        }
    };
    let dbs = generated(c, &premises, &shapes, bounds);
    let q = question(c, &premises, &shapes);
    let mut tally = Tally::default();
    let mut classes = Vec::new();
    let mut evaluator_unsupported = None;
    for g in &dbs {
        let Checked { class, .. } = check(&q, &g.rows);
        if let DbClass::Unsupported(why) = &class {
            evaluator_unsupported.get_or_insert_with(|| why.clone());
        }
        tally.add(g.index, &class);
        classes.push(class);
    }
    let verdict = verdict(&tally, &classes, &premises, &admission);
    Challenge {
        candidate: c.clone(),
        premises,
        admission,
        tally,
        verdict,
        unsupported: None,
        evaluator_unsupported,
        databases: dbs,
        classes,
    }
}
