//! Rewrite rules over a partitioned query, applied alone or in chains.
//!
//! Each rule states a claim. `Mutant` rules are deliberate faults (the oracle decides whether a database
//! separates them). `Safe` rules claim to preserve the result; one of them, `nan_blind_negation`, is a
//! plausible unsafe rewrite that is wrongly marked safe and must be caught. The last step of a chain may
//! run KumoSQL's own verified rewrite pipeline (`kumosql_rewrite::apply_rules`), whose claim is its own
//! verification status.

use kumosql_rewrite::{apply_rules, canonical_rule_order};

use super::data::Ty;
use super::expr::{and, cmp, is_bool, is_null, lit, not, push_not, BoolTest, CmpOp, Expr};
use super::oracle::{Partition, SetOp};
use super::rng::Rng;
use kumosql_eval::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The rule says its output returns the same result.
    Safe,
    /// A deliberate fault: no claim.
    Mutant,
    /// No claim: KumoSQL returned the rewrite without trusting it (`unproven` verification).
    Unverified,
}

pub struct Rule {
    pub name: &'static str,
    pub claim: Claim,
    /// Ground truth by construction, used only to check the harness itself (never by the classifier).
    pub truly_safe: bool,
    pub apply: fn(&Partition) -> Option<Partition>,
}

fn replace_branch(p: &Partition, from: &Expr, to: Expr) -> Option<Partition> {
    let k = p.branches.iter().position(|b| b == from)?;
    let mut out = p.clone();
    out.branches[k] = to;
    Some(out)
}

/// Lost NULL partition: rows on which `P` is NULL disappear.
fn drop_null_branch(p: &Partition) -> Option<Partition> {
    let k = p
        .branches
        .iter()
        .position(|b| *b == is_null(p.pred.clone()))?;
    let mut out = p.clone();
    out.branches.remove(k);
    Some(out)
}

/// Lost duplicates: `UNION ALL` read as `UNION DISTINCT`.
fn lost_duplicates(p: &Partition) -> Option<Partition> {
    (p.set_op == SetOp::UnionAll).then(|| Partition {
        set_op: SetOp::UnionDistinct,
        ..p.clone()
    })
}

/// A negation error: `NOT (a AND b)` written as `NOT a AND NOT b` (De Morgan without swapping the
/// connective), `NOT (a < b)` as `a > b`, anything else as `P IS NOT TRUE` (which overlaps the NULL branch).
fn negation_error(p: &Partition) -> Option<Partition> {
    let wrong = match &p.pred {
        Expr::And(l, r) => and(not((**l).clone()), not((**r).clone())),
        Expr::Or(l, r) => Expr::Or(Box::new(not((**l).clone())), Box::new(not((**r).clone()))),
        Expr::Cmp { op, l, r } => Expr::Cmp {
            op: match op {
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::Le => CmpOp::Ge,
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::Ge => CmpOp::Le,
                CmpOp::Eq => CmpOp::Lt,
                CmpOp::Ne => CmpOp::Ne,
            },
            l: l.clone(),
            r: r.clone(),
        },
        other => is_bool(other.clone(), BoolTest::IsNotTrue),
    };
    replace_branch(p, &not(p.pred.clone()), wrong)
}

/// A duplicated partition.
fn duplicate_branch(p: &Partition) -> Option<Partition> {
    let mut out = p.clone();
    out.branches.push(p.branches.first()?.clone());
    Some(out)
}

/// Marked safe, but not: pushes the `NOT` of the negative branch inwards and inverts ordering comparisons
/// (`NOT (a < b)` as `a >= b`). Correct except on FLOAT64 NaN.
fn nan_blind_negation(p: &Partition) -> Option<Partition> {
    let pushed = push_not(&p.pred, true);
    (pushed != not(p.pred.clone())).then_some(())?;
    replace_branch(p, &not(p.pred.clone()), pushed)
}

/// Safe: the same push without inverting ordering comparisons.
fn push_not_3vl(p: &Partition) -> Option<Partition> {
    let pushed = push_not(&p.pred, false);
    (pushed != not(p.pred.clone())).then_some(())?;
    replace_branch(p, &not(p.pred.clone()), pushed)
}

/// Safe: `WHERE NOT (P)` and `WHERE (P) IS NULL` become one branch `WHERE (P) IS NOT TRUE`.
fn merge_negative_and_null(p: &Partition) -> Option<Partition> {
    if p.set_op != SetOp::UnionAll {
        return None;
    }
    let neg = p.branches.iter().position(|b| *b == not(p.pred.clone()))?;
    let null = p
        .branches
        .iter()
        .position(|b| *b == is_null(p.pred.clone()))?;
    let mut out = p.clone();
    out.branches[neg] = is_bool(p.pred.clone(), BoolTest::IsNotTrue);
    out.branches.remove(null);
    Some(out)
}

/// Safe: `WHERE P` as `WHERE (P) IS TRUE`.
fn is_true_filter(p: &Partition) -> Option<Partition> {
    replace_branch(
        p,
        &p.pred.clone(),
        is_bool(p.pred.clone(), BoolTest::IsTrue),
    )
}

/// Safe: rotate the branches (bags and sets do not depend on branch order).
fn reorder_branches(p: &Partition) -> Option<Partition> {
    if p.branches.len() < 2 {
        return None;
    }
    let mut out = p.clone();
    out.branches.rotate_left(1);
    Some(out)
}

/// Safe: `WHERE f` as `WHERE (1 = 1) AND f`, which KumoSQL's `remove_trivial_predicates` removes again.
fn trivial_conjunct(p: &Partition) -> Option<Partition> {
    let mut out = p.clone();
    let one = || lit(Ty::Int, Value::Int64(1));
    out.branches[0] = and(cmp(CmpOp::Eq, one(), one()), p.branches.first()?.clone());
    Some(out)
}

/// Safe: read `t` through a CTE.
fn wrap_cte(p: &Partition) -> Option<Partition> {
    (!p.cte).then(|| Partition {
        cte: true,
        ..p.clone()
    })
}

pub const RULES: &[Rule] = &[
    Rule {
        name: "drop_null_branch",
        claim: Claim::Mutant,
        truly_safe: false,
        apply: drop_null_branch,
    },
    Rule {
        name: "lost_duplicates",
        claim: Claim::Mutant,
        truly_safe: false,
        apply: lost_duplicates,
    },
    Rule {
        name: "negation_error",
        claim: Claim::Mutant,
        truly_safe: false,
        apply: negation_error,
    },
    Rule {
        name: "duplicate_branch",
        claim: Claim::Mutant,
        truly_safe: false,
        apply: duplicate_branch,
    },
    Rule {
        name: "nan_blind_negation",
        claim: Claim::Safe,
        truly_safe: false,
        apply: nan_blind_negation,
    },
    Rule {
        name: "push_not_3vl",
        claim: Claim::Safe,
        truly_safe: true,
        apply: push_not_3vl,
    },
    Rule {
        name: "merge_negative_and_null",
        claim: Claim::Safe,
        truly_safe: true,
        apply: merge_negative_and_null,
    },
    Rule {
        name: "is_true_filter",
        claim: Claim::Safe,
        truly_safe: true,
        apply: is_true_filter,
    },
    Rule {
        name: "reorder_branches",
        claim: Claim::Safe,
        truly_safe: true,
        apply: reorder_branches,
    },
    Rule {
        name: "trivial_conjunct",
        claim: Claim::Safe,
        truly_safe: true,
        apply: trivial_conjunct,
    },
    Rule {
        name: "wrap_cte",
        claim: Claim::Safe,
        truly_safe: true,
        apply: wrap_cte,
    },
];

/// The SQL-level last step of a chain: KumoSQL's canonical verified rewrite pipeline.
pub const KUMOSQL_PIPELINE: &str = "kumosql_pipeline";

pub fn rule(name: &str) -> &'static Rule {
    RULES
        .iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("unknown rule {name}"))
}

/// One step of a chain: the SQL before and after, and what was claimed.
#[derive(Debug, Clone)]
pub struct Step {
    pub rule: &'static str,
    pub before: String,
    pub after: String,
    /// `Safe` for a safe rule or a trusted KumoSQL verification, `Mutant` otherwise.
    pub claim: Claim,
    /// For the KumoSQL pipeline: its verification status (`proven`, `unchanged`, ...).
    pub verification: Option<String>,
    pub truly_safe: bool,
}

/// Apply `chain` to the TLP partition of `pred`. A structural rule that does not apply makes the whole chain
/// inapplicable (`None`), so shrinking cannot silently drop a step.
pub fn apply_chain(start: &Partition, chain: &[&'static str]) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    let mut current = start.clone();
    let mut sql = current.sql();
    for name in chain {
        if *name == KUMOSQL_PIPELINE {
            let result = apply_rules(&canonical_rule_order(), &sql).ok()?;
            let status = result.verification.status.as_str().to_string();
            let claim = if result.verification.trusted() {
                Claim::Safe
            } else {
                Claim::Unverified
            };
            steps.push(Step {
                rule: KUMOSQL_PIPELINE,
                before: sql.clone(),
                after: result.sql.clone(),
                claim,
                verification: Some(status),
                truly_safe: true,
            });
            sql = result.sql;
            continue;
        }
        let r = rule(name);
        let next = (r.apply)(&current)?;
        let after = next.sql();
        steps.push(Step {
            rule: r.name,
            before: sql.clone(),
            after: after.clone(),
            claim: r.claim,
            verification: None,
            truly_safe: r.truly_safe,
        });
        current = next;
        sql = after;
    }
    Some(steps)
}

/// A random chain of one to three rules, sometimes ending in the KumoSQL pipeline. The pipeline is always the
/// last step because it returns SQL text, not a partition.
pub fn random_chain(rng: &mut Rng) -> Vec<&'static str> {
    let n = 1 + rng.below(3);
    let mut chain: Vec<&'static str> = (0..n).map(|_| rng.pick(RULES).name).collect();
    if rng.percent(35) {
        chain.push(KUMOSQL_PIPELINE);
    }
    chain
}
