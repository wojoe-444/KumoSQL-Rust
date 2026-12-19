//! A cooperative wall-clock limit for prover work.
//!
//! The prover has no external solver process to kill, so a time limit is a deadline the search
//! loops check themselves: the predicate search ([`crate::logic`]), the bounded evaluator
//! ([`crate::eval`]), the counterexample search ([`crate::search`]), the canonicalizer and the
//! conditional-proof search. A step that notices the deadline stops and reports *no answer* the
//! same way it does when it runs out of its fixed work budget: a proof step answers "not
//! proven", a search finds no database. Nothing is ever read as a proof or a refutation
//! because time ran out.
//!
//! [`scope`] installs a deadline for the current thread (nested scopes keep the earlier of the
//! two) and [`hit`] tells whether any check has seen it pass. Without a scope every check is a
//! single thread-local read.
//!
//! A scope may also carry a *work budget*: a number of [`tick`]s, which the hot loops of the
//! canonicalizer, the predicate search, the bounded evaluator and the exact-arithmetic code
//! count. Unlike a wall clock it does not depend on the machine or its load, so two runs on the
//! same input and budget stop at the same step and give the same answer. Exhausting it acts
//! exactly like a passed deadline: the work is cut short and never read as a proof or a
//! refutation. Nested scopes draw from one shared budget, so work done inside an inner call
//! counts against the outer one.

use std::cell::Cell;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

/// The smallest `--timeout-ms` accepted.
pub const MIN_TIMEOUT_MS: u64 = 1;
/// The largest `--timeout-ms` accepted: Python's `timeout_ms` is a Z3 `unsigned` below `2**32`.
pub const MAX_TIMEOUT_MS: u64 = u32::MAX as u64;

/// What the reason of a result that the time limit cut short starts with.
pub const TIMED_OUT_PREFIX: &str = "timed out: ";

/// Whether a reason says a proof attempt was cut short by its time limit. A reason that was
/// passed on with a table name in front of it ("orders: timed out: ...") counts.
pub fn is_timeout_reason(reason: &str) -> bool {
    reason.contains(TIMED_OUT_PREFIX)
}

/// How many [`tick`]s pass between two clock reads.
const CHECK_EVERY: u32 = 32;

thread_local! {
    static LIMIT: Cell<Option<Instant>> = const { Cell::new(None) };
    static HIT: Cell<bool> = const { Cell::new(false) };
    static TICKS: Cell<u32> = const { Cell::new(0) };
    /// Ticks left in the innermost work budget; `None` without one.
    static WORK_LEFT: Cell<Option<u64>> = const { Cell::new(None) };
    /// Ticks seen on this thread (only differences are meaningful).
    static WORK_USED: Cell<u64> = const { Cell::new(0) };
}

/// Parse a timeout in whole milliseconds, with an error that names the accepted range.
pub fn parse_timeout_ms(text: &str) -> Result<u64, String> {
    let range = format!("a whole number of milliseconds from {MIN_TIMEOUT_MS} to {MAX_TIMEOUT_MS}");
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid timeout {text:?}: expected {range}"));
    }
    match text.parse::<u64>() {
        Ok(ms) if (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms) => Ok(ms),
        // all digits, but zero or past u64 or the maximum
        _ => Err(format!("timeout {text} is out of range: expected {range}")),
    }
}

/// What a scope that installed a work budget gives back when it ends.
struct WorkRestore {
    /// The outer budget before this scope began.
    outer_left: Option<u64>,
    /// [`work_used`] when this scope began.
    used_at_start: u64,
}

/// Keeps a deadline installed; dropping it restores the previous one.
#[must_use = "the deadline ends when the scope is dropped"]
pub struct Scope {
    installed: bool,
    previous: Option<Instant>,
    previous_hit: bool,
    work: Option<WorkRestore>,
    _thread_bound: PhantomData<*const ()>,
}

/// Install a deadline `timeout` from now for this thread. `None` leaves any outer deadline in
/// force. Inside an outer scope the earlier deadline wins, so a nested call can only tighten the
/// limit.
pub fn scope(timeout: Option<Duration>) -> Scope {
    scope_with_work(timeout, None)
}

/// [`scope`] with an optional work budget in [`tick`]s. Inside an outer budget the smaller
/// remainder wins, and what this scope uses is subtracted from the outer budget when it ends.
pub fn scope_with_work(timeout: Option<Duration>, work: Option<u64>) -> Scope {
    let previous = LIMIT.get();
    let previous_hit = HIT.get();
    if timeout.is_none() && work.is_none() {
        return Scope {
            installed: false,
            previous,
            previous_hit,
            work: None,
            _thread_bound: PhantomData,
        };
    }
    // a limit too far away to represent is no limit
    let own = timeout.and_then(|t| Instant::now().checked_add(t));
    let merged = match (previous, own) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    LIMIT.set(merged);
    let work = work.map(|units| {
        let outer_left = WORK_LEFT.get();
        WORK_LEFT.set(Some(outer_left.map_or(units, |left| left.min(units))));
        WorkRestore {
            outer_left,
            used_at_start: WORK_USED.get(),
        }
    });
    if matches!(merged, Some(limit) if Instant::now() >= limit) || WORK_LEFT.get() == Some(0) {
        HIT.set(true);
    }
    Scope {
        installed: true,
        previous,
        previous_hit,
        work,
        _thread_bound: PhantomData,
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        if !self.installed {
            return;
        }
        // A hit belongs to the scope that saw it: an inner deadline that passed says nothing
        // about the outer one. (When both are the same instant the outer scope sees it pass at
        // its next check.)
        LIMIT.set(self.previous);
        HIT.set(self.previous_hit);
        if let Some(work) = &self.work {
            let used = WORK_USED.get().saturating_sub(work.used_at_start);
            WORK_LEFT.set(work.outer_left.map(|left| left.saturating_sub(used)));
        }
    }
}

/// Whether the deadline has passed or a step has asked for work the budget did not have (reads
/// the clock).
pub fn expired() -> bool {
    if HIT.get() {
        return true;
    }
    match LIMIT.get() {
        Some(limit) if Instant::now() >= limit => {
            HIT.set(true);
            true
        }
        _ => false,
    }
}

/// [`expired`] for hot loops: counts one unit of work and reads the clock once every few calls.
pub fn tick() -> bool {
    let budgeted = match WORK_LEFT.get() {
        Some(0) => {
            HIT.set(true);
            return true;
        }
        Some(left) => {
            WORK_LEFT.set(Some(left - 1));
            true
        }
        None => false,
    };
    WORK_USED.set(WORK_USED.get().wrapping_add(1));
    if LIMIT.get().is_none() {
        return budgeted && HIT.get();
    }
    if HIT.get() {
        return true;
    }
    let n = TICKS.get().wrapping_add(1);
    TICKS.set(n);
    n.is_multiple_of(CHECK_EVERY) && expired()
}

/// Ticks counted on this thread so far. Only differences are meaningful: the work a call used is
/// the difference around it.
pub fn work_used() -> u64 {
    WORK_USED.get()
}

/// Ticks left in the innermost work budget, `None` when there is none.
pub fn work_remaining() -> Option<u64> {
    WORK_LEFT.get()
}

/// Whether a step was cut short because the work budget ran out (as opposed to a wall-clock
/// deadline having passed): the budget is spent and some step asked for more.
pub fn work_exhausted() -> bool {
    HIT.get() && WORK_LEFT.get() == Some(0)
}

/// Run `f` with a work budget of `units` ticks (see [`scope_with_work`]).
pub fn with_work<T>(units: u64, f: impl FnOnce() -> T) -> T {
    let _scope = scope_with_work(None, Some(units));
    f()
}

/// Count `units` of work done elsewhere (a proof taken from a cache) against the budget, the way
/// running it would have. Never raises the deadline flag: the proof is complete.
pub fn charge(units: u64) {
    WORK_USED.set(WORK_USED.get().wrapping_add(units));
    if let Some(left) = WORK_LEFT.get() {
        WORK_LEFT.set(Some(left.saturating_sub(units)));
    }
}

/// Whether some check has seen the deadline pass since the outermost [`scope`] began.
pub fn hit() -> bool {
    HIT.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_whole_millisecond_counts_in_range() {
        assert_eq!(parse_timeout_ms("1"), Ok(1));
        assert_eq!(parse_timeout_ms("5000"), Ok(5000));
        assert_eq!(parse_timeout_ms("4294967295"), Ok(4_294_967_295));
        for bad in [
            "",
            "0",
            "-5",
            "+5",
            "5.0",
            "1e3",
            "abc",
            " 5",
            "4294967296",
            "99999999999999999999",
        ] {
            let e = parse_timeout_ms(bad).unwrap_err();
            assert!(
                e.contains("milliseconds from 1 to 4294967295"),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn timeout_reasons_are_recognized_with_a_name_in_front() {
        assert!(is_timeout_reason(
            "timed out: the 5 ms time limit was reached before the pair was proven or refuted"
        ));
        assert!(is_timeout_reason("orders: timed out: the 5 ms time limit"));
        assert!(!is_timeout_reason("the queries differ"));
    }

    #[test]
    fn no_scope_never_expires() {
        assert!(!expired());
        assert!(!tick());
        assert!(!hit());
    }

    #[test]
    fn a_zero_scope_is_expired_at_once_and_restores() {
        {
            let _s = scope(Some(Duration::ZERO));
            assert!(tick());
            assert!(hit());
        }
        assert!(!hit());
        assert!(!expired());
    }

    #[test]
    fn nested_scopes_keep_the_earlier_deadline() {
        let _outer = scope(Some(Duration::from_secs(3600)));
        {
            let _inner = scope(Some(Duration::ZERO));
            assert!(expired());
            assert!(hit());
        }
        // an inner deadline that passed says nothing about the outer one
        assert!(!hit());
        assert!(!expired());
    }

    #[test]
    fn a_scope_without_a_timeout_keeps_the_outer_deadline() {
        let _outer = scope(Some(Duration::ZERO));
        let _inner = scope(None);
        assert!(expired());
    }

    #[test]
    fn a_work_budget_allows_exactly_its_ticks_then_expires() {
        let _s = scope_with_work(None, Some(3));
        assert!(!tick() && !tick() && !tick());
        // spending the whole budget is not exceeding it
        assert_eq!(work_remaining(), Some(0));
        assert!(!hit() && !expired() && !work_exhausted());
        assert!(tick());
        assert!(work_exhausted());
        assert!(hit());
        assert!(expired());
    }

    #[test]
    fn work_is_counted_and_shared_with_the_outer_budget() {
        let outer = scope_with_work(None, Some(10));
        let before = work_used();
        {
            let _inner = scope_with_work(None, Some(4));
            for _ in 0..4 {
                assert!(!tick());
            }
            assert!(tick());
        }
        // the inner scope spent 4 units of the outer budget and its hit does not leak
        assert_eq!(work_used() - before, 4);
        assert_eq!(work_remaining(), Some(6));
        assert!(!hit());
        drop(outer);
        assert_eq!(work_remaining(), None);
    }

    #[test]
    fn an_inner_budget_cannot_exceed_the_outer_remainder() {
        let _outer = scope_with_work(None, Some(2));
        let _inner = scope_with_work(None, Some(100));
        assert_eq!(work_remaining(), Some(2));
    }

    #[test]
    fn charging_work_lowers_the_budget_without_raising_the_flag() {
        let _s = scope_with_work(None, Some(5));
        charge(7);
        assert_eq!(work_remaining(), Some(0));
        assert!(!hit() && !expired());
        assert!(tick());
    }

    #[test]
    fn a_far_deadline_does_not_overflow() {
        let _s = scope(Some(Duration::MAX));
        assert!(!expired());
    }
}
