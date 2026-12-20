//! Single-source-of-truth AST traversal, mutation, and predicate-shape primitives.
//!
//! These helpers live alongside the pinned walkers in [`crate::ast`] so callers across the
//! workspace can traverse and transform expressions, queries, and table references without
//! cloning ASTs, re-implementing 30-arm `Expr` matches, or missing newer clauses such as
//! `ORDER BY ... COLLATE`, window frame bounds, `LIMIT`, `WINDOW`, or pipe operators.

use std::ops::ControlFlow;

use crate::ast::{
    BinaryOperator, Expr, FrameBound, Function, FunctionArg, GroupBy, GroupByItem, InsertSource,
    JoinConstraint, LikePatterns, Literal, OrderByExpr, PipeOperator, Query, Select, SelectItem,
    SetExpr, Statement, TableFactor, TableWithJoins, UnaryOperator, WindowSpec, WindowType,
};

/// Action returned by a top-down mutable visitor ([`visit_expr_mut_top_down`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopDown<B = ()> {
    /// Continue descending into the node's children.
    Descend,
    /// Skip this node's children, but keep visiting siblings.
    Skip,
    /// Stop the entire traversal immediately and return `B`.
    Break(B),
}

fn visit_order_by_cf<B>(
    order: &OrderByExpr,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f(&order.expr)?;
    if let Some(collate) = &order.collate {
        f(collate)?;
    }
    ControlFlow::Continue(())
}

fn visit_order_by_mut_cf<B>(
    order: &mut OrderByExpr,
    f: &mut impl FnMut(&mut Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f(&mut order.expr)?;
    if let Some(collate) = &mut order.collate {
        f(collate)?;
    }
    ControlFlow::Continue(())
}

fn visit_frame_bound_cf<B>(
    bound: &FrameBound,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match bound {
        FrameBound::Preceding(e) | FrameBound::Following(e) => f(e),
        FrameBound::UnboundedPreceding
        | FrameBound::CurrentRow
        | FrameBound::UnboundedFollowing => ControlFlow::Continue(()),
    }
}

fn visit_frame_bound_mut_cf<B>(
    bound: &mut FrameBound,
    f: &mut impl FnMut(&mut Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match bound {
        FrameBound::Preceding(e) | FrameBound::Following(e) => f(e),
        FrameBound::UnboundedPreceding
        | FrameBound::CurrentRow
        | FrameBound::UnboundedFollowing => ControlFlow::Continue(()),
    }
}

fn visit_window_spec_exprs_cf<B>(
    spec: &WindowSpec,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for e in &spec.partition_by {
        f(e)?;
    }
    for o in &spec.order_by {
        visit_order_by_cf(o, f)?;
    }
    if let Some(frame) = &spec.frame {
        visit_frame_bound_cf(&frame.start, f)?;
        if let Some(end) = &frame.end {
            visit_frame_bound_cf(end, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_window_spec_exprs_mut_cf<B>(
    spec: &mut WindowSpec,
    f: &mut impl FnMut(&mut Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for e in &mut spec.partition_by {
        f(e)?;
    }
    for o in &mut spec.order_by {
        visit_order_by_mut_cf(o, f)?;
    }
    if let Some(frame) = &mut spec.frame {
        visit_frame_bound_mut_cf(&mut frame.start, f)?;
        if let Some(end) = &mut frame.end {
            visit_frame_bound_mut_cf(end, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_function_exprs_cf<B>(
    func: &Function,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for arg in &func.args {
        if let FunctionArg::Expr(e) = arg {
            f(e)?;
        }
    }
    if let Some(h) = &func.having {
        f(&h.expr)?;
    }
    for o in &func.order_by {
        visit_order_by_cf(o, f)?;
    }
    if let Some(l) = &func.limit {
        f(l)?;
    }
    if let Some(WindowType::Spec(spec)) = &func.over {
        visit_window_spec_exprs_cf(spec, f)?;
    }
    ControlFlow::Continue(())
}

fn visit_function_exprs_mut_cf<B>(
    func: &mut Function,
    f: &mut impl FnMut(&mut Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for arg in &mut func.args {
        if let FunctionArg::Expr(e) = arg {
            f(e)?;
        }
    }
    if let Some(h) = &mut func.having {
        f(&mut h.expr)?;
    }
    for o in &mut func.order_by {
        visit_order_by_mut_cf(o, f)?;
    }
    if let Some(l) = &mut func.limit {
        f(l)?;
    }
    if let Some(WindowType::Spec(spec)) = &mut func.over {
        visit_window_spec_exprs_mut_cf(spec, f)?;
    }
    ControlFlow::Continue(())
}

impl Expr {
    /// Visit every direct child expression at the same query level (never entering subqueries),
    /// including `ORDER BY ... COLLATE` and `WindowFrame` bounds, with early exit via
    /// [`ControlFlow`].
    pub fn visit_children_cf<B>(
        &self,
        f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match self {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Parameter(_)
            | Expr::Default
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => ControlFlow::Continue(()),
            Expr::Literal(Literal::Interval(i)) => f(&i.value),
            Expr::Literal(_) => ControlFlow::Continue(()),
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. }
            | Expr::InSubquery { expr, .. } => f(expr),
            Expr::NamedArg { value, .. } => f(value),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                f(left)?;
                f(right)
            }
            Expr::InList { expr, list, .. } => {
                f(expr)?;
                for item in list {
                    f(item)?;
                }
                ControlFlow::Continue(())
            }
            Expr::InUnnest { expr, array, .. } => {
                f(expr)?;
                f(array)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                f(expr)?;
                f(low)?;
                f(high)
            }
            Expr::Like { expr, pattern, .. } => {
                f(expr)?;
                f(pattern)
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                f(expr)?;
                match patterns {
                    LikePatterns::List(list) => {
                        for item in list {
                            f(item)?;
                        }
                        ControlFlow::Continue(())
                    }
                    LikePatterns::Unnest(e) => f(e),
                    LikePatterns::Subquery(_) => ControlFlow::Continue(()),
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(e) = operand {
                    f(e)?;
                }
                for b in branches {
                    f(&b.condition)?;
                    f(&b.result)?;
                }
                if let Some(e) = else_result {
                    f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                f(expr)?;
                if let Some(e) = format {
                    f(e)?;
                }
                if let Some(e) = time_zone {
                    f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                f(part)?;
                f(expr)?;
                if let Some(e) = time_zone {
                    f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Struct { fields, .. } => {
                for field in fields {
                    f(&field.expr)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => {
                for item in items {
                    f(item)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Subscript { expr, index, .. } => {
                f(expr)?;
                f(index)
            }
            Expr::Function(func) => visit_function_exprs_cf(func, f),
            Expr::ScalarWith { bindings, body } => {
                for (_, e) in bindings {
                    f(e)?;
                }
                f(body)
            }
            Expr::Lambda { body, .. } => f(body),
        }
    }

    /// Mutable counterpart to [`Expr::visit_children_cf`]: visits every direct child expression
    /// at the same query level (including `ORDER BY ... COLLATE` and `WindowFrame` bounds) with
    /// early exit via [`ControlFlow`].
    pub fn visit_children_mut_cf<B>(
        &mut self,
        f: &mut impl FnMut(&mut Expr) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match self {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Parameter(_)
            | Expr::Default
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => ControlFlow::Continue(()),
            Expr::Literal(Literal::Interval(i)) => f(&mut i.value),
            Expr::Literal(_) => ControlFlow::Continue(()),
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. }
            | Expr::InSubquery { expr, .. } => f(expr),
            Expr::NamedArg { value, .. } => f(value),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                f(left)?;
                f(right)
            }
            Expr::InList { expr, list, .. } => {
                f(expr)?;
                for item in list {
                    f(item)?;
                }
                ControlFlow::Continue(())
            }
            Expr::InUnnest { expr, array, .. } => {
                f(expr)?;
                f(array)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                f(expr)?;
                f(low)?;
                f(high)
            }
            Expr::Like { expr, pattern, .. } => {
                f(expr)?;
                f(pattern)
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                f(expr)?;
                match patterns {
                    LikePatterns::List(list) => {
                        for item in list {
                            f(item)?;
                        }
                        ControlFlow::Continue(())
                    }
                    LikePatterns::Unnest(e) => f(e),
                    LikePatterns::Subquery(_) => ControlFlow::Continue(()),
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(e) = operand {
                    f(e)?;
                }
                for b in branches {
                    f(&mut b.condition)?;
                    f(&mut b.result)?;
                }
                if let Some(e) = else_result {
                    f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                f(expr)?;
                if let Some(e) = format {
                    f(e)?;
                }
                if let Some(e) = time_zone {
                    f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                f(part)?;
                f(expr)?;
                if let Some(e) = time_zone {
                    f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Struct { fields, .. } => {
                for field in fields {
                    f(&mut field.expr)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => {
                for item in items {
                    f(item)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Subscript { expr, index, .. } => {
                f(expr)?;
                f(index)
            }
            Expr::Function(func) => visit_function_exprs_mut_cf(func, f),
            Expr::ScalarWith { bindings, body } => {
                for (_, e) in bindings {
                    f(e)?;
                }
                f(body)
            }
            Expr::Lambda { body, .. } => f(body),
        }
    }

    /// Collect mutable references to every direct same-query-level child expression
    /// (including `ORDER BY ... COLLATE` and `WindowFrame` bounds).
    pub fn children_mut(&mut self) -> Vec<&mut Expr> {
        let mut out: Vec<&mut Expr> = Vec::new();
        match self {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Parameter(_)
            | Expr::Default
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => {}
            Expr::Literal(Literal::Interval(i)) => out.push(&mut i.value),
            Expr::Literal(_) => {}
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. }
            | Expr::InSubquery { expr, .. } => out.push(expr),
            Expr::NamedArg { value, .. } => out.push(value),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                out.push(left);
                out.push(right);
            }
            Expr::InList { expr, list, .. } => {
                out.push(expr);
                out.extend(list.iter_mut());
            }
            Expr::InUnnest { expr, array, .. } => {
                out.push(expr);
                out.push(array);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                out.push(expr);
                out.push(low);
                out.push(high);
            }
            Expr::Like { expr, pattern, .. } => {
                out.push(expr);
                out.push(pattern);
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                out.push(expr);
                match patterns {
                    LikePatterns::List(list) => out.extend(list.iter_mut()),
                    LikePatterns::Unnest(e) => out.push(e),
                    LikePatterns::Subquery(_) => {}
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(e) = operand {
                    out.push(e);
                }
                for b in branches {
                    out.push(&mut b.condition);
                    out.push(&mut b.result);
                }
                if let Some(e) = else_result {
                    out.push(e);
                }
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                out.push(expr);
                out.extend(format.iter_mut().map(|b| &mut **b));
                out.extend(time_zone.iter_mut().map(|b| &mut **b));
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                out.push(part);
                out.push(expr);
                out.extend(time_zone.iter_mut().map(|b| &mut **b));
            }
            Expr::Struct { fields, .. } => out.extend(fields.iter_mut().map(|f| &mut f.expr)),
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => out.extend(items.iter_mut()),
            Expr::Subscript { expr, index, .. } => {
                out.push(expr);
                out.push(index);
            }
            Expr::Function(func) => {
                for arg in &mut func.args {
                    if let FunctionArg::Expr(e) = arg {
                        out.push(e);
                    }
                }
                if let Some(h) = &mut func.having {
                    out.push(&mut h.expr);
                }
                for o in &mut func.order_by {
                    out.push(&mut o.expr);
                    if let Some(c) = &mut o.collate {
                        out.push(c);
                    }
                }
                if let Some(l) = &mut func.limit {
                    out.push(l);
                }
                if let Some(WindowType::Spec(spec)) = &mut func.over {
                    out.extend(spec.partition_by.iter_mut());
                    for o in &mut spec.order_by {
                        out.push(&mut o.expr);
                        if let Some(c) = &mut o.collate {
                            out.push(c);
                        }
                    }
                    if let Some(frame) = &mut spec.frame {
                        match &mut frame.start {
                            FrameBound::Preceding(e) | FrameBound::Following(e) => out.push(e),
                            _ => {}
                        }
                        if let Some(FrameBound::Preceding(e) | FrameBound::Following(e)) =
                            &mut frame.end
                        {
                            out.push(e);
                        }
                    }
                }
            }
            Expr::ScalarWith { bindings, body } => {
                out.extend(bindings.iter_mut().map(|(_, e)| e));
                out.push(body);
            }
            Expr::Lambda { body, .. } => out.push(body),
        }
        out
    }

    /// Split a conjunction (`a AND b AND c`, unwrapping parentheses) into its top-level conjuncts.
    pub fn split_conjuncts(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        fn go<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
            match e.unnested() {
                Expr::BinaryOp {
                    left,
                    op: BinaryOperator::And,
                    right,
                } => {
                    go(left, out);
                    go(right, out);
                }
                other => out.push(other),
            }
        }
        go(self, &mut out);
        out
    }

    /// Split a disjunction (`a OR b OR c`, unwrapping parentheses) into its top-level disjuncts.
    pub fn split_disjuncts(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        fn go<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
            match e.unnested() {
                Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Or,
                    right,
                } => {
                    go(left, out);
                    go(right, out);
                }
                other => out.push(other),
            }
        }
        go(self, &mut out);
        out
    }

    /// Combine expressions with left-associative `AND`; returns `None` when empty.
    pub fn and_all(exprs: impl IntoIterator<Item = Expr>) -> Option<Expr> {
        exprs
            .into_iter()
            .reduce(|acc, e| Expr::binary(acc, BinaryOperator::And, e))
    }

    /// Combine expressions with left-associative `OR`; returns `None` when empty.
    pub fn or_all(exprs: impl IntoIterator<Item = Expr>) -> Option<Expr> {
        exprs
            .into_iter()
            .reduce(|acc, e| Expr::binary(acc, BinaryOperator::Or, e))
    }

    /// Whether `self` is a literal guaranteed not to evaluate to `NULL` (including unary `+`/`-`
    /// over a non-null literal and `INTERVAL` over a non-null literal).
    pub fn is_non_null_literal(&self) -> bool {
        match self.unnested() {
            Expr::Literal(Literal::Null) => false,
            Expr::Literal(Literal::Interval(i)) => i.value.is_non_null_literal(),
            Expr::Literal(_) => true,
            Expr::UnaryOp {
                op: UnaryOperator::Minus | UnaryOperator::Plus,
                expr,
            } => expr.is_non_null_literal(),
            _ => false,
        }
    }
}

/// Pre-order read-only expression traversal with short-circuiting [`ControlFlow`].
///
/// When `descend_subqueries` is `false`, subqueries (`(SELECT ...)`, `EXISTS`, `IN (SELECT ...)`,
/// `ARRAY(SELECT ...)`, `LIKE ANY (SELECT ...)`) are visited as nodes without entering their
/// inner [`Query`].
pub fn walk_expr_cf<B>(
    expr: &Expr,
    descend_subqueries: bool,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f(expr)?;
    expr.visit_children_cf(&mut |child| walk_expr_cf(child, descend_subqueries, f))?;
    if descend_subqueries {
        match expr {
            Expr::Subquery(q)
            | Expr::Exists(q)
            | Expr::ArraySubquery(q)
            | Expr::InSubquery { subquery: q, .. } => visit_query_exprs_cf(q, f)?,
            Expr::LikeQuantified {
                patterns: LikePatterns::Subquery(q),
                ..
            } => visit_query_exprs_cf(q, f)?,
            _ => {}
        }
    }
    ControlFlow::Continue(())
}

/// Read-only predicate helper: returns `true` if any expression in `expr` satisfies `pred`,
/// stopping on the first match.
pub fn expr_any(
    expr: &Expr,
    descend_subqueries: bool,
    mut pred: impl FnMut(&Expr) -> bool,
) -> bool {
    walk_expr_cf(expr, descend_subqueries, &mut |e| {
        if pred(e) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// Top-down mutable expression traversal with explicit [`TopDown::Descend`], [`TopDown::Skip`],
/// and [`TopDown::Break`] control.
///
/// Eliminates the need for sentinel placeholders when rewriting expressions outside aggregates,
/// subqueries, or lambdas.
pub fn visit_expr_mut_top_down<B>(
    expr: &mut Expr,
    descend_subqueries: bool,
    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
) -> ControlFlow<B> {
    match f(expr) {
        TopDown::Descend => {}
        TopDown::Skip => return ControlFlow::Continue(()),
        TopDown::Break(b) => return ControlFlow::Break(b),
    }
    expr.visit_children_mut_cf(&mut |child| visit_expr_mut_top_down(child, descend_subqueries, f))?;
    if descend_subqueries {
        match expr {
            Expr::Subquery(q)
            | Expr::Exists(q)
            | Expr::ArraySubquery(q)
            | Expr::InSubquery { subquery: q, .. } => visit_query_exprs_mut_top_down(q, f)?,
            Expr::LikeQuantified {
                patterns: LikePatterns::Subquery(q),
                ..
            } => visit_query_exprs_mut_top_down(q, f)?,
            _ => {}
        }
    }
    ControlFlow::Continue(())
}

// ------------------------------------------------------------------------- query / statement access

impl Statement {
    /// The top-level [`Query`] carried by this statement, if it is query-producing
    /// (`SELECT`/query, `CREATE TABLE AS`, `CREATE VIEW`, `CREATE TABLE FUNCTION`,
    /// `INSERT ... SELECT`, or `EXPORT DATA`).
    pub fn query_ref(&self) -> Option<&Query> {
        match self {
            Statement::Query(q) => Some(q),
            Statement::CreateTable(c) => c.query.as_deref(),
            Statement::CreateView(c) => Some(&c.query),
            Statement::CreateTableFunction(c) => Some(&c.query),
            Statement::Insert(i) => match &i.source {
                InsertSource::Query(q) => Some(q),
                InsertSource::Values(_) => None,
            },
            Statement::ExportData(e) => Some(&e.query),
            _ => None,
        }
    }

    /// Mutable counterpart to [`Statement::query_ref`].
    pub fn query_mut(&mut self) -> Option<&mut Query> {
        match self {
            Statement::Query(q) => Some(q),
            Statement::CreateTable(c) => c.query.as_deref_mut(),
            Statement::CreateView(c) => Some(&mut c.query),
            Statement::CreateTableFunction(c) => Some(&mut c.query),
            Statement::Insert(i) => match &mut i.source {
                InsertSource::Query(q) => Some(q),
                InsertSource::Values(_) => None,
            },
            Statement::ExportData(e) => Some(&mut e.query),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------------- read-only & mutable query walks

fn visit_group_item_exprs_cf<B>(
    item: &GroupByItem,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match item {
        GroupByItem::Expr(e) => walk_expr_cf(e, true, f),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            for e in es {
                walk_expr_cf(e, true, f)?;
            }
            ControlFlow::Continue(())
        }
        GroupByItem::GroupingSets(items) => {
            for i in items {
                visit_group_item_exprs_cf(i, f)?;
            }
            ControlFlow::Continue(())
        }
        GroupByItem::Empty => ControlFlow::Continue(()),
    }
}

fn visit_select_items_exprs_cf<B>(
    items: &[SelectItem],
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for item in items {
        match item {
            SelectItem::Expr { expr, .. } => walk_expr_cf(expr, true, f)?,
            SelectItem::Wildcard(o) => {
                for r in &o.replace {
                    walk_expr_cf(&r.expr, true, f)?;
                }
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                walk_expr_cf(qualifier, true, f)?;
                for r in &options.replace {
                    walk_expr_cf(&r.expr, true, f)?;
                }
            }
        }
    }
    ControlFlow::Continue(())
}

fn visit_factor_exprs_cf<B>(
    factor: &TableFactor,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                walk_expr_cf(e, true, f)?;
            }
            if let Some(s) = sample {
                walk_expr_cf(&s.size, true, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            visit_query_exprs_cf(subquery, f)?;
            if let Some(s) = sample {
                walk_expr_cf(&s.size, true, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Unnest { array, .. } => walk_expr_cf(array, true, f),
        TableFactor::TableFunction { function, .. } => {
            visit_function_exprs_cf(function, &mut |e| walk_expr_cf(e, true, f))
        }
        TableFactor::NestedJoin { table, .. } => visit_twj_exprs_cf(table, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            visit_factor_exprs_cf(table, f)?;
            for a in aggregates.iter().chain(values.iter()) {
                walk_expr_cf(&a.expr, true, f)?;
            }
            walk_expr_cf(value_column, true, f)
        }
        TableFactor::Unpivot { table, columns, .. } => {
            visit_factor_exprs_cf(table, f)?;
            for col in columns {
                if let Some(alias) = &col.alias {
                    walk_expr_cf(alias, true, f)?;
                }
            }
            ControlFlow::Continue(())
        }
        TableFactor::MatchRecognize { table, spec, .. } => {
            visit_factor_exprs_cf(table, f)?;
            for e in spec.exprs() {
                walk_expr_cf(e, true, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Align { table, spec, .. } => {
            visit_factor_exprs_cf(table, f)?;
            for e in spec.exprs() {
                walk_expr_cf(e, true, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_twj_exprs_cf<B>(
    twj: &TableWithJoins,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_factor_exprs_cf(&twj.relation, f)?;
    for join in &twj.joins {
        visit_factor_exprs_cf(&join.relation, f)?;
        if let JoinConstraint::On(e) = &join.constraint {
            walk_expr_cf(e, true, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_set_expr_exprs_cf<B>(
    body: &SetExpr,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match body {
        SetExpr::Select(s) => {
            visit_select_items_exprs_cf(&s.projection, f)?;
            for t in &s.from {
                visit_twj_exprs_cf(t, f)?;
            }
            for e in s
                .where_clause
                .iter()
                .chain(s.having.iter())
                .chain(s.qualify.iter())
            {
                walk_expr_cf(e, true, f)?;
            }
            if let Some(GroupBy::Items(items)) = &s.group_by {
                for item in items {
                    visit_group_item_exprs_cf(item, f)?;
                }
            }
            for w in &s.window {
                visit_window_spec_exprs_cf(&w.spec, &mut |e| walk_expr_cf(e, true, f))?;
            }
            ControlFlow::Continue(())
        }
        SetExpr::Query(q) => visit_query_exprs_cf(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr_exprs_cf(left, f)?;
            visit_set_expr_exprs_cf(right, f)
        }
        SetExpr::From(from) => {
            for t in from {
                visit_twj_exprs_cf(t, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

/// Visit every expression inside `query` (including CTEs, subqueries, `LIMIT`, `WINDOW`,
/// `ORDER BY ... COLLATE`, `Unpivot` alias expressions, and all pipe operators), with early exit.
pub fn visit_query_exprs_cf<B>(
    query: &Query,
    f: &mut impl FnMut(&Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if let Some(with) = &query.with {
        for cte in &with.ctes {
            visit_query_exprs_cf(&cte.query, f)?;
        }
    }
    visit_set_expr_exprs_cf(&query.body, f)?;
    for o in &query.order_by {
        visit_order_by_cf(o, &mut |e| walk_expr_cf(e, true, f))?;
    }
    if let Some(limit) = &query.limit {
        walk_expr_cf(&limit.count, true, f)?;
        if let Some(offset) = &limit.offset {
            walk_expr_cf(offset, true, f)?;
        }
    }
    for pipe in &query.pipes {
        match pipe {
            PipeOperator::Where(e) => walk_expr_cf(e, true, f)?,
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => visit_select_items_exprs_cf(items, f)?,
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    walk_expr_cf(&a.value, true, f)?;
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter().chain(group_by.iter()) {
                    walk_expr_cf(&item.expr, true, f)?;
                }
            }
            PipeOperator::Join(join) => {
                visit_factor_exprs_cf(&join.relation, f)?;
                if let JoinConstraint::On(e) = &join.constraint {
                    walk_expr_cf(e, true, f)?;
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    visit_order_by_cf(o, &mut |e| walk_expr_cf(e, true, f))?;
                }
            }
            PipeOperator::Limit(limit) => {
                walk_expr_cf(&limit.count, true, f)?;
                if let Some(offset) = &limit.offset {
                    walk_expr_cf(offset, true, f)?;
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    visit_query_exprs_cf(q, f)?;
                }
            }
            PipeOperator::Call { function, .. } => {
                visit_function_exprs_cf(function, &mut |e| walk_expr_cf(e, true, f))?;
            }
            PipeOperator::TableSample(sample) => walk_expr_cf(&sample.size, true, f)?,
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                ..
            } => {
                for a in aggregates.iter().chain(values.iter()) {
                    walk_expr_cf(&a.expr, true, f)?;
                }
                walk_expr_cf(value_column, true, f)?;
            }
            PipeOperator::Unpivot { columns, .. } => {
                for col in columns {
                    if let Some(alias) = &col.alias {
                        walk_expr_cf(alias, true, f)?;
                    }
                }
            }
            PipeOperator::Assert { condition, payload } => {
                walk_expr_cf(condition, true, f)?;
                for e in payload {
                    walk_expr_cf(e, true, f)?;
                }
            }
            PipeOperator::MatchRecognize { spec, .. } => {
                for e in spec.exprs() {
                    walk_expr_cf(e, true, f)?;
                }
            }
            PipeOperator::Align { spec, .. } => {
                for e in spec.exprs() {
                    walk_expr_cf(e, true, f)?;
                }
            }
            PipeOperator::Drop(_)
            | PipeOperator::Rename(_)
            | PipeOperator::As(_)
            | PipeOperator::Distinct => {}
        }
    }
    ControlFlow::Continue(())
}

fn visit_query_exprs_mut_top_down<B>(
    query: &mut Query,
    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
) -> ControlFlow<B> {
    if let Some(with) = &mut query.with {
        for cte in &mut with.ctes {
            visit_query_exprs_mut_top_down(&mut cte.query, f)?;
        }
    }
    visit_set_expr_mut_top_down(&mut query.body, f)?;
    for o in &mut query.order_by {
        visit_order_by_mut_cf(o, &mut |e| visit_expr_mut_top_down(e, true, f))?;
    }
    if let Some(limit) = &mut query.limit {
        visit_expr_mut_top_down(&mut limit.count, true, f)?;
        if let Some(offset) = &mut limit.offset {
            visit_expr_mut_top_down(offset, true, f)?;
        }
    }
    for pipe in &mut query.pipes {
        match pipe {
            PipeOperator::Where(e) => visit_expr_mut_top_down(e, true, f)?,
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    match item {
                        SelectItem::Expr { expr, .. } => visit_expr_mut_top_down(expr, true, f)?,
                        SelectItem::Wildcard(o) => {
                            for r in &mut o.replace {
                                visit_expr_mut_top_down(&mut r.expr, true, f)?;
                            }
                        }
                        SelectItem::QualifiedWildcard { qualifier, options } => {
                            visit_expr_mut_top_down(qualifier, true, f)?;
                            for r in &mut options.replace {
                                visit_expr_mut_top_down(&mut r.expr, true, f)?;
                            }
                        }
                    }
                }
            }
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    visit_expr_mut_top_down(&mut a.value, true, f)?;
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter_mut().chain(group_by.iter_mut()) {
                    visit_expr_mut_top_down(&mut item.expr, true, f)?;
                }
            }
            PipeOperator::Join(join) => {
                visit_factor_mut_top_down(&mut join.relation, f)?;
                if let JoinConstraint::On(e) = &mut join.constraint {
                    visit_expr_mut_top_down(e, true, f)?;
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    visit_order_by_mut_cf(o, &mut |e| visit_expr_mut_top_down(e, true, f))?;
                }
            }
            PipeOperator::Limit(limit) => {
                visit_expr_mut_top_down(&mut limit.count, true, f)?;
                if let Some(offset) = &mut limit.offset {
                    visit_expr_mut_top_down(offset, true, f)?;
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    visit_query_exprs_mut_top_down(q, f)?;
                }
            }
            PipeOperator::Call { function, .. } => {
                visit_function_exprs_mut_cf(function, &mut |e| {
                    visit_expr_mut_top_down(e, true, f)
                })?;
            }
            PipeOperator::TableSample(sample) => {
                visit_expr_mut_top_down(&mut sample.size, true, f)?;
            }
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                ..
            } => {
                for a in aggregates.iter_mut().chain(values.iter_mut()) {
                    visit_expr_mut_top_down(&mut a.expr, true, f)?;
                }
                visit_expr_mut_top_down(value_column, true, f)?;
            }
            PipeOperator::Unpivot { columns, .. } => {
                for col in columns {
                    if let Some(alias) = &mut col.alias {
                        visit_expr_mut_top_down(alias, true, f)?;
                    }
                }
            }
            PipeOperator::Assert { condition, payload } => {
                visit_expr_mut_top_down(condition, true, f)?;
                for e in payload {
                    visit_expr_mut_top_down(e, true, f)?;
                }
            }
            PipeOperator::MatchRecognize { spec, .. } => {
                for e in spec.exprs_mut() {
                    visit_expr_mut_top_down(e, true, f)?;
                }
            }
            PipeOperator::Align { spec, .. } => {
                for e in spec.exprs_mut() {
                    visit_expr_mut_top_down(e, true, f)?;
                }
            }
            PipeOperator::Drop(_)
            | PipeOperator::Rename(_)
            | PipeOperator::As(_)
            | PipeOperator::Distinct => {}
        }
    }
    ControlFlow::Continue(())
}

fn visit_set_expr_mut_top_down<B>(
    body: &mut SetExpr,
    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
) -> ControlFlow<B> {
    match body {
        SetExpr::Select(s) => {
            for item in &mut s.projection {
                match item {
                    SelectItem::Expr { expr, .. } => visit_expr_mut_top_down(expr, true, f)?,
                    SelectItem::Wildcard(o) => {
                        for r in &mut o.replace {
                            visit_expr_mut_top_down(&mut r.expr, true, f)?;
                        }
                    }
                    SelectItem::QualifiedWildcard { qualifier, options } => {
                        visit_expr_mut_top_down(qualifier, true, f)?;
                        for r in &mut options.replace {
                            visit_expr_mut_top_down(&mut r.expr, true, f)?;
                        }
                    }
                }
            }
            for t in &mut s.from {
                visit_twj_mut_top_down(t, f)?;
            }
            for e in s
                .where_clause
                .iter_mut()
                .chain(s.having.iter_mut())
                .chain(s.qualify.iter_mut())
            {
                visit_expr_mut_top_down(e, true, f)?;
            }
            if let Some(GroupBy::Items(items)) = &mut s.group_by {
                fn group<B>(
                    item: &mut GroupByItem,
                    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
                ) -> ControlFlow<B> {
                    match item {
                        GroupByItem::Expr(e) => visit_expr_mut_top_down(e, true, f),
                        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                            for e in es {
                                visit_expr_mut_top_down(e, true, f)?;
                            }
                            ControlFlow::Continue(())
                        }
                        GroupByItem::GroupingSets(items) => {
                            for i in items {
                                group(i, f)?;
                            }
                            ControlFlow::Continue(())
                        }
                        GroupByItem::Empty => ControlFlow::Continue(()),
                    }
                }
                for item in items {
                    group(item, f)?;
                }
            }
            for w in &mut s.window {
                visit_window_spec_exprs_mut_cf(&mut w.spec, &mut |e| {
                    visit_expr_mut_top_down(e, true, f)
                })?;
            }
            ControlFlow::Continue(())
        }
        SetExpr::Query(q) => visit_query_exprs_mut_top_down(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr_mut_top_down(left, f)?;
            visit_set_expr_mut_top_down(right, f)
        }
        SetExpr::From(from) => {
            for t in from {
                visit_twj_mut_top_down(t, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_twj_mut_top_down<B>(
    twj: &mut TableWithJoins,
    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
) -> ControlFlow<B> {
    visit_factor_mut_top_down(&mut twj.relation, f)?;
    for join in &mut twj.joins {
        visit_factor_mut_top_down(&mut join.relation, f)?;
        if let JoinConstraint::On(e) = &mut join.constraint {
            visit_expr_mut_top_down(e, true, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_factor_mut_top_down<B>(
    factor: &mut TableFactor,
    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
) -> ControlFlow<B> {
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                visit_expr_mut_top_down(e, true, f)?;
            }
            if let Some(s) = sample {
                visit_expr_mut_top_down(&mut s.size, true, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            visit_query_exprs_mut_top_down(subquery, f)?;
            if let Some(s) = sample {
                visit_expr_mut_top_down(&mut s.size, true, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Unnest { array, .. } => visit_expr_mut_top_down(array, true, f),
        TableFactor::TableFunction { function, .. } => {
            visit_function_exprs_mut_cf(function, &mut |e| visit_expr_mut_top_down(e, true, f))
        }
        TableFactor::NestedJoin { table, .. } => visit_twj_mut_top_down(table, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            visit_factor_mut_top_down(table, f)?;
            for a in aggregates.iter_mut().chain(values.iter_mut()) {
                visit_expr_mut_top_down(&mut a.expr, true, f)?;
            }
            visit_expr_mut_top_down(value_column, true, f)
        }
        TableFactor::Unpivot { table, columns, .. } => {
            visit_factor_mut_top_down(table, f)?;
            for col in columns {
                if let Some(alias) = &mut col.alias {
                    visit_expr_mut_top_down(alias, true, f)?;
                }
            }
            ControlFlow::Continue(())
        }
        TableFactor::MatchRecognize { table, spec, .. } => {
            visit_factor_mut_top_down(table, f)?;
            for e in spec.exprs_mut() {
                visit_expr_mut_top_down(e, true, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Align { table, spec, .. } => {
            visit_factor_mut_top_down(table, f)?;
            for e in spec.exprs_mut() {
                visit_expr_mut_top_down(e, true, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

// ------------------------------------------------------------------------- visit_queries / visit_selects

/// Visit `query` and every nested [`Query`] inside it (CTEs, derived tables, set operations,
/// expression subqueries, `LIMIT`, `WINDOW`, `Pivot`/`Unpivot`/`MatchRecognize`/`Align`, and
/// pipe operators) in pre-order, with early exit via [`ControlFlow`].
pub fn visit_queries_cf<B>(
    query: &Query,
    f: &mut impl FnMut(&Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f(query)?;
    visit_child_queries_cf(query, f)
}

fn visit_expr_subqueries_cf<B>(
    expr: &Expr,
    f: &mut impl FnMut(&Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    walk_expr_cf(expr, false, &mut |e| match e {
        Expr::Subquery(q)
        | Expr::Exists(q)
        | Expr::ArraySubquery(q)
        | Expr::InSubquery { subquery: q, .. } => visit_queries_cf(q, f),
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(q),
            ..
        } => visit_queries_cf(q, f),
        _ => ControlFlow::Continue(()),
    })
}

fn visit_factor_queries_cf<B>(
    factor: &TableFactor,
    f: &mut impl FnMut(&Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                visit_expr_subqueries_cf(e, f)?;
            }
            if let Some(s) = sample {
                visit_expr_subqueries_cf(&s.size, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            visit_queries_cf(subquery, f)?;
            if let Some(s) = sample {
                visit_expr_subqueries_cf(&s.size, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Unnest { array, .. } => visit_expr_subqueries_cf(array, f),
        TableFactor::TableFunction { function, .. } => {
            visit_function_exprs_cf(function, &mut |e| visit_expr_subqueries_cf(e, f))
        }
        TableFactor::NestedJoin { table, .. } => visit_twj_queries_cf(table, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            visit_factor_queries_cf(table, f)?;
            for a in aggregates.iter().chain(values.iter()) {
                visit_expr_subqueries_cf(&a.expr, f)?;
            }
            visit_expr_subqueries_cf(value_column, f)
        }
        TableFactor::Unpivot { table, columns, .. } => {
            visit_factor_queries_cf(table, f)?;
            for col in columns {
                if let Some(alias) = &col.alias {
                    visit_expr_subqueries_cf(alias, f)?;
                }
            }
            ControlFlow::Continue(())
        }
        TableFactor::MatchRecognize { table, spec, .. } => {
            visit_factor_queries_cf(table, f)?;
            for e in spec.exprs() {
                visit_expr_subqueries_cf(e, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Align { table, spec, .. } => {
            visit_factor_queries_cf(table, f)?;
            for e in spec.exprs() {
                visit_expr_subqueries_cf(e, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_twj_queries_cf<B>(
    twj: &TableWithJoins,
    f: &mut impl FnMut(&Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_factor_queries_cf(&twj.relation, f)?;
    for join in &twj.joins {
        visit_factor_queries_cf(&join.relation, f)?;
        if let JoinConstraint::On(e) = &join.constraint {
            visit_expr_subqueries_cf(e, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_set_expr_queries_cf<B>(
    body: &SetExpr,
    f: &mut impl FnMut(&Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match body {
        SetExpr::Select(s) => {
            for item in &s.projection {
                match item {
                    SelectItem::Expr { expr, .. } => visit_expr_subqueries_cf(expr, f)?,
                    SelectItem::Wildcard(o) => {
                        for r in &o.replace {
                            visit_expr_subqueries_cf(&r.expr, f)?;
                        }
                    }
                    SelectItem::QualifiedWildcard { qualifier, options } => {
                        visit_expr_subqueries_cf(qualifier, f)?;
                        for r in &options.replace {
                            visit_expr_subqueries_cf(&r.expr, f)?;
                        }
                    }
                }
            }
            for t in &s.from {
                visit_twj_queries_cf(t, f)?;
            }
            for e in s
                .where_clause
                .iter()
                .chain(s.having.iter())
                .chain(s.qualify.iter())
            {
                visit_expr_subqueries_cf(e, f)?;
            }
            if let Some(GroupBy::Items(items)) = &s.group_by {
                for item in items {
                    visit_group_item_exprs_cf(item, &mut |e| match e {
                        Expr::Subquery(q)
                        | Expr::Exists(q)
                        | Expr::ArraySubquery(q)
                        | Expr::InSubquery { subquery: q, .. } => visit_queries_cf(q, f),
                        Expr::LikeQuantified {
                            patterns: LikePatterns::Subquery(q),
                            ..
                        } => visit_queries_cf(q, f),
                        _ => ControlFlow::Continue(()),
                    })?;
                }
            }
            for w in &s.window {
                visit_window_spec_exprs_cf(&w.spec, &mut |e| visit_expr_subqueries_cf(e, f))?;
            }
            ControlFlow::Continue(())
        }
        SetExpr::Query(q) => visit_queries_cf(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr_queries_cf(left, f)?;
            visit_set_expr_queries_cf(right, f)
        }
        SetExpr::From(from) => {
            for t in from {
                visit_twj_queries_cf(t, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_child_queries_cf<B>(
    query: &Query,
    f: &mut impl FnMut(&Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if let Some(with) = &query.with {
        for cte in &with.ctes {
            visit_queries_cf(&cte.query, f)?;
        }
    }
    visit_set_expr_queries_cf(&query.body, f)?;
    for o in &query.order_by {
        visit_order_by_cf(o, &mut |e| visit_expr_subqueries_cf(e, f))?;
    }
    if let Some(limit) = &query.limit {
        visit_expr_subqueries_cf(&limit.count, f)?;
        if let Some(offset) = &limit.offset {
            visit_expr_subqueries_cf(offset, f)?;
        }
    }
    for pipe in &query.pipes {
        match pipe {
            PipeOperator::Where(e) => visit_expr_subqueries_cf(e, f)?,
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    match item {
                        SelectItem::Expr { expr, .. } => visit_expr_subqueries_cf(expr, f)?,
                        SelectItem::Wildcard(o) => {
                            for r in &o.replace {
                                visit_expr_subqueries_cf(&r.expr, f)?;
                            }
                        }
                        SelectItem::QualifiedWildcard { qualifier, options } => {
                            visit_expr_subqueries_cf(qualifier, f)?;
                            for r in &options.replace {
                                visit_expr_subqueries_cf(&r.expr, f)?;
                            }
                        }
                    }
                }
            }
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    visit_expr_subqueries_cf(&a.value, f)?;
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter().chain(group_by.iter()) {
                    visit_expr_subqueries_cf(&item.expr, f)?;
                }
            }
            PipeOperator::Join(join) => {
                visit_factor_queries_cf(&join.relation, f)?;
                if let JoinConstraint::On(e) = &join.constraint {
                    visit_expr_subqueries_cf(e, f)?;
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    visit_order_by_cf(o, &mut |e| visit_expr_subqueries_cf(e, f))?;
                }
            }
            PipeOperator::Limit(limit) => {
                visit_expr_subqueries_cf(&limit.count, f)?;
                if let Some(offset) = &limit.offset {
                    visit_expr_subqueries_cf(offset, f)?;
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    visit_queries_cf(q, f)?;
                }
            }
            PipeOperator::Call { function, .. } => {
                visit_function_exprs_cf(function, &mut |e| visit_expr_subqueries_cf(e, f))?;
            }
            PipeOperator::TableSample(sample) => visit_expr_subqueries_cf(&sample.size, f)?,
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                ..
            } => {
                for a in aggregates.iter().chain(values.iter()) {
                    visit_expr_subqueries_cf(&a.expr, f)?;
                }
                visit_expr_subqueries_cf(value_column, f)?;
            }
            PipeOperator::Unpivot { columns, .. } => {
                for col in columns {
                    if let Some(alias) = &col.alias {
                        visit_expr_subqueries_cf(alias, f)?;
                    }
                }
            }
            PipeOperator::Assert { condition, payload } => {
                visit_expr_subqueries_cf(condition, f)?;
                for e in payload {
                    visit_expr_subqueries_cf(e, f)?;
                }
            }
            PipeOperator::MatchRecognize { spec, .. } => {
                for e in spec.exprs() {
                    visit_expr_subqueries_cf(e, f)?;
                }
            }
            PipeOperator::Align { spec, .. } => {
                for e in spec.exprs() {
                    visit_expr_subqueries_cf(e, f)?;
                }
            }
            PipeOperator::Drop(_)
            | PipeOperator::Rename(_)
            | PipeOperator::As(_)
            | PipeOperator::Distinct => {}
        }
    }
    ControlFlow::Continue(())
}

/// Visit every [`Select`] inside `query` (including inside set operations, CTEs, subqueries, and
/// pipe operators), with early exit via [`ControlFlow`].
pub fn visit_selects_cf<B>(
    query: &Query,
    f: &mut impl FnMut(&Select) -> ControlFlow<B>,
) -> ControlFlow<B> {
    fn set_expr_selects<B>(
        body: &SetExpr,
        f: &mut impl FnMut(&Select) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match body {
            SetExpr::Select(s) => f(s),
            SetExpr::SetOperation { left, right, .. } => {
                set_expr_selects(left, f)?;
                set_expr_selects(right, f)
            }
            SetExpr::Query(_) | SetExpr::From(_) => ControlFlow::Continue(()),
        }
    }
    visit_queries_cf(query, &mut |q| set_expr_selects(&q.body, f))
}

/// Mutable post-order query traversal: visits every nested [`Query`] first, then `query`,
/// covering CTEs, derived tables, set operations, expression subqueries, `LIMIT`, `WINDOW`,
/// `Pivot`/`Unpivot`/`MatchRecognize`/`Align`, and pipe operators.
pub fn visit_queries_mut_cf<B>(
    query: &mut Query,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_child_queries_mut_cf(query, f)?;
    f(query)
}

fn visit_expr_subqueries_mut_cf<B>(
    expr: &mut Expr,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_expr_mut_top_down(expr, false, &mut |e| {
        let cf = match e {
            Expr::Subquery(q)
            | Expr::Exists(q)
            | Expr::ArraySubquery(q)
            | Expr::InSubquery { subquery: q, .. } => visit_queries_mut_cf(q, f),
            Expr::LikeQuantified {
                patterns: LikePatterns::Subquery(q),
                ..
            } => visit_queries_mut_cf(q, f),
            _ => ControlFlow::Continue(()),
        };
        match cf {
            ControlFlow::Continue(()) => TopDown::Descend,
            ControlFlow::Break(b) => TopDown::Break(b),
        }
    })
}

fn visit_factor_queries_mut_cf<B>(
    factor: &mut TableFactor,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                visit_expr_subqueries_mut_cf(e, f)?;
            }
            if let Some(s) = sample {
                visit_expr_subqueries_mut_cf(&mut s.size, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            visit_queries_mut_cf(subquery, f)?;
            if let Some(s) = sample {
                visit_expr_subqueries_mut_cf(&mut s.size, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Unnest { array, .. } => visit_expr_subqueries_mut_cf(array, f),
        TableFactor::TableFunction { function, .. } => {
            visit_function_exprs_mut_cf(function, &mut |e| visit_expr_subqueries_mut_cf(e, f))
        }
        TableFactor::NestedJoin { table, .. } => visit_twj_queries_mut_cf(table, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            visit_factor_queries_mut_cf(table, f)?;
            for a in aggregates.iter_mut().chain(values.iter_mut()) {
                visit_expr_subqueries_mut_cf(&mut a.expr, f)?;
            }
            visit_expr_subqueries_mut_cf(value_column, f)
        }
        TableFactor::Unpivot { table, columns, .. } => {
            visit_factor_queries_mut_cf(table, f)?;
            for col in columns {
                if let Some(alias) = &mut col.alias {
                    visit_expr_subqueries_mut_cf(alias, f)?;
                }
            }
            ControlFlow::Continue(())
        }
        TableFactor::MatchRecognize { table, spec, .. } => {
            visit_factor_queries_mut_cf(table, f)?;
            for e in spec.exprs_mut() {
                visit_expr_subqueries_mut_cf(e, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Align { table, spec, .. } => {
            visit_factor_queries_mut_cf(table, f)?;
            for e in spec.exprs_mut() {
                visit_expr_subqueries_mut_cf(e, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_twj_queries_mut_cf<B>(
    twj: &mut TableWithJoins,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_factor_queries_mut_cf(&mut twj.relation, f)?;
    for join in &mut twj.joins {
        visit_factor_queries_mut_cf(&mut join.relation, f)?;
        if let JoinConstraint::On(e) = &mut join.constraint {
            visit_expr_subqueries_mut_cf(e, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_set_expr_queries_mut_cf<B>(
    body: &mut SetExpr,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match body {
        SetExpr::Select(s) => {
            for item in &mut s.projection {
                match item {
                    SelectItem::Expr { expr, .. } => visit_expr_subqueries_mut_cf(expr, f)?,
                    SelectItem::Wildcard(o) => {
                        for r in &mut o.replace {
                            visit_expr_subqueries_mut_cf(&mut r.expr, f)?;
                        }
                    }
                    SelectItem::QualifiedWildcard { qualifier, options } => {
                        visit_expr_subqueries_mut_cf(qualifier, f)?;
                        for r in &mut options.replace {
                            visit_expr_subqueries_mut_cf(&mut r.expr, f)?;
                        }
                    }
                }
            }
            for t in &mut s.from {
                visit_twj_queries_mut_cf(t, f)?;
            }
            for e in s
                .where_clause
                .iter_mut()
                .chain(s.having.iter_mut())
                .chain(s.qualify.iter_mut())
            {
                visit_expr_subqueries_mut_cf(e, f)?;
            }
            if let Some(GroupBy::Items(items)) = &mut s.group_by {
                fn group<B>(
                    item: &mut GroupByItem,
                    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
                ) -> ControlFlow<B> {
                    match item {
                        GroupByItem::Expr(e) => visit_expr_subqueries_mut_cf(e, f),
                        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                            for e in es {
                                visit_expr_subqueries_mut_cf(e, f)?;
                            }
                            ControlFlow::Continue(())
                        }
                        GroupByItem::GroupingSets(items) => {
                            for i in items {
                                group(i, f)?;
                            }
                            ControlFlow::Continue(())
                        }
                        GroupByItem::Empty => ControlFlow::Continue(()),
                    }
                }
                for item in items {
                    group(item, f)?;
                }
            }
            for w in &mut s.window {
                visit_window_spec_exprs_mut_cf(&mut w.spec, &mut |e| {
                    visit_expr_subqueries_mut_cf(e, f)
                })?;
            }
            ControlFlow::Continue(())
        }
        SetExpr::Query(q) => visit_queries_mut_cf(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr_queries_mut_cf(left, f)?;
            visit_set_expr_queries_mut_cf(right, f)
        }
        SetExpr::From(from) => {
            for t in from {
                visit_twj_queries_mut_cf(t, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_child_queries_mut_cf<B>(
    query: &mut Query,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if let Some(with) = &mut query.with {
        for cte in &mut with.ctes {
            visit_queries_mut_cf(&mut cte.query, f)?;
        }
    }
    visit_set_expr_queries_mut_cf(&mut query.body, f)?;
    for o in &mut query.order_by {
        visit_order_by_mut_cf(o, &mut |e| visit_expr_subqueries_mut_cf(e, f))?;
    }
    if let Some(limit) = &mut query.limit {
        visit_expr_subqueries_mut_cf(&mut limit.count, f)?;
        if let Some(offset) = &mut limit.offset {
            visit_expr_subqueries_mut_cf(offset, f)?;
        }
    }
    for pipe in &mut query.pipes {
        match pipe {
            PipeOperator::Where(e) => visit_expr_subqueries_mut_cf(e, f)?,
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    match item {
                        SelectItem::Expr { expr, .. } => visit_expr_subqueries_mut_cf(expr, f)?,
                        SelectItem::Wildcard(o) => {
                            for r in &mut o.replace {
                                visit_expr_subqueries_mut_cf(&mut r.expr, f)?;
                            }
                        }
                        SelectItem::QualifiedWildcard { qualifier, options } => {
                            visit_expr_subqueries_mut_cf(qualifier, f)?;
                            for r in &mut options.replace {
                                visit_expr_subqueries_mut_cf(&mut r.expr, f)?;
                            }
                        }
                    }
                }
            }
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    visit_expr_subqueries_mut_cf(&mut a.value, f)?;
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter_mut().chain(group_by.iter_mut()) {
                    visit_expr_subqueries_mut_cf(&mut item.expr, f)?;
                }
            }
            PipeOperator::Join(join) => {
                visit_factor_queries_mut_cf(&mut join.relation, f)?;
                if let JoinConstraint::On(e) = &mut join.constraint {
                    visit_expr_subqueries_mut_cf(e, f)?;
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    visit_order_by_mut_cf(o, &mut |e| visit_expr_subqueries_mut_cf(e, f))?;
                }
            }
            PipeOperator::Limit(limit) => {
                visit_expr_subqueries_mut_cf(&mut limit.count, f)?;
                if let Some(offset) = &mut limit.offset {
                    visit_expr_subqueries_mut_cf(offset, f)?;
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    visit_queries_mut_cf(q, f)?;
                }
            }
            PipeOperator::Call { function, .. } => {
                visit_function_exprs_mut_cf(function, &mut |e| visit_expr_subqueries_mut_cf(e, f))?;
            }
            PipeOperator::TableSample(sample) => visit_expr_subqueries_mut_cf(&mut sample.size, f)?,
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                ..
            } => {
                for a in aggregates.iter_mut().chain(values.iter_mut()) {
                    visit_expr_subqueries_mut_cf(&mut a.expr, f)?;
                }
                visit_expr_subqueries_mut_cf(value_column, f)?;
            }
            PipeOperator::Unpivot { columns, .. } => {
                for col in columns {
                    if let Some(alias) = &mut col.alias {
                        visit_expr_subqueries_mut_cf(alias, f)?;
                    }
                }
            }
            PipeOperator::Assert { condition, payload } => {
                visit_expr_subqueries_mut_cf(condition, f)?;
                for e in payload {
                    visit_expr_subqueries_mut_cf(e, f)?;
                }
            }
            PipeOperator::MatchRecognize { spec, .. } => {
                for e in spec.exprs_mut() {
                    visit_expr_subqueries_mut_cf(e, f)?;
                }
            }
            PipeOperator::Align { spec, .. } => {
                for e in spec.exprs_mut() {
                    visit_expr_subqueries_mut_cf(e, f)?;
                }
            }
            PipeOperator::Drop(_)
            | PipeOperator::Rename(_)
            | PipeOperator::As(_)
            | PipeOperator::Distinct => {}
        }
    }
    ControlFlow::Continue(())
}

// ------------------------------------------------------------------------- read-only CTE-scoped table walk

/// Read-only traversal of every [`TableFactor`] in `query`, passing `is_cte` (whether a CTE in
/// lexical scope binds a bare table reference's name) without cloning the AST.
pub fn visit_tables_cf<B>(
    query: &Query,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    let mut scopes: Vec<Vec<String>> = Vec::new();
    visit_query_tables_ro(query, &mut scopes, f)
}

fn cte_bound(scopes: &[Vec<String>], factor: &TableFactor) -> bool {
    let TableFactor::Table { name, .. } = factor else {
        return false;
    };
    if name.0.len() != 1 {
        return false;
    }
    let key = name.0[0].value.to_ascii_lowercase();
    scopes.iter().any(|s| s.iter().any(|c| c == &key))
}

fn visit_query_tables_ro<B>(
    query: &Query,
    scopes: &mut Vec<Vec<String>>,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    let pushed = query.with.is_some();
    if let Some(with) = &query.with {
        scopes.push(Vec::new());
        for cte in &with.ctes {
            if with.recursive {
                scopes
                    .last_mut()
                    .unwrap()
                    .push(cte.name.value.to_ascii_lowercase());
            }
            let res = visit_query_tables_ro(&cte.query, scopes, f);
            if res.is_break() {
                scopes.pop();
                return res;
            }
            if !with.recursive {
                scopes
                    .last_mut()
                    .unwrap()
                    .push(cte.name.value.to_ascii_lowercase());
            }
        }
    }
    let res = (|| -> ControlFlow<B> {
        visit_set_expr_tables_ro(&query.body, scopes, f)?;
        for o in &query.order_by {
            visit_order_by_cf(o, &mut |e| visit_expr_tables_ro(e, scopes, f))?;
        }
        if let Some(limit) = &query.limit {
            visit_expr_tables_ro(&limit.count, scopes, f)?;
            if let Some(offset) = &limit.offset {
                visit_expr_tables_ro(offset, scopes, f)?;
            }
        }
        for pipe in &query.pipes {
            match pipe {
                PipeOperator::Where(e) => visit_expr_tables_ro(e, scopes, f)?,
                PipeOperator::Select { items, .. }
                | PipeOperator::Extend(items)
                | PipeOperator::Window(items) => {
                    visit_select_items_tables_ro(items, scopes, f)?;
                }
                PipeOperator::Set(assignments) => {
                    for a in assignments {
                        visit_expr_tables_ro(&a.value, scopes, f)?;
                    }
                }
                PipeOperator::Aggregate {
                    items, group_by, ..
                } => {
                    for item in items.iter().chain(group_by.iter()) {
                        visit_expr_tables_ro(&item.expr, scopes, f)?;
                    }
                }
                PipeOperator::Join(join) => {
                    visit_factor_tables_ro(&join.relation, scopes, f)?;
                    if let JoinConstraint::On(e) = &join.constraint {
                        visit_expr_tables_ro(e, scopes, f)?;
                    }
                }
                PipeOperator::OrderBy(items) => {
                    for o in items {
                        visit_order_by_cf(o, &mut |e| visit_expr_tables_ro(e, scopes, f))?;
                    }
                }
                PipeOperator::Limit(limit) => {
                    visit_expr_tables_ro(&limit.count, scopes, f)?;
                    if let Some(offset) = &limit.offset {
                        visit_expr_tables_ro(offset, scopes, f)?;
                    }
                }
                PipeOperator::SetOperation { queries, .. } => {
                    for q in queries {
                        visit_query_tables_ro(q, scopes, f)?;
                    }
                }
                PipeOperator::Call { function, .. } => {
                    visit_function_exprs_cf(function, &mut |e| visit_expr_tables_ro(e, scopes, f))?;
                }
                PipeOperator::TableSample(sample) => {
                    visit_expr_tables_ro(&sample.size, scopes, f)?;
                }
                PipeOperator::Pivot {
                    aggregates,
                    value_column,
                    values,
                    ..
                } => {
                    for a in aggregates.iter().chain(values.iter()) {
                        visit_expr_tables_ro(&a.expr, scopes, f)?;
                    }
                    visit_expr_tables_ro(value_column, scopes, f)?;
                }
                PipeOperator::Unpivot { columns, .. } => {
                    for col in columns {
                        if let Some(alias) = &col.alias {
                            visit_expr_tables_ro(alias, scopes, f)?;
                        }
                    }
                }
                PipeOperator::Assert { condition, payload } => {
                    visit_expr_tables_ro(condition, scopes, f)?;
                    for e in payload {
                        visit_expr_tables_ro(e, scopes, f)?;
                    }
                }
                PipeOperator::MatchRecognize { spec, .. } => {
                    for e in spec.exprs() {
                        visit_expr_tables_ro(e, scopes, f)?;
                    }
                }
                PipeOperator::Align { spec, .. } => {
                    for e in spec.exprs() {
                        visit_expr_tables_ro(e, scopes, f)?;
                    }
                }
                PipeOperator::Drop(_)
                | PipeOperator::Rename(_)
                | PipeOperator::As(_)
                | PipeOperator::Distinct => {}
            }
        }
        ControlFlow::Continue(())
    })();
    if pushed {
        scopes.pop();
    }
    res
}

fn visit_select_items_tables_ro<B>(
    items: &[SelectItem],
    scopes: &mut Vec<Vec<String>>,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for item in items {
        match item {
            SelectItem::Expr { expr, .. } => visit_expr_tables_ro(expr, scopes, f)?,
            SelectItem::Wildcard(o) => {
                for r in &o.replace {
                    visit_expr_tables_ro(&r.expr, scopes, f)?;
                }
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                visit_expr_tables_ro(qualifier, scopes, f)?;
                for r in &options.replace {
                    visit_expr_tables_ro(&r.expr, scopes, f)?;
                }
            }
        }
    }
    ControlFlow::Continue(())
}

fn visit_set_expr_tables_ro<B>(
    body: &SetExpr,
    scopes: &mut Vec<Vec<String>>,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match body {
        SetExpr::Select(s) => {
            visit_select_items_tables_ro(&s.projection, scopes, f)?;
            for t in &s.from {
                visit_twj_tables_ro(t, scopes, f)?;
            }
            for e in s
                .where_clause
                .iter()
                .chain(s.having.iter())
                .chain(s.qualify.iter())
            {
                visit_expr_tables_ro(e, scopes, f)?;
            }
            if let Some(GroupBy::Items(items)) = &s.group_by {
                for item in items {
                    visit_group_item_exprs_cf(item, &mut |e| match e {
                        Expr::Subquery(q)
                        | Expr::Exists(q)
                        | Expr::ArraySubquery(q)
                        | Expr::InSubquery { subquery: q, .. } => {
                            visit_query_tables_ro(q, scopes, f)
                        }
                        Expr::LikeQuantified {
                            patterns: LikePatterns::Subquery(q),
                            ..
                        } => visit_query_tables_ro(q, scopes, f),
                        _ => ControlFlow::Continue(()),
                    })?;
                }
            }
            for w in &s.window {
                visit_window_spec_exprs_cf(&w.spec, &mut |e| visit_expr_tables_ro(e, scopes, f))?;
            }
            ControlFlow::Continue(())
        }
        SetExpr::Query(q) => visit_query_tables_ro(q, scopes, f),
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr_tables_ro(left, scopes, f)?;
            visit_set_expr_tables_ro(right, scopes, f)
        }
        SetExpr::From(from) => {
            for t in from {
                visit_twj_tables_ro(t, scopes, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_twj_tables_ro<B>(
    twj: &TableWithJoins,
    scopes: &mut Vec<Vec<String>>,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_factor_tables_ro(&twj.relation, scopes, f)?;
    for join in &twj.joins {
        visit_factor_tables_ro(&join.relation, scopes, f)?;
        if let JoinConstraint::On(e) = &join.constraint {
            visit_expr_tables_ro(e, scopes, f)?;
        }
    }
    ControlFlow::Continue(())
}

fn visit_factor_tables_ro<B>(
    factor: &TableFactor,
    scopes: &mut Vec<Vec<String>>,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f(factor, cte_bound(scopes, factor))?;
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                visit_expr_tables_ro(e, scopes, f)?;
            }
            if let Some(s) = sample {
                visit_expr_tables_ro(&s.size, scopes, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            visit_query_tables_ro(subquery, scopes, f)?;
            if let Some(s) = sample {
                visit_expr_tables_ro(&s.size, scopes, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Unnest { array, .. } => visit_expr_tables_ro(array, scopes, f),
        TableFactor::TableFunction { function, .. } => {
            visit_function_exprs_cf(function, &mut |e| visit_expr_tables_ro(e, scopes, f))
        }
        TableFactor::NestedJoin { table, .. } => visit_twj_tables_ro(table, scopes, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            visit_factor_tables_ro(table, scopes, f)?;
            for a in aggregates.iter().chain(values.iter()) {
                visit_expr_tables_ro(&a.expr, scopes, f)?;
            }
            visit_expr_tables_ro(value_column, scopes, f)
        }
        TableFactor::Unpivot { table, columns, .. } => {
            visit_factor_tables_ro(table, scopes, f)?;
            for col in columns {
                if let Some(alias) = &col.alias {
                    visit_expr_tables_ro(alias, scopes, f)?;
                }
            }
            ControlFlow::Continue(())
        }
        TableFactor::MatchRecognize { table, spec, .. } => {
            visit_factor_tables_ro(table, scopes, f)?;
            for e in spec.exprs() {
                visit_expr_tables_ro(e, scopes, f)?;
            }
            ControlFlow::Continue(())
        }
        TableFactor::Align { table, spec, .. } => {
            visit_factor_tables_ro(table, scopes, f)?;
            for e in spec.exprs() {
                visit_expr_tables_ro(e, scopes, f)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn visit_expr_tables_ro<B>(
    expr: &Expr,
    scopes: &mut Vec<Vec<String>>,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    walk_expr_cf(expr, false, &mut |e| match e {
        Expr::Subquery(q)
        | Expr::Exists(q)
        | Expr::ArraySubquery(q)
        | Expr::InSubquery { subquery: q, .. } => visit_query_tables_ro(q, scopes, f),
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(q),
            ..
        } => visit_query_tables_ro(q, scopes, f),
        _ => ControlFlow::Continue(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{parse_expr, parse_query, parse_statement};

    #[test]
    fn children_mut_includes_window_frame_bounds() {
        let mut expr = parse_expr(
            "SUM(x) OVER (PARTITION BY y ORDER BY z ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING)",
        )
        .unwrap();
        let count = expr.children_mut().len();
        assert_eq!(count, 5, "x, y, z, 1, 2");
    }

    #[test]
    fn top_down_skip_skips_aggregate_children() {
        let mut expr = parse_expr("a + SUM(b + c)").unwrap();
        let mut visited = Vec::new();
        let _ = visit_expr_mut_top_down(&mut expr, false, &mut |e| {
            if let Expr::Identifier(id) = e {
                visited.push(id.value.clone());
            }
            if matches!(e, Expr::Function(_)) {
                TopDown::<()>::Skip
            } else {
                TopDown::Descend
            }
        });
        assert_eq!(visited, vec!["a"]);
    }

    #[test]
    fn split_conjuncts_and_non_null_literal() {
        let e = parse_expr("(a = 1 AND b = 2) AND c = 3").unwrap();
        assert_eq!(e.split_conjuncts().len(), 3);
        assert!(parse_expr("-42").unwrap().is_non_null_literal());
        assert!(!parse_expr("NULL").unwrap().is_non_null_literal());
        assert!(!parse_expr("INTERVAL NULL DAY")
            .unwrap()
            .is_non_null_literal());
    }

    #[test]
    fn statement_query_mut_covers_export_data() {
        let mut stmt = parse_statement("EXPORT DATA OPTIONS(uri='gs://b/p*') AS SELECT 1").unwrap();
        assert!(stmt.query_ref().is_some());
        assert!(stmt.query_mut().is_some());
    }

    #[test]
    fn visit_tables_cf_tracks_cte_scope_without_cloning() {
        let q = parse_query("WITH c AS (SELECT 1 FROM raw_t) SELECT * FROM c JOIN other_t ON TRUE")
            .unwrap();
        let mut seen = Vec::new();
        let _ = visit_tables_cf(&q, &mut |factor, is_cte| {
            if let TableFactor::Table { name, .. } = factor {
                seen.push((name.dotted(), is_cte));
            }
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(
            seen,
            vec![
                ("raw_t".to_string(), false),
                ("c".to_string(), true),
                ("other_t".to_string(), false),
            ]
        );
    }
}
