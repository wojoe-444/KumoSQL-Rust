//! An anonymized aggregate of how much changed output has useful evidence.
//!
//! The summary is built only from evidence labels and check kinds and outcomes, never from SQL
//! text, names, paths, or the free-text reasons and details of a verification. It holds counts
//! and percentages only.
//!
//! * A result is *changed* when its output text differs from its input text.
//! * *Useful evidence* is a static equivalence proof (label `proven`) or agreement on synthetic
//!   data (a passing `synthetic_results` check) on a result that did not fail. Agreement is
//!   evidence, not proof, so it has its own count. A planner check only shows that both
//!   statements plan with matching schemas: it is neither, is reported separately and never
//!   counts toward the headline.
//! * The label buckets (`proven`, `planner_checked`, `unproven`, `failed`) are disjoint and sum
//!   to `changed`. `planner_passed`/`planner_failed` count changed results by their planner
//!   checks regardless of label, and `synthetic_agreed` counts changed, non-failed results with
//!   passing agreement; both overlap the buckets. `useful_evidence` is the union of `proven` and
//!   `synthetic_agreed`.

use serde::Serialize;
use serde_json::{json, Value};

use crate::rewrite::{EvidenceSource, VerificationStatus};

/// Below this many changed outputs a percentage could identify individual outputs, so it is
/// withheld (the counts are still reported).
pub const DEFAULT_MIN_CHANGED: usize = 5;

/// The kind of a synthetic-data check.
pub const SYNTHETIC_KIND: &str = "synthetic_results";

/// Counts and percentages of evidence over many results.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvidenceSummary {
    pub total: usize,
    pub unchanged: usize,
    pub changed: usize,
    pub proven: usize,
    pub planner_checked: usize,
    pub unproven: usize,
    pub failed: usize,
    pub planner_passed: usize,
    pub planner_failed: usize,
    pub synthetic_agreed: usize,
    pub useful_evidence: usize,
    pub pct_useful_evidence: Option<f64>,
    pub pct_proof: Option<f64>,
    pub pct_planner_only: Option<f64>,
    pub pct_no_evidence: Option<f64>,
    pub pct_planner_passed: Option<f64>,
    pub pct_synthetic_agreed: Option<f64>,
}

impl EvidenceSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "unchanged": self.unchanged,
            "changed": self.changed,
            "labels": {
                "proven": self.proven,
                "planner_checked": self.planner_checked,
                "unproven": self.unproven,
                "failed": self.failed,
            },
            "planner": {"passed": self.planner_passed, "failed": self.planner_failed},
            "useful_evidence": self.useful_evidence,
            "synthetic_agreed": self.synthetic_agreed,
            "percent_of_changed": {
                "useful_evidence": self.pct_useful_evidence,
                "proof": self.pct_proof,
                "planner_only": self.pct_planner_only,
                "no_evidence": self.pct_no_evidence,
                "planner_passed": self.pct_planner_passed,
                "synthetic_agreed": self.pct_synthetic_agreed,
            },
        })
    }
}

fn pct(part: usize, changed: usize, min_changed: usize) -> Option<f64> {
    if changed == 0 || changed < min_changed {
        return None;
    }
    Some((1000.0 * part as f64 / changed as f64).round() / 10.0)
}

/// The gate an evidence summary enforces was broken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceGateError {
    /// Unchanged text carries a changed-output label.
    UnchangedWithChangedLabel,
    /// Changed text carries the `unchanged` label.
    ChangedWithoutLabel,
}

impl std::fmt::Display for EvidenceGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            EvidenceGateError::UnchangedWithChangedLabel => {
                "unchanged output carries a changed-output label"
            }
            EvidenceGateError::ChangedWithoutLabel => {
                "changed output has no precise evidence label"
            }
        })
    }
}

impl std::error::Error for EvidenceGateError {}

/// Aggregate evidence labels over results, one output per result.
///
/// Errors if the gate is broken: unchanged text must carry `unchanged` (or `failed`) and changed
/// text one of the changed labels.
pub fn summarize_evidence<'a, T, I>(
    results: I,
    min_changed: usize,
) -> Result<EvidenceSummary, EvidenceGateError>
where
    T: EvidenceSource + ?Sized + 'a,
    I: IntoIterator<Item = &'a T>,
{
    let (mut proven, mut planner_checked, mut unproven, mut failed) = (0, 0, 0, 0);
    let (mut total, mut unchanged, mut planner_passed, mut planner_failed) = (0, 0, 0, 0);
    let (mut synthetic_agreed, mut useful) = (0, 0);
    for result in results {
        total += 1;
        let verification = result.verification();
        let status = verification.status;
        if result.input_sql() == result.output_sql() {
            if !matches!(
                status,
                VerificationStatus::Unchanged | VerificationStatus::Failed
            ) {
                return Err(EvidenceGateError::UnchangedWithChangedLabel);
            }
            unchanged += 1;
            continue;
        }
        match status {
            VerificationStatus::Proven => proven += 1,
            VerificationStatus::PlannerChecked => planner_checked += 1,
            VerificationStatus::Unproven => unproven += 1,
            VerificationStatus::Failed => failed += 1,
            VerificationStatus::Unchanged => return Err(EvidenceGateError::ChangedWithoutLabel),
        }
        let agreed = status != VerificationStatus::Failed
            && verification
                .checks
                .iter()
                .any(|c| c.kind == SYNTHETIC_KIND && c.outcome == "passed");
        synthetic_agreed += usize::from(agreed);
        useful += usize::from(agreed || status == VerificationStatus::Proven);
        for check in &verification.checks {
            if check.kind == "planner" {
                planner_passed += usize::from(check.outcome == "passed");
                planner_failed += usize::from(check.outcome == "failed");
            }
        }
    }
    let changed = total - unchanged;
    Ok(EvidenceSummary {
        total,
        unchanged,
        changed,
        proven,
        planner_checked,
        unproven,
        failed,
        planner_passed,
        planner_failed,
        synthetic_agreed,
        useful_evidence: useful,
        pct_useful_evidence: pct(useful, changed, min_changed),
        pct_proof: pct(proven, changed, min_changed),
        pct_planner_only: pct(planner_checked, changed, min_changed),
        pct_no_evidence: pct(unproven + failed, changed, min_changed),
        pct_planner_passed: pct(planner_passed, changed, min_changed),
        pct_synthetic_agreed: pct(synthetic_agreed, changed, min_changed),
    })
}
