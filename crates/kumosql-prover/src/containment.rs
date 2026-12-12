//! Query containment: is every row of `narrow` also a row of `broad`?
//!
//! * bag semantics (default): every row `narrow` returns, `broad` returns at least as often;
//! * set semantics: every row `narrow` returns, `broad` returns (multiplicities ignored).
//!
//! Proof methods, each sound for the semantics it is used under:
//!
//! * **equal**: the queries are equivalent;
//! * **stronger filter**: the canonical forms are equal except for filters, the root select
//!   neither aggregates nor computes windows (or only its `HAVING`/`QUALIFY` differ), every
//!   differing filter of `narrow` implies the one of `broad`, and every other filter keeps the
//!   same rows (the three-valued predicate procedure decides both);
//! * **set operations**: `A EXCEPT DISTINCT B` is within `A`, `A INTERSECT B` within `A` and `B`,
//!   a query within one branch of a `UNION ALL` (or, for sets, a `UNION`) is within the union;
//! * **set semantics**: `DISTINCT` is added to both root selects before comparing.
//!
//! A refutation is a checked database on which `narrow` returns a row `broad` does not return as
//! often (bags) or at all (sets).

use kumosql_sql::ast::*;
use serde::Serialize;

use crate::canonical::{canonicalize_query, CanonOptions};
use crate::logic::{filter_equivalent, implies, Decision, PredicateFacts};
use crate::schema::ProverSchema;
use crate::search::{find_counterexample, Comparison, SearchConfig};
use crate::smt::{align, prove_queries, Counterexample, SlotKind, SmtOptions, SmtStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentStatus {
    Contained,
    NotContained,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentSemantics {
    Bag,
    Set,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainmentResult {
    pub status: ContainmentStatus,
    pub semantics: ContainmentSemantics,
    pub reason: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    pub counterexample: Option<Counterexample>,
}

impl ContainmentResult {
    pub fn contained(&self) -> bool {
        self.status == ContainmentStatus::Contained
    }

    fn unknown(semantics: ContainmentSemantics, reason: impl Into<String>) -> Self {
        ContainmentResult {
            status: ContainmentStatus::Unknown,
            semantics,
            reason: reason.into(),
            method: None,
            assumptions: Vec::new(),
            counterexample: None,
        }
    }

    fn contained_by(
        semantics: ContainmentSemantics,
        method: &str,
        assumptions: Vec<String>,
    ) -> Self {
        ContainmentResult {
            status: ContainmentStatus::Contained,
            semantics,
            reason: "proven".into(),
            method: Some(method.into()),
            assumptions,
            counterexample: None,
        }
    }
}

/// Is `narrow` contained in `broad` as bags?
pub fn check_containment(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
) -> ContainmentResult {
    check_containment_with(
        narrow,
        broad,
        schema,
        ContainmentSemantics::Bag,
        &SearchConfig::default(),
    )
}

/// Is `narrow` contained in `broad` under `semantics`?
pub fn check_containment_with(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
    semantics: ContainmentSemantics,
    search: &SearchConfig,
) -> ContainmentResult {
    let (n, b) = match (
        kumosql_sql::parse_query(narrow),
        kumosql_sql::parse_query(broad),
    ) {
        (Ok(n), Ok(b)) => (n, b),
        (Err(e), _) | (_, Err(e)) => {
            return ContainmentResult::unknown(semantics, format!("parse error: {e}"))
        }
    };
    let opts = SmtOptions {
        schema,
        ignore_row_order: true,
        compare_names: false,
        counterexamples: false,
        conditional: false,
        search: *search,
        ..SmtOptions::default()
    };
    if let Some(r) = prove_contained(&n, &b, semantics, &opts, 0) {
        return r;
    }
    let cmp = match semantics {
        ContainmentSemantics::Bag => Comparison::SubBag,
        ContainmentSemantics::Set => Comparison::SubSet,
    };
    if let Some(found) = find_counterexample(&n, &b, schema, search, cmp) {
        return ContainmentResult {
            status: ContainmentStatus::NotContained,
            semantics,
            reason: "a database on which the narrow query returns a row the broad one does not (as often) was found and checked".into(),
            method: Some("bounded counterexample search".into()),
            assumptions: Vec::new(),
            counterexample: Some(Counterexample::from_found(&found)),
        };
    }
    ContainmentResult::unknown(semantics, "no proof and no counterexample was found")
}

fn distinct_root(q: &Query) -> Query {
    let mut q = q.clone();
    if let SetExpr::Select(s) = &mut q.body {
        s.distinct = true;
    }
    q
}

fn branches(body: &SetExpr, distinct_ok: bool) -> Vec<SetExpr> {
    match body {
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier,
            mode: None,
            corresponding: None,
            left,
            right,
        } if *quantifier == SetQuantifier::All || distinct_ok => {
            let mut out = branches(left, distinct_ok);
            out.extend(branches(right, distinct_ok));
            out
        }
        other => vec![other.clone()],
    }
}

fn prove_contained(
    n: &Query,
    b: &Query,
    semantics: ContainmentSemantics,
    opts: &SmtOptions,
    depth: usize,
) -> Option<ContainmentResult> {
    if depth > 3 {
        return None;
    }
    let (n, b) = match semantics {
        ContainmentSemantics::Set => (distinct_root(n), distinct_root(b)),
        ContainmentSemantics::Bag => (n.clone(), b.clone()),
    };
    let eq = prove_queries(&n, &b, opts);
    if eq.status == SmtStatus::Proven {
        return Some(ContainmentResult::contained_by(
            semantics,
            "equal",
            eq.assumptions,
        ));
    }
    if let Some(r) = stronger_filter(&n, &b, semantics, opts) {
        return Some(r);
    }
    let plain = |q: &Query| q.with.is_none() && q.order_by.is_empty() && q.limit.is_none();
    // narrow is a set operation
    if plain(&n) {
        if let SetExpr::SetOperation {
            op,
            quantifier,
            mode: None,
            corresponding: None,
            left,
            right,
        } = &n.body
        {
            // a DISTINCT result holds each row once: within `broad` as a bag iff as a set
            let set = ContainmentSemantics::Set;
            let candidates: Vec<(&SetExpr, ContainmentSemantics)> = match (op, quantifier) {
                (SetOperator::Except, SetQuantifier::Distinct) => vec![(left, set)],
                (SetOperator::Except, SetQuantifier::All) => vec![(left, semantics)],
                (SetOperator::Intersect, SetQuantifier::Distinct) => {
                    vec![(left, set), (right, set)]
                }
                (SetOperator::Intersect, SetQuantifier::All) => {
                    vec![(left, semantics), (right, semantics)]
                }
                _ => vec![],
            };
            for (side, sem) in candidates {
                if let Some(r) =
                    prove_contained(&Query::from_body(side.clone()), &b, sem, opts, depth + 1)
                {
                    return Some(ContainmentResult {
                        method: Some(format!("set operation+{}", r.method.unwrap_or_default())),
                        semantics,
                        ..r
                    });
                }
            }
        }
    }
    // broad is a union: within one of its branches
    if plain(&b) {
        let parts = branches(&b.body, semantics == ContainmentSemantics::Set);
        if parts.len() > 1 {
            for part in parts {
                if let Some(r) =
                    prove_contained(&n, &Query::from_body(part), semantics, opts, depth + 1)
                {
                    return Some(ContainmentResult {
                        method: Some(format!("union branch+{}", r.method.unwrap_or_default())),
                        ..r
                    });
                }
            }
        }
    }
    None
}

fn root_select(q: &Query) -> Option<&Select> {
    match &q.body {
        SetExpr::Select(s) => Some(s),
        _ => None,
    }
}

/// Does `q` keep only some of its rows by position (`LIMIT`/`OFFSET`, pipe `LIMIT`)?
fn selects_rows_by_position(q: &Query) -> bool {
    q.limit.is_some() || q.pipes.iter().any(|p| matches!(p, PipeOperator::Limit(_)))
}

fn stronger_filter(
    n: &Query,
    b: &Query,
    semantics: ContainmentSemantics,
    opts: &SmtOptions,
) -> Option<ContainmentResult> {
    let copts = CanonOptions {
        schema: opts.schema,
        ignore_row_order: true,
        compare_names: false,
        ..CanonOptions::default()
    };
    let nc = canonicalize_query(n, &copts).ok()?;
    let bc = canonicalize_query(b, &copts).ok()?;
    // A narrower filter only narrows the result when nothing after the filter picks rows by
    // position or by chance. `LIMIT`/`OFFSET` keep the first rows of whatever the filter leaves
    // (`a > 10 ... LIMIT 5` and `a > 5 ... LIMIT 5` can be disjoint), and a per-row volatile
    // call (`RAND() < 0.5`) draws afresh in each query, so two copies of it are not one
    // predicate and a "contradiction" between draws is not one. Both sides are checked: a limit
    // or a draw on either breaks the argument.
    if [n, b, &nc.query, &bc.query]
        .into_iter()
        .any(selects_rows_by_position)
    {
        return None;
    }
    for q in [n, b] {
        let (blocking, _) = crate::smt::nondeterminism(q, opts.schema, opts.same_tie_breaking);
        if !blocking.is_empty() {
            return None;
        }
    }
    let alignment = align(&nc, &bc, opts.schema)?;
    let root = root_select(&nc.query)?;
    let aggregated = root.group_by.is_some()
        || root.projection.iter().any(
            |i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)),
        );
    let windows = root
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_window(expr)));
    // which slots belong to the root select: they come last in slot order
    let root_slots = 1 + usize::from(aggregated) + usize::from(root.qualify.is_some());
    let first_root = alignment.pairs.len().checked_sub(root_slots)?;
    let mut assumptions = Vec::new();
    let mut narrowed = false;
    for (i, (a, c)) in alignment.pairs.iter().enumerate() {
        if a.expr == c.expr {
            continue;
        }
        let same = filter_equivalent(&a.expr, &c.expr, &a.facts);
        if same.holds() {
            continue;
        }
        let monotone = i >= first_root
            && match a.kind {
                SlotKind::Where => !aggregated && !windows,
                SlotKind::Having => !windows,
                SlotKind::Qualify => true,
                SlotKind::On => false,
            };
        if !monotone {
            return None;
        }
        match implies(&a.expr, &c.expr, &PredicateFacts::default()) {
            Decision::Holds => {}
            _ => match implies(&a.expr, &c.expr, &a.facts) {
                Decision::Holds => assumptions.extend(a.fact_texts.iter().cloned()),
                _ => return None,
            },
        }
        narrowed = true;
    }
    if !narrowed {
        return None;
    }
    // the predicate procedure orders FLOAT64 values totally (a < b, a = b or a > b for non-NULL
    // values), which NaN breaks; the `equal` proof records the same assumption
    assumptions.push(crate::canonical::NAN_ASSUMPTION.to_string());
    assumptions.extend(nc.assumptions.iter().cloned());
    assumptions.extend(bc.assumptions.iter().cloned());
    assumptions.push(crate::canonical::ERRORS_ASSUMPTION.to_string());
    Some(ContainmentResult::contained_by(
        semantics,
        "stronger filter over the same rows",
        crate::util::dedup(assumptions),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stronger_predicates_are_contained() {
        let r = check_containment(
            "SELECT a, b FROM t WHERE a > 10",
            "SELECT a, b FROM t WHERE a > 5",
            None,
        );
        assert!(r.contained(), "{r:?}");
        assert_eq!(
            r.method.as_deref(),
            Some("stronger filter over the same rows")
        );
        let r = check_containment(
            "SELECT a FROM t WHERE a > 5",
            "SELECT a FROM t WHERE a > 10",
            None,
        );
        assert_eq!(r.status, ContainmentStatus::NotContained, "{r:?}");
        let r = check_containment(
            "SELECT a FROM t WHERE a = 1 AND b = 2",
            "SELECT a FROM t",
            None,
        );
        assert!(r.contained(), "{r:?}");
    }

    #[test]
    fn aggregates_are_not_monotone() {
        let r = check_containment(
            "SELECT k, SUM(v) AS s FROM t WHERE v > 10 GROUP BY k",
            "SELECT k, SUM(v) AS s FROM t WHERE v > 5 GROUP BY k",
            None,
        );
        assert!(!r.contained(), "{r:?}");
        let r = check_containment(
            "SELECT k, SUM(v) AS s FROM t GROUP BY k HAVING SUM(v) > 10",
            "SELECT k, SUM(v) AS s FROM t GROUP BY k HAVING SUM(v) > 5",
            None,
        );
        assert!(r.contained(), "{r:?}");
    }

    #[test]
    fn bags_and_sets() {
        let r = check_containment("SELECT a FROM t", "SELECT DISTINCT a FROM t", None);
        assert_eq!(r.status, ContainmentStatus::NotContained, "{r:?}");
        let r = check_containment_with(
            "SELECT a FROM t",
            "SELECT DISTINCT a FROM t",
            None,
            ContainmentSemantics::Set,
            &SearchConfig::default(),
        );
        assert!(r.contained(), "{r:?}");
        let r = check_containment("SELECT DISTINCT a FROM t", "SELECT a FROM t", None);
        assert!(
            !matches!(r.status, ContainmentStatus::NotContained),
            "{r:?}"
        );
    }

    #[test]
    fn set_operations() {
        let r = check_containment(
            "SELECT a FROM t WHERE a > 3",
            "SELECT a FROM u UNION ALL SELECT a FROM t",
            None,
        );
        assert!(r.contained(), "{r:?}");
        let r = check_containment(
            "SELECT a FROM t INTERSECT DISTINCT SELECT a FROM u",
            "SELECT DISTINCT a FROM u",
            None,
        );
        assert!(r.contained(), "{r:?}");
    }

    fn assert_not_proven(narrow: &str, broad: &str) {
        let r = check_containment(narrow, broad, None);
        assert!(!r.contained(), "{narrow} in {broad}: {r:?}");
    }

    #[test]
    fn limit_and_offset_defeat_a_stronger_filter() {
        // a = 6..15: the first five rows above 10 and the first five above 5 are disjoint
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5",
            "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5 OFFSET 2",
            "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5 OFFSET 2",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5",
            "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5 OFFSET 2",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5",
            "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 ORDER BY a OFFSET 2",
            "SELECT a FROM t WHERE a > 5 ORDER BY a OFFSET 2",
        );
        assert_not_proven(
            "FROM t |> WHERE a > 10 |> ORDER BY a |> LIMIT 5 |> SELECT a",
            "FROM t |> WHERE a > 5 |> ORDER BY a |> LIMIT 5 |> SELECT a",
        );
    }

    #[test]
    fn filters_after_an_inner_limit_stay_monotone() {
        // positive control: the filter runs on the limited rows, so a stronger one keeps a subset
        let r = check_containment(
            "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 10",
            "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 5",
            None,
        );
        // the inner LIMIT is judged by the equality prover, so only the absence of a
        // false `Contained` for the limited root is required above; this one may be proven
        assert_ne!(r.status, ContainmentStatus::NotContained, "{r:?}");
    }

    #[test]
    fn per_row_volatile_conjuncts_block_a_stronger_filter() {
        // independent draws: the narrow draw can keep a row the broad draw drops
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 AND RAND() < 0.5",
            "SELECT a FROM t WHERE a > 5 AND RAND() < 0.5",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10",
            "SELECT a FROM t WHERE a > 5 AND RAND() < 0.5",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 AND RAND() < 0.5",
            "SELECT a FROM t WHERE a > 5",
        );
        // two draws are not one predicate: this "contradiction" can be satisfied
        assert_not_proven(
            "SELECT a FROM t WHERE RAND() < 0.5 AND NOT (RAND() < 0.5)",
            "SELECT a FROM t WHERE a > 100",
        );
        assert_not_proven(
            "SELECT a, RAND() AS r FROM t WHERE a > 10",
            "SELECT a, RAND() AS r FROM t WHERE a > 5",
        );
    }

    #[test]
    fn stronger_filter_controls_without_limits_or_volatility() {
        for (n, b) in [
            (
                "SELECT a FROM t WHERE a > 10",
                "SELECT a FROM t WHERE a > 5",
            ),
            (
                "SELECT a FROM t WHERE a > 10 ORDER BY a",
                "SELECT a FROM t WHERE a > 5 ORDER BY a",
            ),
            (
                "SELECT a FROM t WHERE a > 10 AND b < 3",
                "SELECT a FROM t WHERE a > 5 AND b < 3",
            ),
        ] {
            let r = check_containment(n, b, None);
            assert!(r.contained(), "{n}: {r:?}");
            assert_eq!(
                r.method.as_deref(),
                Some("stronger filter over the same rows")
            );
        }
    }

    #[test]
    fn stronger_filter_discloses_the_nan_assumption() {
        // (a < 5 OR a >= 5) is TRUE for every non-NULL value only if FLOAT64 has no NaN
        for broad in [
            "SELECT a FROM t WHERE (a < 5 OR a >= 5) AND b > 5",
            "SELECT a FROM t WHERE (a <= 5 OR a > 5) AND b > 5",
            "SELECT a FROM t WHERE a = a AND b > 5",
        ] {
            let r = check_containment(
                "SELECT a FROM t WHERE a IS NOT NULL AND b > 10",
                broad,
                None,
            );
            assert!(r.contained(), "{broad}: {r:?}");
            assert!(
                r.assumptions
                    .iter()
                    .any(|a| a == crate::canonical::NAN_ASSUMPTION),
                "{broad}: {r:?}"
            );
        }
    }
}
