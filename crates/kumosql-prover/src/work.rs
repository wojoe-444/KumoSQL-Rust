//! Deterministic work budgets for prover work.
//!
//! A wall-clock limit ([`crate::deadline`]) cuts a long search at a different place on a slower
//! machine. A *work budget* counts units of work instead: one unit per [`tick`], which the hot
//! loops of the canonicalizer, the predicate search, the bounded evaluator and the
//! exact-arithmetic code call (each also reads the wall-clock deadline, so [`tick`] is
//! [`crate::deadline::tick`] plus a count). Equal inputs and an equal budget stop at the same
//! step and give the same answer.
//!
//! Exhausting the budget stops the loops the way a passed deadline does: they report no answer.
//! [`prove_equivalent`] adds the guard that makes it a rule: a result reached after the budget ran
//! out is never reported as a proof (see [`settle`]). Nested scopes draw from one budget.
//! The counterexample trial loop counts one unit per trial. Optional external backends are not
//! counted.

use std::cell::Cell;

use crate::deadline;
use crate::equivalence::{EquivalenceResult, EquivalenceStatus, ProveOptions};

thread_local! {
    /// Ticks left in the innermost budget; `None` without one.
    static LEFT: Cell<Option<u64>> = const { Cell::new(None) };
    /// Ticks counted on this thread (only differences are meaningful).
    static USED: Cell<u64> = const { Cell::new(0) };
    /// Some step asked for work the budget did not have.
    static CUT: Cell<bool> = const { Cell::new(false) };
}

/// What the work reason of a result the budget cut short starts with (it is also a timeout
/// reason, see [`deadline::TIMED_OUT_PREFIX`]).
pub const BUDGET_REASON: &str =
    "timed out: the work budget was reached before the pair was proven or refuted";

/// Count one unit of work. Also reads the wall-clock deadline: `true` means stop, either because
/// the deadline passed or because the work budget is spent.
pub fn tick() -> bool {
    let stop = deadline::tick();
    match LEFT.get() {
        Some(0) => {
            CUT.set(true);
            true
        }
        Some(left) => {
            LEFT.set(Some(left - 1));
            USED.set(USED.get().wrapping_add(1));
            stop
        }
        None => {
            USED.set(USED.get().wrapping_add(1));
            stop
        }
    }
}

/// Keeps a work budget installed; dropping it gives back what is left to the outer budget.
#[must_use = "the budget ends when the scope is dropped"]
pub struct Scope {
    outer_left: Option<u64>,
    outer_cut: bool,
    used_at_start: u64,
}

/// Install a budget of `units` ticks for this thread. Inside an outer budget the smaller
/// remainder wins, and what this scope used is subtracted from the outer budget when it ends.
pub fn scope(units: u64) -> Scope {
    let outer_left = LEFT.get();
    let outer_cut = CUT.get();
    LEFT.set(Some(outer_left.map_or(units, |left| left.min(units))));
    CUT.set(false);
    Scope {
        outer_left,
        outer_cut,
        used_at_start: USED.get(),
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let used = USED.get().saturating_sub(self.used_at_start);
        LEFT.set(self.outer_left.map(|left| left.saturating_sub(used)));
        // a cut inside says nothing about the outer budget
        CUT.set(self.outer_cut);
    }
}

/// Run `f` with a budget of `units` ticks.
pub fn with_budget<T>(units: u64, f: impl FnOnce() -> T) -> T {
    let _scope = scope(units);
    f()
}

/// Ticks counted on this thread so far; the work a call used is the difference around it.
pub fn used() -> u64 {
    USED.get()
}

/// Ticks left in the innermost budget, `None` when there is none.
pub fn remaining() -> Option<u64> {
    LEFT.get()
}

/// Whether some step was cut short because the budget ran out.
pub fn exhausted() -> bool {
    CUT.get()
}

/// Count `units` of work done elsewhere (a proof taken from a cache) against the budget, the way
/// running it would have. Never cuts anything: the proof is complete.
pub fn charge(units: u64) {
    USED.set(USED.get().wrapping_add(units));
    if let Some(left) = LEFT.get() {
        LEFT.set(Some(left.saturating_sub(units)));
    }
}

/// What a result may claim after the budget cut some step short: a refutation stands (its
/// counterexample was replayed on both queries in full); everything else becomes `Unknown` with
/// `timed_out`. A result reached without a cut passes through.
pub fn settle(mut result: EquivalenceResult) -> EquivalenceResult {
    if !CUT.get() || result.status == EquivalenceStatus::NotEquivalent {
        return result;
    }
    if result.status == EquivalenceStatus::Proven || !result.reason.is_empty() {
        result.diagnostics.push(format!(
            "the result before the work budget ran out: {}",
            result.reason
        ));
    }
    result.status = EquivalenceStatus::Unknown;
    result.reason = BUDGET_REASON.into();
    result.proof_method = None;
    result.counterexample = None;
    result.assumptions.clear();
    result.conditions.clear();
    result.conditional_assumptions.clear();
    result.timed_out = true;
    result.unknown_reason = Some(crate::verdict_reason::derive(
        &crate::verdict_reason::Signals {
            reason: &result.reason,
            diagnostics: &result.diagnostics,
            conditions: &result.conditions,
            timed_out: true,
            unsupported: false,
        },
        None,
        "query",
    ));
    result
}

/// [`crate::prove_equivalent`] under the work budget in force, never reporting a proof the
/// budget cut short.
pub fn prove_equivalent(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    settle(crate::shared_templates::prove_equivalent_shared(
        left, right, opts,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_allows_exactly_its_ticks_then_cuts() {
        let _s = scope(3);
        assert!(!tick() && !tick() && !tick());
        // spending the whole budget is not exceeding it
        assert_eq!(remaining(), Some(0));
        assert!(!exhausted());
        assert!(tick());
        assert!(exhausted());
    }

    #[test]
    fn work_is_counted_and_shared_with_the_outer_budget() {
        let outer = scope(10);
        let before = used();
        {
            let _inner = scope(4);
            for _ in 0..4 {
                assert!(!tick());
            }
            assert!(tick());
            assert!(exhausted());
        }
        assert_eq!(used() - before, 4);
        assert_eq!(remaining(), Some(6));
        // a cut inside says nothing about the outer budget
        assert!(!exhausted());
        drop(outer);
        assert_eq!(remaining(), None);
    }

    #[test]
    fn an_inner_budget_cannot_exceed_the_outer_remainder() {
        let _outer = scope(2);
        let _inner = scope(100);
        assert_eq!(remaining(), Some(2));
    }

    #[test]
    fn charging_work_lowers_the_budget_without_cutting() {
        let _s = scope(5);
        charge(7);
        assert_eq!(remaining(), Some(0));
        assert!(!exhausted());
        assert!(tick());
    }

    #[test]
    fn without_a_budget_ticks_only_count() {
        let before = used();
        assert!(!tick());
        assert_eq!(used() - before, 1);
        assert_eq!(remaining(), None);
    }
}
