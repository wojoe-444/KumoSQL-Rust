//! A work budget cuts a proof short at the same step on every run, and what it cuts short is
//! never a proof.

use kumosql_prover::{deadline, work, EquivalenceStatus, ProveOptions};

const LEFT: &str = "SELECT o.id, SUM(o.amount) AS total FROM orders o \
    JOIN customers c ON o.customer_id = c.id WHERE o.status = 'paid' AND c.region = 'north' \
    GROUP BY o.id";
const RIGHT: &str = "SELECT o.id, SUM(o.amount) AS total FROM orders AS o \
    INNER JOIN customers AS c ON c.id = o.customer_id WHERE c.region = 'north' AND o.status = 'paid' \
    GROUP BY o.id";

fn units_needed() -> u64 {
    let before = work::used();
    let result = work::prove_equivalent(LEFT, RIGHT, &ProveOptions::default());
    assert!(result.proven(), "{result:?}");
    work::used() - before
}

#[test]
fn a_budget_below_the_work_needed_is_not_a_proof() {
    let needed = units_needed();
    assert!(needed > 1, "the pair needs no work: {needed}");
    let cut = work::with_budget(needed - 1, || {
        work::prove_equivalent(LEFT, RIGHT, &ProveOptions::default())
    });
    assert_eq!(cut.status, EquivalenceStatus::Unknown);
    assert!(cut.timed_out);
    assert!(deadline::is_timeout_reason(&cut.reason), "{}", cut.reason);
    // like every unknown result, a cut one says why and what would settle it
    assert!(cut.unknown_reason.is_some());
    assert!(cut.reason.contains("work budget"), "{}", cut.reason);
    assert!(cut.assumptions.is_empty());
}

#[test]
fn the_exact_budget_proves_and_every_run_agrees() {
    let needed = units_needed();
    let run = || {
        work::with_budget(needed, || {
            let result = work::prove_equivalent(LEFT, RIGHT, &ProveOptions::default());
            (
                result.status,
                result.reason,
                result.diagnostics,
                result.left_fingerprint,
                work::used(),
            )
        })
    };
    let first = run();
    let second = run();
    assert_eq!(first.0, EquivalenceStatus::Proven);
    assert_eq!(first.0, second.0);
    assert_eq!(first.1, second.1);
    assert_eq!(first.2, second.2);
    assert_eq!(first.3, second.3);
    assert_eq!(second.4 - first.4, needed);
}

#[test]
fn a_cut_run_is_identical_every_time() {
    let needed = units_needed();
    let run = |budget| {
        work::with_budget(budget, || {
            let r = work::prove_equivalent(LEFT, RIGHT, &ProveOptions::default());
            (r.status, r.reason, r.timed_out, r.diagnostics)
        })
    };
    for budget in [1, needed / 2, needed - 1] {
        assert_eq!(run(budget), run(budget), "budget {budget}");
    }
}

#[test]
fn counterexample_trials_are_counted_and_a_cut_search_refutes_nothing() {
    let (left, right) = (
        "SELECT id FROM orders WHERE amount > 5",
        "SELECT id FROM orders WHERE amount > 6",
    );
    let before = work::used();
    let refuted = work::prove_equivalent(left, right, &ProveOptions::default());
    let needed = work::used() - before;
    assert_eq!(
        refuted.status,
        EquivalenceStatus::NotEquivalent,
        "{refuted:?}"
    );
    assert!(needed > 0);
    // the same budget gives the same answer every time, whatever it cuts
    for budget in [0, 1, needed / 2, needed.saturating_sub(1), needed] {
        let run = || {
            work::with_budget(budget, || {
                let r = work::prove_equivalent(left, right, &ProveOptions::default());
                (r.status, r.timed_out, r.reason)
            })
        };
        let (first, second) = (run(), run());
        assert_eq!(first, second, "budget {budget}");
        // a cut is unknown, never a proof
        assert_ne!(first.0, EquivalenceStatus::Proven, "budget {budget}");
    }
    // nothing but trials ran out: a search with no budget is unchanged
    let again = work::prove_equivalent(left, right, &ProveOptions::default());
    assert_eq!(again.status, EquivalenceStatus::NotEquivalent);
}
