//! "Equivalent except when P": a verified predicate covering where two queries differ.
//!
//! [`find_difference_surface`] looks for a predicate `P` such that the two queries return the
//! same rows on every database where no row satisfies `P`. Three searches, each verified:
//!
//! * **filter difference**: the canonical forms are equal except for one `WHERE` filter (`L`
//!   against `R`). Candidates (the negation of the extra conjuncts, the gap between two ranges
//!   of one column, and finally the exact `L IS TRUE <> R IS TRUE`) are checked with the
//!   three-valued predicate procedure: `L AND (P) IS NOT TRUE` must keep the same rows as
//!   `R AND (P) IS NOT TRUE`. `exact` says whether every row satisfying `P` really differs;
//! * **join kind**: making one `LEFT JOIN` an `INNER JOIN` proves the pair; the difference is
//!   the preserved rows without a match (`NOT EXISTS (...)`), by the outer-join identity;
//! * **conditions**: the pair is proven under NOT NULL, unique or foreign-key conditions
//!   ([`crate::smt`]); the difference is the rows breaking them.

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::equivalence::ProveOptions;
use crate::logic::{filter_equivalent, implies, PredicateFacts};
use crate::smt::{
    prove_queries, static_proof, Condition, ConditionKind, Counterexample, SlotKind, SmtOptions,
};
use crate::util::{and_all, or_all, quote_path, split_conjuncts};

/// What kind of difference a surface describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceKind {
    /// The queries filter rows differently.
    FilterDifference,
    /// A LEFT JOIN keeps rows an INNER JOIN drops.
    UnmatchedJoinRows,
    /// NULLs in a column make the difference.
    NullValues,
    /// Repeated key values make the difference.
    DuplicateKeys,
    /// Rows without a parent row make the difference.
    MissingParentRows,
    /// FLOAT64 NaN values make the difference.
    NanValues,
}

/// A verified difference predicate.
#[derive(Debug, Clone, Serialize)]
pub struct DifferenceSurface {
    /// The predicate, over the columns of [`DifferenceSurface::tables`].
    pub predicate_sql: String,
    pub kind: DifferenceKind,
    pub description: String,
    /// Proven: on every database where no row satisfies the predicate the queries agree.
    pub verified: bool,
    /// Every row satisfying the predicate is a row the queries treat differently.
    pub exact: bool,
    /// The tables the predicate reads.
    pub tables: Vec<String>,
    /// A query counting the rows satisfying the predicate, when it reads one table.
    pub check_sql: Option<String>,
    /// A database on which the queries differ.
    pub witness: Option<Counterexample>,
}

impl DifferenceSurface {
    /// Lines for a terminal.
    pub fn describe(&self) -> String {
        let mut lines = vec![
            format!("equivalent except when: {}", self.predicate_sql),
            format!("  {}", self.description),
            format!(
                "  verified: {}; exact: {}",
                if self.verified { "yes" } else { "no" },
                if self.exact {
                    "yes"
                } else {
                    "no (it covers the difference)"
                }
            ),
        ];
        if !self.tables.is_empty() {
            lines.push(format!("  tables: {}", self.tables.join(", ")));
        }
        if let Some(c) = &self.check_sql {
            lines.push(format!("  check: {c}"));
        }
        lines.join("\n")
    }
}

/// A verified difference predicate for two queries that are not proven equivalent.
pub fn find_difference_surface(
    left: &str,
    right: &str,
    opts: &ProveOptions,
) -> Option<DifferenceSurface> {
    let (left, right) = crate::sqlx::Input::pair(left, right).ok()?;
    if left.dynamic {
        return None;
    }
    let l = kumosql_sql::parse_query(&left.sql).ok()?;
    let r = kumosql_sql::parse_query(&right.sql).ok()?;
    let bound = opts.schema.as_ref().and_then(|s| left.schema(s));
    let smt = SmtOptions {
        schema: bound.as_ref().or(opts.schema.as_ref()),
        ignore_row_order: opts.ignore_row_order,
        compare_names: opts.compare_names,
        counterexamples: false,
        conditional: false,
        search: opts.search,
        ..SmtOptions::default()
    };
    if static_proof(&l, &r, smt.schema, &smt).proven {
        return None;
    }
    let mut surface = filter_surface(&l, &r, &smt)
        .or_else(|| join_surface(&l, &r, &smt))
        .or_else(|| condition_surface(&l, &r, &smt))?;
    if opts.counterexamples {
        surface.witness = crate::search::find_counterexample(
            &l,
            &r,
            smt.schema,
            &opts.search,
            crate::search::Comparison::Equal,
        )
        .map(|f| Counterexample::from_found(&f));
    }
    surface.tables = surface
        .tables
        .into_iter()
        .map(|t| left.restore(t))
        .collect();
    surface.check_sql = surface.check_sql.map(|sql| left.restore(sql));
    surface.predicate_sql = left.restore(surface.predicate_sql);
    surface.description = left.restore(surface.description);
    surface.witness = surface.witness.map(|w| left.restore_witness(w));
    Some(surface)
}

fn is_true(e: &Expr, negated: bool) -> Expr {
    Expr::IsBool {
        expr: Box::new(Expr::Nested(Box::new(e.clone()))),
        value: Some(true),
        negated,
    }
}

fn xor(l: &Expr, r: &Expr) -> Expr {
    Expr::binary(
        Expr::binary(is_true(l, false), BinaryOperator::And, is_true(r, true)),
        BinaryOperator::Or,
        Expr::binary(is_true(r, false), BinaryOperator::And, is_true(l, true)),
    )
}

/// `P` covers the difference of the filters `l` and `r`.
fn verifies(l: &Expr, r: &Expr, p: &Expr, facts: &PredicateFacts) -> bool {
    let lp = Expr::binary(l.clone(), BinaryOperator::And, is_true(p, true));
    let rp = Expr::binary(r.clone(), BinaryOperator::And, is_true(p, true));
    filter_equivalent(&lp, &rp, facts).holds()
}

fn columns_of(e: &Expr) -> Vec<Expr> {
    let mut out: Vec<Expr> = Vec::new();
    crate::util::visit_shallow(e, &mut |x| {
        if matches!(x, Expr::CompoundIdentifier(_) | Expr::Identifier(_)) && !out.contains(x) {
            out.push(x.clone());
        }
    });
    out
}

/// A range of one column: `(lower, upper)` bounds with inclusiveness.
type Range = (Option<(Decimal, bool)>, Option<(Decimal, bool)>);

fn number(e: &Expr) -> Option<Decimal> {
    match e.unnested() {
        Expr::Literal(Literal::Int(t)) => t.parse::<i64>().ok().map(Decimal::from),
        Expr::Literal(Literal::Float(t)) | Expr::Literal(Literal::Numeric(t)) => t.parse().ok(),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => number(expr).map(|d| -d),
        _ => None,
    }
}

/// `e` as a range of one column (a conjunction of comparisons with constants).
fn as_range(e: &Expr) -> Option<(Expr, Range)> {
    let mut column: Option<Expr> = None;
    let mut lo: Option<(Decimal, bool)> = None;
    let mut hi: Option<(Decimal, bool)> = None;
    for c in split_conjuncts(e) {
        if let Expr::IsNull {
            expr,
            negated: true,
        } = &c
        {
            if column.get_or_insert((**expr).clone()) != &**expr {
                return None;
            }
            continue;
        }
        let Expr::BinaryOp { left, op, right } = &c else {
            return None;
        };
        let (col, op, v) = match (number(right), number(left)) {
            (Some(v), _) => ((**left).clone(), *op, v),
            (None, Some(v)) => (
                (**right).clone(),
                match op {
                    BinaryOperator::Lt => BinaryOperator::Gt,
                    BinaryOperator::LtEq => BinaryOperator::GtEq,
                    BinaryOperator::Gt => BinaryOperator::Lt,
                    BinaryOperator::GtEq => BinaryOperator::LtEq,
                    other => *other,
                },
                v,
            ),
            _ => return None,
        };
        if !matches!(
            col.unnested(),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_)
        ) {
            return None;
        }
        if column.get_or_insert(col.clone()) != &col {
            return None;
        }
        let tighter_lo = |cur: Option<(Decimal, bool)>, new: (Decimal, bool)| match cur {
            Some(c) if c.0 > new.0 || (c.0 == new.0 && !c.1) => Some(c),
            _ => Some(new),
        };
        let tighter_hi = |cur: Option<(Decimal, bool)>, new: (Decimal, bool)| match cur {
            Some(c) if c.0 < new.0 || (c.0 == new.0 && !c.1) => Some(c),
            _ => Some(new),
        };
        match op {
            BinaryOperator::Gt => lo = tighter_lo(lo, (v, false)),
            BinaryOperator::GtEq => lo = tighter_lo(lo, (v, true)),
            BinaryOperator::Lt => hi = tighter_hi(hi, (v, false)),
            BinaryOperator::LtEq => hi = tighter_hi(hi, (v, true)),
            BinaryOperator::Eq => {
                lo = tighter_lo(lo, (v, true));
                hi = tighter_hi(hi, (v, true));
            }
            _ => return None,
        }
    }
    Some((column?, (lo, hi)))
}

fn literal(d: Decimal) -> Expr {
    let text = d.normalize().to_string();
    let lit = if text.contains('.') {
        Literal::Float(text.trim_start_matches('-').to_string())
    } else {
        Literal::Int(text.trim_start_matches('-').to_string())
    };
    if d.is_sign_negative() && !d.is_zero() {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: Box::new(Expr::Literal(lit)),
        }
    } else {
        Expr::Literal(lit)
    }
}

fn range_expr(
    col: &Expr,
    lo: Option<(Decimal, bool)>,
    hi: Option<(Decimal, bool)>,
) -> Option<Expr> {
    let mut parts = Vec::new();
    if let Some((v, inc)) = lo {
        parts.push(Expr::binary(
            col.clone(),
            if inc {
                BinaryOperator::GtEq
            } else {
                BinaryOperator::Gt
            },
            literal(v),
        ));
    }
    if let Some((v, inc)) = hi {
        parts.push(Expr::binary(
            col.clone(),
            if inc {
                BinaryOperator::LtEq
            } else {
                BinaryOperator::Lt
            },
            literal(v),
        ));
    }
    if parts.is_empty() {
        parts.push(Expr::IsNull {
            expr: Box::new(col.clone()),
            negated: true,
        });
    }
    and_all(parts)
}

/// The smaller upper bound (an exclusive bound wins a tie).
fn min_hi(a: Option<(Decimal, bool)>, b: (Decimal, bool)) -> (Decimal, bool) {
    match a {
        None => b,
        Some(a) if a.0 < b.0 => a,
        Some(a) if a.0 > b.0 => b,
        Some(a) => (a.0, a.1 && b.1),
    }
}

/// The larger lower bound (an exclusive bound wins a tie).
fn max_lo(a: Option<(Decimal, bool)>, b: (Decimal, bool)) -> (Decimal, bool) {
    match a {
        None => b,
        Some(a) if a.0 > b.0 => a,
        Some(a) if a.0 < b.0 => b,
        Some(a) => (a.0, a.1 && b.1),
    }
}

/// `a \ b` for ranges: at most two pieces.
fn minus(a: &Range, b: &Range) -> Vec<Range> {
    let mut out = Vec::new();
    if let Some((blo, binc)) = b.0 {
        out.push((a.0, Some(min_hi(a.1, (blo, !binc)))));
    }
    if let Some((bhi, binc)) = b.1 {
        out.push((Some(max_lo(a.0, (bhi, !binc))), a.1));
    }
    out.into_iter()
        .filter(|(lo, hi)| match (lo, hi) {
            (Some(l), Some(h)) => l.0 < h.0 || (l.0 == h.0 && l.1 && h.1),
            _ => true,
        })
        .collect()
}

fn candidates(l: &Expr, r: &Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    let lc = split_conjuncts(l);
    let rc = split_conjuncts(r);
    let extra_l: Vec<Expr> = lc.iter().filter(|c| !rc.contains(c)).cloned().collect();
    let extra_r: Vec<Expr> = rc.iter().filter(|c| !lc.contains(c)).cloned().collect();
    for (extra, other) in [(&extra_l, &extra_r), (&extra_r, &extra_l)] {
        if other.is_empty() && !extra.is_empty() {
            let e = and_all(extra.clone()).expect("conjuncts");
            let not = Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: Box::new(e.clone()),
            };
            let negated = crate::canonical::canonicalize_expr(&not).unwrap_or(not);
            out.push(negated.clone());
            let mut with_nulls = vec![negated];
            for c in columns_of(&e) {
                with_nulls.push(Expr::IsNull {
                    expr: Box::new(c),
                    negated: false,
                });
            }
            if let Some(p) = or_all(with_nulls) {
                out.push(p);
            }
            out.push(is_true(&e, true));
        }
    }
    if let (Some((cl, rl)), Some((cr, rr))) = (as_range(l), as_range(r)) {
        if cl == cr {
            let pieces: Vec<Expr> = minus(&rl, &rr)
                .into_iter()
                .chain(minus(&rr, &rl))
                .filter_map(|(lo, hi)| range_expr(&cl, lo, hi))
                .collect();
            if let Some(p) = or_all(pieces) {
                out.insert(0, p);
            }
        }
    }
    out.push(xor(l, r));
    out
}

/// Columns qualified by canonical aliases, read back with table names.
fn readable(e: &Expr, sources: &[(String, Option<String>)]) -> Expr {
    let mut e = e.clone();
    walk_expr_mut(&mut e, true, &mut |x| {
        if let Expr::CompoundIdentifier(parts) = x {
            if let Some((_, table)) = sources.iter().find(|(a, _)| *a == parts[0].value) {
                if sources.len() == 1 {
                    let rest: Vec<Ident> = parts[1..].to_vec();
                    *x = if rest.len() == 1 {
                        Expr::Identifier(rest[0].clone())
                    } else {
                        Expr::CompoundIdentifier(rest)
                    };
                } else if let Some(t) = table {
                    let base = t.rsplit('.').next().unwrap_or(t).to_string();
                    let clash = sources
                        .iter()
                        .filter(|(_, o)| {
                            o.as_deref().map(|o| o.rsplit('.').next().unwrap_or(o))
                                == Some(base.as_str())
                        })
                        .count()
                        > 1;
                    if !clash {
                        parts[0] = Ident::new(base);
                    }
                }
            }
        }
    });
    e
}

fn filter_surface(l: &Query, r: &Query, opts: &SmtOptions) -> Option<DifferenceSurface> {
    let copts = crate::canonical::CanonOptions {
        schema: opts.schema,
        ignore_row_order: opts.ignore_row_order,
        compare_names: opts.compare_names,
        ..crate::canonical::CanonOptions::default()
    };
    let lc = crate::canonical::canonicalize_query(l, &copts).ok()?;
    let rc = crate::canonical::canonicalize_query(r, &copts).ok()?;
    let alignment = crate::smt::align(&lc, &rc, opts.schema)?;
    let differing: Vec<_> = alignment
        .pairs
        .iter()
        .filter(|(a, b)| a.expr != b.expr && !filter_equivalent(&a.expr, &b.expr, &a.facts).holds())
        .collect();
    let [(a, b)] = differing.as_slice() else {
        return None;
    };
    if a.kind != SlotKind::Where {
        return None;
    }
    let (le, re) = (&a.expr, &b.expr);
    for p in candidates(le, re) {
        if !verifies(le, re, &p, &a.facts) {
            continue;
        }
        let exact = implies(&p, &xor(le, re), &a.facts).holds();
        let shown = readable(&p, &a.sources);
        let tables: Vec<String> =
            crate::util::dedup(a.sources.iter().filter_map(|(_, t)| t.clone()));
        let predicate_sql = expr_to_sql(&shown);
        // A check of the current table says nothing about a snapshot or a sample.
        let check_sql = match (a.sources.as_slice(), tables.as_slice()) {
            ([_], [t]) if !reads_versions(l) && !reads_versions(r) => Some(format!(
                "SELECT COUNT(*) AS differing_rows FROM {} WHERE {predicate_sql}",
                quote_path(t)
            )),
            _ => None,
        };
        return Some(DifferenceSurface {
            description: format!(
                "the queries filter rows differently: {} against {}; they agree on rows where this predicate is not TRUE",
                expr_to_sql(&readable(le, &a.sources)),
                expr_to_sql(&readable(re, &a.sources))
            ),
            predicate_sql,
            kind: DifferenceKind::FilterDifference,
            verified: true,
            exact,
            tables,
            check_sql,
            witness: None,
        });
    }
    None
}

/// Every join of a query in a fixed order.
fn joins_mut(q: &mut Query, f: &mut dyn FnMut(&mut TableWithJoins, usize)) {
    fn set_expr(b: &mut SetExpr, f: &mut dyn FnMut(&mut TableWithJoins, usize)) {
        match b {
            SetExpr::Select(s) => {
                for t in &mut s.from {
                    for i in 0..t.joins.len() {
                        f(t, i);
                    }
                }
            }
            SetExpr::Query(q) => joins_mut(q, f),
            SetExpr::SetOperation { left, right, .. } => {
                set_expr(left, f);
                set_expr(right, f);
            }
            SetExpr::From(_) => {}
        }
    }
    set_expr(&mut q.body, f);
    let _ = crate::canonical::child_queries_mut(q, &mut |child| {
        joins_mut(child, f);
        Ok(())
    });
}

/// A flipped join: the preserved factors, the joined table and the ON condition.
type JoinInfo = (Vec<Option<(String, String)>>, (String, String), Expr);

/// Whether a query reads a table version or sample (`FOR SYSTEM_TIME AS OF`, `TABLESAMPLE`)
/// that a predicate or check naming the table would not read.
fn reads_versions(q: &Query) -> bool {
    struct Versions(bool);
    impl kumosql_sql::ast::Visitor for Versions {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table {
                system_time,
                sample,
                ..
            } = factor
            {
                self.0 |= system_time.is_some() || sample.is_some();
            }
        }
    }
    let mut v = Versions(false);
    kumosql_sql::ast::walk_query(q, &mut v);
    v.0
}

/// The table and range name of a plain table factor: one read by name alone, so a predicate
/// or check that names it reads the same rows.
fn factor_name(f: &TableFactor) -> Option<(String, String)> {
    match f {
        TableFactor::Table {
            name,
            alias,
            system_time: None,
            sample: None,
        } => Some((
            name.dotted(),
            alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.base_name()),
        )),
        _ => None,
    }
}

fn join_surface(l: &Query, r: &Query, opts: &SmtOptions) -> Option<DifferenceSurface> {
    for (outer, other) in [(l, r), (r, l)] {
        let mut count = 0;
        let mut probe = outer.clone();
        joins_mut(&mut probe, &mut |t, i| {
            if t.joins[i].kind == JoinKind::Left {
                count += 1;
            }
        });
        for k in 0..count {
            let mut flipped = outer.clone();
            let mut seen = 0;
            let mut info: Option<JoinInfo> = None;
            joins_mut(&mut flipped, &mut |t, i| {
                if t.joins[i].kind != JoinKind::Left {
                    return;
                }
                if seen == k {
                    t.joins[i].kind = JoinKind::Inner;
                    // Every preserved factor, `None` for one that is not a plain table.
                    let preserved: Vec<_> = std::iter::once(&t.relation)
                        .chain(t.joins[..i].iter().map(|j| &j.relation))
                        .map(factor_name)
                        .collect();
                    if let (Some(b), JoinConstraint::On(on)) =
                        (factor_name(&t.joins[i].relation), &t.joins[i].constraint)
                    {
                        info = Some((preserved, b, on.clone()));
                    }
                }
                seen += 1;
            });
            let Some((preserved, (b_table, b_alias), on)) = info else {
                continue;
            };
            if !static_proof(&flipped, other, opts.schema, opts).proven {
                continue;
            }
            let pred = format!(
                "NOT EXISTS (SELECT 1 FROM {} AS {} WHERE {})",
                quote_path(&b_table),
                crate::util::quote_ident(&b_alias),
                expr_to_sql(&on)
            );
            let tables: Vec<String> = preserved.iter().flatten().map(|(t, _)| t.clone()).collect();
            let check_sql = match preserved.as_slice() {
                [Some((t, a))] => Some(format!(
                    "SELECT COUNT(*) AS differing_rows FROM {} AS {} WHERE {pred}",
                    quote_path(t),
                    crate::util::quote_ident(a)
                )),
                _ => None,
            };
            return Some(DifferenceSurface {
                predicate_sql: pred,
                kind: DifferenceKind::UnmatchedJoinRows,
                description: format!(
                    "rows of {} with no matching row in {b_table}: the LEFT JOIN keeps them (with NULLs), the INNER JOIN drops them",
                    tables.join(", ")
                ),
                verified: true,
                exact: false,
                tables,
                check_sql,
                witness: None,
            });
        }
    }
    None
}

fn condition_surface(l: &Query, r: &Query, opts: &SmtOptions) -> Option<DifferenceSurface> {
    let full = SmtOptions {
        conditional: true,
        counterexamples: false,
        ..*opts
    };
    let result = prove_queries(l, r, &full);
    if result.conditions.is_empty() {
        return None;
    }
    let conditions: Vec<&Condition> = result.conditions.iter().collect();
    let predicate_sql = conditions
        .iter()
        .map(|c| format!("({})", c.violation_predicate()))
        .collect::<Vec<_>>()
        .join(" OR ");
    let kind = match conditions[0].kind {
        ConditionKind::NotNull => DifferenceKind::NullValues,
        ConditionKind::Unique => DifferenceKind::DuplicateKeys,
        ConditionKind::ForeignKey => DifferenceKind::MissingParentRows,
        ConditionKind::NotNan => DifferenceKind::NanValues,
    };
    let tables = crate::util::dedup(conditions.iter().map(|c| c.table.clone()));
    let check_sql = if conditions.len() == 1 {
        Some(conditions[0].check_sql.clone())
    } else {
        Some(format!(
            "SELECT SUM(violations) AS violations FROM ({}) AS checks",
            conditions
                .iter()
                .map(|c| c.check_sql.clone())
                .collect::<Vec<_>>()
                .join(" UNION ALL ")
        ))
    };
    Some(DifferenceSurface {
        predicate_sql,
        kind,
        description: format!(
            "the queries agree on every database where {}",
            conditions
                .iter()
                .map(|c| c.text.clone())
                .collect::<Vec<_>>()
                .join(" and ")
        ),
        verified: true,
        exact: false,
        tables,
        check_sql,
        witness: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(a: &str, b: &str) -> DifferenceSurface {
        find_difference_surface(a, b, &ProveOptions::default())
            .unwrap_or_else(|| panic!("no surface for\n{a}\n{b}"))
    }

    #[test]
    fn extra_not_null_filter() {
        let s = surface(
            "SELECT a FROM t WHERE b IS NOT NULL AND a > 1",
            "SELECT a FROM t WHERE a > 1",
        );
        assert_eq!(s.kind, DifferenceKind::FilterDifference);
        assert_eq!(s.predicate_sql, "b IS NULL");
        assert!(s.verified);
        assert!(s.check_sql.as_ref().unwrap().contains("WHERE b IS NULL"));
        assert!(s.describe().contains("except when: b IS NULL"));
    }

    #[test]
    fn shifted_threshold() {
        let s = surface(
            "SELECT a FROM t WHERE a > 5",
            "SELECT a FROM t WHERE a > 10",
        );
        assert_eq!(s.predicate_sql, "a > 5 AND a <= 10");
        assert!(s.verified && s.exact);
        assert!(s.witness.is_some());
    }

    #[test]
    fn inner_versus_left_join() {
        let s = surface(
            "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
            "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id",
        );
        assert_eq!(s.kind, DifferenceKind::UnmatchedJoinRows);
        assert!(
            s.predicate_sql
                .starts_with("NOT EXISTS (SELECT 1 FROM `customers` AS c WHERE"),
            "{}",
            s.predicate_sql
        );
        assert!(kumosql_sql::parse_query(s.check_sql.as_ref().unwrap()).is_ok());
    }

    #[test]
    fn surfaces_never_drop_a_table_version() {
        // The predicate would read the current customers, not the snapshot the join reads.
        let snapshot = "FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01'";
        assert!(find_difference_surface(
            &format!("SELECT o.id FROM orders o LEFT JOIN customers {snapshot} AS c ON o.customer_id = c.id"),
            &format!("SELECT o.id FROM orders o JOIN customers {snapshot} AS c ON o.customer_id = c.id"),
            &ProveOptions::default(),
        )
        .is_none());
        // A preserved snapshot keeps the predicate but not a check of the current table.
        let s = surface(
            &format!("SELECT o.id FROM orders {snapshot} AS o LEFT JOIN customers c ON o.customer_id = c.id"),
            &format!("SELECT o.id FROM orders {snapshot} AS o JOIN customers c ON o.customer_id = c.id"),
        );
        assert_eq!(s.kind, DifferenceKind::UnmatchedJoinRows);
        assert_eq!(s.check_sql, None);
        let s = surface(
            &format!("SELECT a FROM t {snapshot} WHERE a > 5"),
            &format!("SELECT a FROM t {snapshot} WHERE a > 10"),
        );
        assert_eq!(s.kind, DifferenceKind::FilterDifference);
        assert_eq!(s.check_sql, None);
    }

    #[test]
    fn null_values_by_condition() {
        let s = surface("SELECT COUNT(c) AS n FROM t", "SELECT COUNT(*) AS n FROM t");
        assert_eq!(s.kind, DifferenceKind::NullValues);
        assert_eq!(s.predicate_sql, "(t.c IS NULL)");
    }

    #[test]
    fn equivalent_pairs_have_no_surface() {
        assert!(find_difference_surface(
            "SELECT a FROM t WHERE a = 1 AND b = 2",
            "SELECT a FROM t WHERE b = 2 AND a = 1",
            &ProveOptions::default()
        )
        .is_none());
    }

    #[test]
    fn range_arithmetic() {
        let a: Range = (Some((Decimal::from(5), false)), None);
        let b: Range = (Some((Decimal::from(10), false)), None);
        assert_eq!(
            minus(&a, &b),
            vec![(
                Some((Decimal::from(5), false)),
                Some((Decimal::from(10), true))
            )]
        );
        assert!(minus(&b, &a).is_empty());
    }
}
