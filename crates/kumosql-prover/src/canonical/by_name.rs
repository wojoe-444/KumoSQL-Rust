//! `UNION`/`INTERSECT`/`EXCEPT` that match columns by name (`BY NAME`, `CORRESPONDING`, with the
//! `FULL`, `LEFT` and `INNER` modes), rewritten to the positional form.
//!
//! The rewrite projects every branch to the output columns in one order and fills a column that a
//! branch lacks with `NULL AS name`, exactly what the by-name operation does (a `NULL` in a set
//! operation matches another `NULL`, as in the padded form). Two spellings of the same
//! operation, and a by-name operation written out by hand, then compare as one.
//!
//! The rewrite applies only when it is exact:
//!
//! * every branch is a plain `SELECT` (or, on the left, a chain of positional set operations
//!   that an earlier step produced) with an explicit, named, case-insensitively unique column
//!   list: no `*`, no unnamed expression, no `SELECT AS STRUCT`;
//! * the names line up as the mode requires (plain `BY NAME` and `STRICT CORRESPONDING` need the
//!   same set of names, which BigQuery rejects otherwise; the output order is the left one;
//!   `INNER` and `CORRESPONDING` keep the names every branch has; `LEFT` the left names; `FULL`
//!   the names of all branches in order of first appearance; a `BY`/`ON` list fixes them);
//! * a column that is dropped (a branch column outside the output) is a column reference or a
//!   literal in a select without `DISTINCT` or `GROUP BY ALL`: dropping it cannot hide an error
//!   and does not change which rows a branch keeps or how they group;
//! * a select that groups or orders by ordinal keeps its projection order, so it is only
//!   padded at the end or left as written.
//!
//! Anything else stays a by-name operation, which no other rule rewrites, and the verdict names
//! the construct as unsupported syntax (see [`unexpanded_construct`]).

use super::*;

/// How one side maps to the output: for every output column, the source position or `None` to
/// pad with `NULL`.
type Layout = Vec<Option<usize>>;

/// The names of a plain select's columns, or `None` behind a star, an unnamed column, a repeated
/// name (case-insensitive) or `SELECT AS STRUCT`/`VALUE`.
fn select_names(s: &Select) -> Option<Vec<String>> {
    if s.select_as.is_some() || s.projection.is_empty() {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    for item in &s.projection {
        let SelectItem::Expr { .. } = item else {
            return None;
        };
        let name = item.output_name().filter(|n| !n.is_empty())?;
        if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            return None;
        }
        names.push(name);
    }
    Some(names)
}

/// The leaves of a left operand: one select, or a left-leaning chain of positional set
/// operations whose leaves are selects of one width. Returns the leaves' columns count and
/// whether it is a chain.
fn leaves(body: &SetExpr, out: &mut Vec<usize>) -> Option<()> {
    match body {
        SetExpr::Select(s) => {
            select_names(s)?;
            out.push(s.projection.len());
            Some(())
        }
        SetExpr::SetOperation {
            quantifier,
            mode: None,
            corresponding: None,
            left,
            right,
            ..
        } if *quantifier != SetQuantifier::None => {
            leaves(left, out)?;
            leaves(right, out)
        }
        _ => None,
    }
}

fn leftmost(body: &SetExpr) -> Option<&Select> {
    match body {
        SetExpr::Select(s) => Some(s),
        SetExpr::SetOperation { left, .. } => leftmost(left),
        _ => None,
    }
}

fn ci_position(names: &[String], name: &str) -> Option<usize> {
    names.iter().position(|n| n.eq_ignore_ascii_case(name))
}

/// The output names and each side's layout, or `None` when the operation is an error in
/// BigQuery or outside what is rewritten.
fn layout(
    mode: Option<SetOpMode>,
    corresponding: &Corresponding,
    left: &[String],
    right: &[String],
) -> Option<(Vec<String>, Layout, Layout)> {
    #[derive(PartialEq, Clone, Copy)]
    enum M {
        Strict,
        Inner,
        Left,
        Full,
    }
    let (m, by) = match corresponding {
        Corresponding::ByName(on) => (
            match mode {
                None => M::Strict,
                Some(SetOpMode::Inner) => M::Inner,
                Some(SetOpMode::Left) => M::Left,
                Some(SetOpMode::Full) => M::Full,
            },
            on,
        ),
        Corresponding::Corresponding { strict: true, by } => {
            if mode.is_some() {
                return None;
            }
            (M::Strict, by)
        }
        Corresponding::Corresponding { strict: false, by } => (
            match mode {
                None | Some(SetOpMode::Inner) => M::Inner,
                Some(SetOpMode::Left) => M::Left,
                Some(SetOpMode::Full) => M::Full,
            },
            by,
        ),
    };
    let by: Vec<String> = by.iter().map(|i| i.value.clone()).collect();
    for (i, n) in by.iter().enumerate() {
        if by[..i].iter().any(|p| p.eq_ignore_ascii_case(n)) {
            return None;
        }
    }
    let has = |side: &[String], n: &str| ci_position(side, n).is_some();
    let names: Vec<String> = if !by.is_empty() {
        match m {
            M::Strict => {
                let exact =
                    |side: &[String]| side.len() == by.len() && by.iter().all(|n| has(side, n));
                if !exact(left) || !exact(right) {
                    return None;
                }
            }
            M::Inner => {
                if !by.iter().all(|n| has(left, n) && has(right, n)) {
                    return None;
                }
            }
            M::Left => {
                if !by.iter().all(|n| has(left, n)) {
                    return None;
                }
            }
            M::Full => {
                if !by.iter().all(|n| has(left, n) || has(right, n)) {
                    return None;
                }
            }
        }
        by
    } else {
        match m {
            M::Strict => {
                if left.len() != right.len() || !left.iter().all(|n| has(right, n)) {
                    return None;
                }
                left.to_vec()
            }
            M::Inner => left.iter().filter(|n| has(right, n)).cloned().collect(),
            M::Left => left.to_vec(),
            M::Full => {
                let mut names = left.to_vec();
                for n in right {
                    if !has(&names, n) {
                        names.push(n.clone());
                    }
                }
                names
            }
        }
    };
    if names.is_empty() {
        return None;
    }
    let map = |side: &[String]| -> Layout { names.iter().map(|n| ci_position(side, n)).collect() };
    // a column a side lacks is padded only where the mode allows it
    let (l, r) = (map(left), map(right));
    if m == M::Strict && (l.iter().any(Option::is_none) || r.iter().any(Option::is_none)) {
        return None;
    }
    if m == M::Inner && (l.iter().any(Option::is_none) || r.iter().any(Option::is_none)) {
        return None;
    }
    if m == M::Left && l.iter().any(Option::is_none) {
        return None;
    }
    Some((names, l, r))
}

/// A select projected to `layout`, with `names` as the output names.
fn project(s: &Select, layout: &Layout, names: &[String], single: bool) -> Option<Select> {
    let used = layout.iter().flatten().count();
    let identity_prefix = layout
        .iter()
        .enumerate()
        .all(|(j, p)| p.is_none_or(|p| p == j));
    let dropped = used < s.projection.len();
    if dropped {
        // only a lone select, without DISTINCT, may lose columns, and only inert ones
        // a dropped column could be named by a clause that reads output aliases
        if !single
            || s.distinct
            || s.group_by.is_some()
            || s.having.is_some()
            || s.qualify.is_some()
        {
            return None;
        }
        for (i, item) in s.projection.iter().enumerate() {
            if layout.contains(&Some(i)) {
                continue;
            }
            let SelectItem::Expr { expr, .. } = item else {
                return None;
            };
            if crate::util::column_parts(expr.unnested()).is_none()
                && !matches!(expr.unnested(), Expr::Literal(_))
            {
                return None;
            }
        }
    }
    if (!identity_prefix || dropped) && positional_reference(s) {
        return None;
    }
    let mut out = s.clone();
    out.projection = layout
        .iter()
        .zip(names)
        .map(|(p, name)| match p {
            Some(i) => {
                let SelectItem::Expr { expr, .. } = &s.projection[*i] else {
                    unreachable!("select_names checked the items")
                };
                SelectItem::Expr {
                    expr: expr.clone(),
                    alias: Some(Ident::new(name)),
                }
            }
            None => SelectItem::Expr {
                expr: Expr::Literal(Literal::Null),
                alias: Some(Ident::new(name)),
            },
        })
        .collect();
    Some(out)
}

/// Whether a select refers to its own projection by position (`GROUP BY 1`).
fn positional_reference(s: &Select) -> bool {
    let ordinal = |e: &Expr| matches!(e.unnested(), Expr::Literal(Literal::Int(_)));
    match &s.group_by {
        Some(GroupBy::Items(items)) => items
            .iter()
            .any(|i| !matches!(i, GroupByItem::Expr(e) if !ordinal(e))),
        Some(GroupBy::All) | None => false,
    }
}

/// Map the leaves of a positional chain through `f`, in order.
fn map_leaves(body: &SetExpr, f: &mut dyn FnMut(&Select) -> Option<Select>) -> Option<SetExpr> {
    Some(match body {
        SetExpr::Select(s) => SetExpr::Select(Box::new(f(s)?)),
        SetExpr::SetOperation {
            op,
            quantifier,
            mode,
            corresponding,
            left,
            right,
        } => SetExpr::SetOperation {
            op: *op,
            quantifier: *quantifier,
            mode: *mode,
            corresponding: corresponding.clone(),
            left: Box::new(map_leaves(left, f)?),
            right: Box::new(map_leaves(right, f)?),
        },
        _ => return None,
    })
}

/// The positional operands of a by-name set operation, or `None` when the rewrite is not
/// exact (see the module documentation).
pub(super) fn positionalize(
    quantifier: SetQuantifier,
    mode: Option<SetOpMode>,
    corresponding: &Corresponding,
    left: &SetExpr,
    right: &SetExpr,
) -> Option<(SetExpr, SetExpr)> {
    if quantifier == SetQuantifier::None {
        return None;
    }
    let mut widths = Vec::new();
    leaves(left, &mut widths)?;
    let SetExpr::Select(right_select) = right else {
        return None;
    };
    let left_names = select_names(leftmost(left)?)?;
    // every leaf of a chain is read through the left names, by position
    if widths.iter().any(|w| *w != left_names.len()) {
        return None;
    }
    let right_names = select_names(right_select)?;
    let (names, left_layout, right_layout) =
        layout(mode, corresponding, &left_names, &right_names)?;
    let single = matches!(left, SetExpr::Select(_));
    let new_left = map_leaves(left, &mut |s| project(s, &left_layout, &names, single))?;
    let new_right = project(right_select, &right_layout, &names, true)?;
    Some((new_left, SetExpr::Select(Box::new(new_right))))
}

/// The text of a by-name operator, for a verdict reason (`FULL UNION ALL BY NAME`).
fn operator_text(
    op: SetOperator,
    quantifier: SetQuantifier,
    mode: Option<SetOpMode>,
    corresponding: &Corresponding,
) -> String {
    let mut text = String::new();
    match mode {
        Some(SetOpMode::Full) => text.push_str("FULL "),
        Some(SetOpMode::Left) => text.push_str("LEFT "),
        Some(SetOpMode::Inner) => text.push_str("INNER "),
        None => {}
    }
    text.push_str(match op {
        SetOperator::Union => "UNION",
        SetOperator::Intersect => "INTERSECT",
        SetOperator::Except => "EXCEPT",
    });
    text.push_str(match quantifier {
        SetQuantifier::All => " ALL",
        SetQuantifier::Distinct => " DISTINCT",
        SetQuantifier::None => "",
    });
    text.push_str(match corresponding {
        Corresponding::ByName(_) => " BY NAME",
        Corresponding::Corresponding { strict: true, .. } => " STRICT CORRESPONDING",
        Corresponding::Corresponding { .. } => " CORRESPONDING",
    });
    text
}

/// Lower every by-name operation of a body bottom-up, as the canonicalizer does, or name the
/// first one that cannot be lowered.
fn lower(body: &SetExpr) -> Result<SetExpr, String> {
    match body {
        SetExpr::SetOperation {
            op,
            quantifier,
            mode,
            corresponding,
            left,
            right,
        } => {
            let (left, right) = (lower(left)?, lower(right)?);
            match corresponding {
                None => Ok(SetExpr::SetOperation {
                    op: *op,
                    quantifier: *quantifier,
                    mode: *mode,
                    corresponding: None,
                    left: Box::new(left),
                    right: Box::new(right),
                }),
                Some(c) => match positionalize(*quantifier, *mode, c, &left, &right) {
                    Some((left, right)) => Ok(SetExpr::SetOperation {
                        op: *op,
                        quantifier: *quantifier,
                        mode: None,
                        corresponding: None,
                        left: Box::new(left),
                        right: Box::new(right),
                    }),
                    None => Err(operator_text(*op, *quantifier, *mode, c)),
                },
            }
        }
        other => Ok(other.clone()),
    }
}

/// The first by-name or `CORRESPONDING` set operation of a query (in a CTE, a derived table or
/// the body) that cannot be rewritten to the positional form, written for a verdict reason.
/// `None` when the query has none, or when every one of them is rewritten.
pub(crate) fn unexpanded_construct(q: &Query) -> Option<String> {
    struct Finder(Option<String>);
    impl Visitor for Finder {
        fn visit_query(&mut self, q: &Query) {
            if self.0.is_none() {
                if let Err(text) = lower(&q.body) {
                    self.0 = Some(text);
                }
            }
        }
    }
    let mut finder = Finder(None);
    walk_query(q, &mut finder);
    finder.0
}
