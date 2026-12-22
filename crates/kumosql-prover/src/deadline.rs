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
//! [`each_attempt`] sets a limit for every proof attempt of the thread that has none of its own
//! ([`crate::ProveOptions::timeout`]), so a caller can bound the proofs of code that does not pass
//! its options on.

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
    static ATTEMPT: Cell<Option<Duration>> = const { Cell::new(None) };
    static HIT: Cell<bool> = const { Cell::new(false) };
    static TICKS: Cell<u32> = const { Cell::new(0) };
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

/// Keeps a deadline installed; dropping it restores the previous one.
#[must_use = "the deadline ends when the scope is dropped"]
pub struct Scope {
    installed: bool,
    previous: Option<Instant>,
    previous_hit: bool,
    _thread_bound: PhantomData<*const ()>,
}

/// Install a deadline `timeout` from now for this thread. `None` leaves any outer deadline in
/// force. Inside an outer scope the earlier deadline wins, so a nested call can only tighten the
/// limit.
pub fn scope(timeout: Option<Duration>) -> Scope {
    let previous = LIMIT.get();
    let previous_hit = HIT.get();
    let Some(timeout) = timeout else {
        return Scope {
            installed: false,
            previous,
            previous_hit,
            _thread_bound: PhantomData,
        };
    };
    // a limit too far away to represent is no limit
    let own = Instant::now().checked_add(timeout);
    let merged = match (previous, own) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    LIMIT.set(merged);
    if matches!(merged, Some(limit) if Instant::now() >= limit) {
        HIT.set(true);
    }
    Scope {
        installed: true,
        previous,
        previous_hit,
        _thread_bound: PhantomData,
    }
}

/// Keeps the limit of [`each_attempt`]; dropping it restores the previous one.
#[must_use = "the limit ends when this is dropped"]
pub struct AttemptLimit {
    previous: Option<Duration>,
    _thread_bound: PhantomData<*const ()>,
}

/// Limit every proof attempt of this thread that names no limit of its own. `None` removes the
/// limit.
pub fn each_attempt(limit: Option<Duration>) -> AttemptLimit {
    AttemptLimit {
        previous: ATTEMPT.replace(limit),
        _thread_bound: PhantomData,
    }
}

impl Drop for AttemptLimit {
    fn drop(&mut self) {
        ATTEMPT.set(self.previous);
    }
}

/// The limit of [`each_attempt`], if one is set.
pub fn attempt_limit() -> Option<Duration> {
    ATTEMPT.get()
}

/// The scope of one proof attempt: its own `timeout`, or else the limit of [`each_attempt`]. An
/// attempt within an attempt ends with the outer one.
pub(crate) fn attempt(timeout: Option<Duration>) -> Scope {
    scope(timeout.or_else(attempt_limit))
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
    }
}

/// Whether the deadline has passed (reads the clock).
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

/// [`expired`] for hot loops: reads the clock once every few calls.
pub fn tick() -> bool {
    if LIMIT.get().is_none() {
        return false;
    }
    if HIT.get() {
        return true;
    }
    let n = TICKS.get().wrapping_add(1);
    TICKS.set(n);
    n.is_multiple_of(CHECK_EVERY) && expired()
}

/// Whether some check has seen the deadline pass since the outermost [`scope`] began.
pub fn hit() -> bool {
    HIT.get()
}

/// Time left until the innermost deadline, `None` when no deadline is installed.
pub fn remaining() -> Option<Duration> {
    if HIT.get() {
        return Some(Duration::ZERO);
    }
    LIMIT
        .get()
        .map(|limit| limit.saturating_duration_since(Instant::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attempt_without_a_limit_takes_the_one_of_the_thread() {
        {
            let _each = each_attempt(Some(Duration::ZERO));
            assert!(!expired());
            {
                let _attempt = attempt(None);
                assert!(expired());
            }
            assert!(!expired());
            let _own = attempt(Some(Duration::from_secs(60)));
            assert!(!expired());
        }
        assert_eq!(attempt_limit(), None);
        let _attempt = attempt(None);
        assert_eq!(remaining(), None);
    }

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
    fn a_far_deadline_does_not_overflow() {
        let _s = scope(Some(Duration::MAX));
        assert!(!expired());
    }
}
