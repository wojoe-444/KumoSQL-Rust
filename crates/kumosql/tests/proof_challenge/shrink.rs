//! Shrinking a classified database, and a pair of queries, while the classification holds.
//!
//! The data shrinker removes rows and replaces cells by earlier pool values (the pools list
//! simpler values first) for as long as the database keeps the same class signature: the same
//! class, observation kind and the same violated or undecided premises. A shrunk out-of-domain
//! witness therefore still violates exactly the premises it violated, and a shrunk in-domain
//! counterexample still satisfies every premise.
//!
//! The SQL shrinker only makes symmetric edits that remove context both queries share: an
//! output column at the same position, a WHERE conjunct both sides spell the same, a shared
//! ORDER BY. The difference under test is never edited away on one side. Each candidate pair is
//! accepted only if the caller's oracle (normally: prove again, then check the database again)
//! returns the same signature.

use kumosql::sql::parser::parse_query;
use kumosql::sql::printer::{expr_to_sql, query_to_sql_compact};
use kumosql::sql::{BinaryOperator, Expr, Query, SelectItem, SetExpr};

use crate::classify::{check, Question};
use crate::generate::{cell_text, Rows};

/// Bounds of one shrink.
pub const MAX_STEPS: usize = 2_000;

/// Shrink `rows` while `check` keeps `signature`. Returns the smaller database and whether a
/// bound stopped it before a fixpoint.
pub fn shrink_data(q: &Question, rows: &Rows, signature: &str) -> (Rows, bool) {
    let keeps = |cand: &Rows| check(q, cand).class.signature() == signature;
    assert!(
        keeps(rows),
        "the start database does not have the signature {signature}"
    );
    let mut cur = rows.clone();
    let mut steps = 0;
    loop {
        let mut changed = false;
        // drop rows, last table first, last row first
        for t in (0..cur.0.len()).rev() {
            let mut r = cur.0[t].len();
            while r > 0 {
                r -= 1;
                steps += 1;
                if steps > MAX_STEPS {
                    return (cur, true);
                }
                let mut cand = cur.clone();
                cand.0[t].remove(r);
                if keeps(&cand) {
                    cur = cand;
                    changed = true;
                }
            }
        }
        // simplify cells towards the start of their pool
        for t in 0..cur.0.len() {
            for r in 0..cur.0[t].len() {
                for c in 0..q.shapes[t].columns.len() {
                    let pool = &q.shapes[t].pools[c];
                    let at = pool
                        .iter()
                        .position(|v| cell_text(v) == cell_text(&cur.0[t][r][c]))
                        .unwrap_or(pool.len());
                    for simpler in pool.iter().take(at) {
                        steps += 1;
                        if steps > MAX_STEPS {
                            return (cur, true);
                        }
                        let mut cand = cur.clone();
                        cand.0[t][r][c] = simpler.clone();
                        if keeps(&cand) {
                            cur = cand;
                            changed = true;
                            break;
                        }
                    }
                }
            }
        }
        if !changed {
            return (cur, false);
        }
    }
}

fn conjuncts(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        Expr::Nested(inner)
            if matches!(
                **inner,
                Expr::BinaryOp {
                    op: BinaryOperator::And,
                    ..
                }
            ) =>
        {
            conjuncts(inner, out)
        }
        other => out.push(other.clone()),
    }
}

fn and_all(mut parts: Vec<Expr>) -> Option<Expr> {
    let first = if parts.is_empty() {
        return None;
    } else {
        parts.remove(0)
    };
    Some(parts.into_iter().fold(first, |acc, e| Expr::BinaryOp {
        left: Box::new(acc),
        op: BinaryOperator::And,
        right: Box::new(e),
    }))
}

fn select_mut(q: &mut Query) -> Option<&mut kumosql::sql::Select> {
    match &mut q.body {
        SetExpr::Select(s) => Some(s),
        _ => None,
    }
}

/// Symmetric one-step reductions of a pair, smallest change first.
pub fn sql_candidates(left: &str, right: &str) -> Vec<(String, String)> {
    let (Ok(l), Ok(r)) = (parse_query(left), parse_query(right)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // a shared ORDER BY
    if !l.order_by.is_empty() && l.order_by == r.order_by && l.limit.is_none() && r.limit.is_none()
    {
        let (mut a, mut b) = (l.clone(), r.clone());
        a.order_by.clear();
        b.order_by.clear();
        out.push((a, b));
    }
    let (mut l2, mut r2) = (l.clone(), r.clone());
    if let (Some(ls), Some(rs)) = (select_mut(&mut l2), select_mut(&mut r2)) {
        let plain =
            |items: &[SelectItem]| items.iter().all(|i| matches!(i, SelectItem::Expr { .. }));
        // an output column at the same position on both sides, last column first
        if ls.projection.len() == rs.projection.len()
            && ls.projection.len() > 1
            && plain(&ls.projection)
            && plain(&rs.projection)
            && !ls.distinct
            && !rs.distinct
            && ls.group_by.is_none()
            && rs.group_by.is_none()
        {
            for i in (0..ls.projection.len()).rev() {
                let (mut a, mut b) = (l.clone(), r.clone());
                select_mut(&mut a).unwrap().projection.remove(i);
                select_mut(&mut b).unwrap().projection.remove(i);
                out.push((a, b));
            }
        }
        // a WHERE conjunct both sides spell the same
        if let (Some(lw), Some(rw)) = (&ls.where_clause, &rs.where_clause) {
            let (mut lc, mut rc) = (Vec::new(), Vec::new());
            conjuncts(lw, &mut lc);
            conjuncts(rw, &mut rc);
            for (i, e) in lc.iter().enumerate() {
                let text = expr_to_sql(e);
                if let Some(j) = rc.iter().position(|f| expr_to_sql(f) == text) {
                    let (mut a, mut b) = (l.clone(), r.clone());
                    let (mut la, mut rb) = (lc.clone(), rc.clone());
                    la.remove(i);
                    rb.remove(j);
                    select_mut(&mut a).unwrap().where_clause = and_all(la);
                    select_mut(&mut b).unwrap().where_clause = and_all(rb);
                    out.push((a, b));
                }
            }
        }
    }
    out.into_iter()
        .map(|(a, b)| (query_to_sql_compact(&a), query_to_sql_compact(&b)))
        .collect()
}

/// Shrink a pair with `oracle`, which returns the signature a candidate pair gets (or `None`
/// when it is no longer a proven, checkable pair).
pub fn shrink_sql(
    left: &str,
    right: &str,
    signature: &str,
    oracle: &dyn Fn(&str, &str) -> Option<String>,
) -> (String, String) {
    let (mut l, mut r) = (left.to_string(), right.to_string());
    for _ in 0..64 {
        let next = sql_candidates(&l, &r)
            .into_iter()
            .find(|(a, b)| oracle(a, b).as_deref() == Some(signature));
        match next {
            Some((a, b)) => {
                l = a;
                r = b;
            }
            None => break,
        }
    }
    (l, r)
}
