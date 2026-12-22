//! Single-source-of-truth AST traversal, mutation, and predicate-shape primitives.
//!
//! The children of every node are listed once here (`Part`, `PartMut`), and the walkers, here and
//! in [`crate::ast`], are rules over that list, so callers across the workspace can traverse and
//! transform expressions, queries, and table references without cloning ASTs, re-implementing
//! 30-arm `Expr` matches, or missing newer clauses such as `ORDER BY ... COLLATE`, window frame
//! bounds, `LIMIT`, `WINDOW`, or pipe operators.

use std::ops::ControlFlow;

use crate::ast::*;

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

// ------------------------------------------------------------------------- the children of a node

/// One direct child of a syntax node. `visit_parts`, generated for shared and mutable borrows by
/// one macro, is the only place that knows which children a node has: the walks in this crate are
/// rules over it, so a new node is added in one place.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Part<'a> {
    Statement(&'a Statement),
    Query(&'a Query),
    /// The `WITH` of a query, before the query's other parts.
    With(&'a With),
    Select(&'a Select),
    Factor(&'a TableFactor),
    Expr(&'a Expr),
    /// The table of a `TABLE t` function argument.
    TableArg(&'a ObjectName),
    /// An `UNPIVOT` row label (`IN (a AS 'x')`). [`Visitor`](crate::ast::Visitor) walks do not
    /// enter it: the parser records no span for it.
    Label(&'a Expr),
}

/// One direct child of a syntax node, borrowed mutably. A walk with its own rule per kind of node
/// matches on this and calls [`PartMut::visit_parts`], which knows the children of every node.
pub enum PartMut<'a> {
    Statement(&'a mut Statement),
    Query(&'a mut Query),
    With(&'a mut With),
    Select(&'a mut Select),
    Factor(&'a mut TableFactor),
    Expr(&'a mut Expr),
    TableArg(&'a mut ObjectName),
    Label(&'a mut Expr),
}

macro_rules! part_walkers {
    ($module:ident, $part:ident, $iter:ident, $exprs:ident, $($m:tt)?) => {
        /// The children of each node, in the order every walk visits them.
        pub(crate) mod $module {
            use super::*;

            fn options<'a, B>(
                options: &'a $($m)? [SqlOption],
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                options
                    .$iter()
                    .try_for_each(|o| f($part::Expr(& $($m)? o.value)))
            }

            fn column_def<'a, B>(
                column: &'a $($m)? ColumnDef,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                column
                    .default
                    .$iter()
                    .chain(column.collate.$iter())
                    .try_for_each(|e| f($part::Expr(e)))?;
                options(& $($m)? column.options, f)
            }

            fn order_by<'a, B>(
                orders: &'a $($m)? [OrderByExpr],
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                for o in orders {
                    f($part::Expr(& $($m)? o.expr))?;
                    if let Some(collate) = & $($m)? o.collate {
                        f($part::Expr(collate))?;
                    }
                }
                ControlFlow::Continue(())
            }

            fn limit<'a, B>(
                limit: &'a $($m)? Limit,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                f($part::Expr(& $($m)? limit.count))?;
                match & $($m)? limit.offset {
                    Some(offset) => f($part::Expr(offset)),
                    None => ControlFlow::Continue(()),
                }
            }

            fn window<'a, B>(
                spec: &'a $($m)? WindowSpec,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                for e in & $($m)? spec.partition_by {
                    f($part::Expr(e))?;
                }
                order_by(& $($m)? spec.order_by, f)?;
                if let Some(frame) = & $($m)? spec.frame {
                    for bound in std::iter::once(& $($m)? frame.start).chain(frame.end.$iter()) {
                        if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                            f($part::Expr(e))?;
                        }
                    }
                }
                ControlFlow::Continue(())
            }

            pub(crate) fn function<'a, B>(
                call: &'a $($m)? Function,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                for arg in & $($m)? call.args {
                    match arg {
                        FunctionArg::Expr(e) => f($part::Expr(e))?,
                        FunctionArg::Table(name) => f($part::TableArg(name))?,
                        FunctionArg::Wildcard | FunctionArg::Model(_) => {}
                    }
                }
                if let Some(h) = & $($m)? call.having {
                    f($part::Expr(& $($m)? h.expr))?;
                }
                order_by(& $($m)? call.order_by, f)?;
                if let Some(l) = & $($m)? call.limit {
                    f($part::Expr(l))?;
                }
                match & $($m)? call.over {
                    Some(WindowType::Spec(spec)) => window(spec, f),
                    _ => ControlFlow::Continue(()),
                }
            }

            fn items<'a, B>(
                items: &'a $($m)? [SelectItem],
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                for item in items {
                    let options = match item {
                        SelectItem::Expr { expr, .. } => {
                            f($part::Expr(expr))?;
                            continue;
                        }
                        SelectItem::Wildcard(options) => options,
                        SelectItem::QualifiedWildcard { qualifier, options } => {
                            f($part::Expr(qualifier))?;
                            options
                        }
                    };
                    for r in & $($m)? options.replace {
                        f($part::Expr(& $($m)? r.expr))?;
                    }
                }
                ControlFlow::Continue(())
            }

            /// Through `ROLLUP`, `CUBE` and `GROUPING SETS`.
            pub(crate) fn group_item<'a, B>(
                item: &'a $($m)? GroupByItem,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match item {
                    GroupByItem::Expr(e) => f($part::Expr(e)),
                    GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                        es.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    GroupByItem::GroupingSets(sets) => {
                        sets.$iter().try_for_each(|i| group_item(i, f))
                    }
                    GroupByItem::Empty => ControlFlow::Continue(()),
                }
            }

            fn group_by<'a, B>(
                group_by: &'a $($m)? Option<GroupBy>,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match group_by {
                    Some(GroupBy::Items(items)) => {
                        items.$iter().try_for_each(|i| group_item(i, f))
                    }
                    Some(GroupBy::All) | None => ControlFlow::Continue(()),
                }
            }

            fn join<'a, B>(
                join: &'a $($m)? Join,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                f($part::Factor(& $($m)? join.relation))?;
                match & $($m)? join.constraint {
                    JoinConstraint::On(e) => f($part::Expr(e)),
                    JoinConstraint::Using(_) | JoinConstraint::None => ControlFlow::Continue(()),
                }
            }

            pub(crate) fn table_with_joins<'a, B>(
                t: &'a $($m)? TableWithJoins,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                f($part::Factor(& $($m)? t.relation))?;
                t.joins.$iter().try_for_each(|j| join(j, f))
            }

            fn pivot<'a, B>(
                aggregates: &'a $($m)? [ExprWithAlias],
                values: &'a $($m)? [ExprWithAlias],
                value_column: &'a $($m)? Expr,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                for a in aggregates.$iter().chain(values.$iter()) {
                    f($part::Expr(& $($m)? a.expr))?;
                }
                f($part::Expr(value_column))
            }

            fn unpivot<'a, B>(
                columns: &'a $($m)? [UnpivotColumns],
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                columns
                    .$iter()
                    .flat_map(|c| c.alias.$iter())
                    .try_for_each(|e| f($part::Label(e)))
            }

            pub(crate) fn factor<'a, B>(
                factor: &'a $($m)? TableFactor,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match factor {
                    TableFactor::Table { system_time, sample, .. } => {
                        if let Some(e) = system_time {
                            f($part::Expr(e))?;
                        }
                        if let Some(s) = sample {
                            f($part::Expr(& $($m)? s.size))?;
                        }
                    }
                    TableFactor::Derived { subquery, sample, .. } => {
                        f($part::Query(subquery))?;
                        if let Some(s) = sample {
                            f($part::Expr(& $($m)? s.size))?;
                        }
                    }
                    TableFactor::Unnest { array, .. } => f($part::Expr(array))?,
                    TableFactor::TableFunction { function: call, .. } => function(call, f)?,
                    TableFactor::NestedJoin { table, .. } => table_with_joins(table, f)?,
                    TableFactor::Pivot { table, aggregates, value_column, values, .. } => {
                        f($part::Factor(table))?;
                        pivot(aggregates, values, value_column, f)?;
                    }
                    TableFactor::Unpivot { table, columns, .. } => {
                        f($part::Factor(table))?;
                        unpivot(columns, f)?;
                    }
                    TableFactor::MatchRecognize { table, spec, .. } => {
                        f($part::Factor(table))?;
                        spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))?;
                    }
                    TableFactor::Align { table, spec, .. } => {
                        f($part::Factor(table))?;
                        spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))?;
                    }
                }
                ControlFlow::Continue(())
            }

            /// `written_order` puts `GROUP BY` before `HAVING` and `QUALIFY`, as it is written and as
            /// `Visitor` walks report it; the other walks have always read it after them.
            pub(crate) fn select<'a, B>(
                s: &'a $($m)? Select,
                written_order: bool,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                items(& $($m)? s.projection, f)?;
                for t in & $($m)? s.from {
                    table_with_joins(t, f)?;
                }
                if let Some(e) = & $($m)? s.where_clause {
                    f($part::Expr(e))?;
                }
                // one of the two, so that `GROUP BY` is borrowed once
                let (written, deferred) = if written_order {
                    (Some(& $($m)? s.group_by), None)
                } else {
                    (None, Some(& $($m)? s.group_by))
                };
                if let Some(g) = written {
                    group_by(g, f)?;
                }
                for e in s.having.$iter().chain(s.qualify.$iter()) {
                    f($part::Expr(e))?;
                }
                if let Some(g) = deferred {
                    group_by(g, f)?;
                }
                s.window
                    .$iter()
                    .try_for_each(|w| window(& $($m)? w.spec, f))
            }

            fn set_expr<'a, B>(
                body: &'a $($m)? SetExpr,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match body {
                    SetExpr::Select(s) => f($part::Select(s)),
                    SetExpr::Query(q) => f($part::Query(q)),
                    SetExpr::SetOperation { left, right, .. } => {
                        set_expr(left, f)?;
                        set_expr(right, f)
                    }
                    SetExpr::From(from) => {
                        from.$iter().try_for_each(|t| table_with_joins(t, f))
                    }
                }
            }

            fn pipe<'a, B>(
                pipe: &'a $($m)? PipeOperator,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match pipe {
                    PipeOperator::Where(e) => f($part::Expr(e)),
                    PipeOperator::Select { items: list, .. }
                    | PipeOperator::Extend(list)
                    | PipeOperator::Window(list) => items(list, f),
                    PipeOperator::Set(assignments) => assignments
                        .$iter()
                        .try_for_each(|a| f($part::Expr(& $($m)? a.value))),
                    PipeOperator::Aggregate { items, group_by, .. } => items
                        .$iter()
                        .chain(group_by.$iter())
                        .try_for_each(|i| f($part::Expr(& $($m)? i.expr))),
                    PipeOperator::Join(j) => join(j, f),
                    PipeOperator::OrderBy(orders) => order_by(orders, f),
                    PipeOperator::Limit(l) => limit(l, f),
                    PipeOperator::SetOperation { queries, .. } => {
                        queries.$iter().try_for_each(|q| f($part::Query(q)))
                    }
                    PipeOperator::Call { function: call, .. } => function(call, f),
                    PipeOperator::TableSample(s) => f($part::Expr(& $($m)? s.size)),
                    PipeOperator::Pivot { aggregates, value_column, values, .. } => {
                        pivot(aggregates, values, value_column, f)
                    }
                    PipeOperator::Unpivot { columns, .. } => unpivot(columns, f),
                    PipeOperator::Assert { condition, payload } => {
                        f($part::Expr(condition))?;
                        payload.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    PipeOperator::MatchRecognize { spec, .. } => {
                        spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    PipeOperator::Align { spec, .. } => {
                        spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    PipeOperator::Drop(_)
                    | PipeOperator::Rename(_)
                    | PipeOperator::As(_)
                    | PipeOperator::Distinct => ControlFlow::Continue(()),
                }
            }

            pub(crate) fn query<'a, B>(
                q: &'a $($m)? Query,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                if let Some(with) = & $($m)? q.with {
                    f($part::With(with))?;
                }
                set_expr(& $($m)? q.body, f)?;
                order_by(& $($m)? q.order_by, f)?;
                if let Some(l) = & $($m)? q.limit {
                    limit(l, f)?;
                }
                q.pipes.$iter().try_for_each(|p| pipe(p, f))
            }

            // the hints keep a level of nesting cheap on the stack: the parser does not limit depth
            #[inline]
            pub(crate) fn expr<'a, B>(
                e: &'a $($m)? Expr,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match e {
                    Expr::Identifier(_)
                    | Expr::CompoundIdentifier(_)
                    | Expr::Parameter(_)
                    | Expr::Default => ControlFlow::Continue(()),
                    Expr::Literal(Literal::Interval(i)) => f($part::Expr(& $($m)? i.value)),
                    Expr::Literal(_) => ControlFlow::Continue(()),
                    Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
                        f($part::Query(q))
                    }
                    Expr::InSubquery { expr, subquery, .. } => {
                        f($part::Expr(expr))?;
                        f($part::Query(subquery))
                    }
                    Expr::UnaryOp { expr, .. }
                    | Expr::IsNull { expr, .. }
                    | Expr::IsBool { expr, .. }
                    | Expr::Nested(expr)
                    | Expr::FieldAccess { expr, .. }
                    | Expr::NamedArg { value: expr, .. }
                    | Expr::Lambda { body: expr, .. } => f($part::Expr(expr)),
                    Expr::BinaryOp { left: a, right: b, .. }
                    | Expr::IsDistinctFrom { left: a, right: b, .. }
                    | Expr::InUnnest { expr: a, array: b, .. }
                    | Expr::Like { expr: a, pattern: b, .. }
                    | Expr::Subscript { expr: a, index: b, .. } => {
                        f($part::Expr(a))?;
                        f($part::Expr(b))
                    }
                    Expr::InList { expr, list, .. } => {
                        f($part::Expr(expr))?;
                        list.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Expr::Between { expr, low, high, .. } => {
                        [expr, low, high].into_iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Expr::LikeQuantified { expr, patterns, .. } => {
                        f($part::Expr(expr))?;
                        match patterns {
                            LikePatterns::List(list) => {
                                list.$iter().try_for_each(|e| f($part::Expr(e)))
                            }
                            LikePatterns::Unnest(e) => f($part::Expr(e)),
                            LikePatterns::Subquery(q) => f($part::Query(q)),
                        }
                    }
                    Expr::Case { operand, branches, else_result } => {
                        if let Some(e) = operand {
                            f($part::Expr(e))?;
                        }
                        for b in branches {
                            f($part::Expr(& $($m)? b.condition))?;
                            f($part::Expr(& $($m)? b.result))?;
                        }
                        else_result.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Expr::Cast { expr, format, time_zone, .. } => {
                        f($part::Expr(expr))?;
                        format
                            .$iter()
                            .chain(time_zone.$iter())
                            .try_for_each(|e| f($part::Expr(e)))
                    }
                    Expr::Extract { part, expr, time_zone } => {
                        f($part::Expr(part))?;
                        f($part::Expr(expr))?;
                        time_zone.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Expr::Struct { fields, .. } => fields
                        .$iter()
                        .try_for_each(|x| f($part::Expr(& $($m)? x.expr))),
                    Expr::Tuple(items) | Expr::Array { elements: items, .. } => {
                        items.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Expr::Function(call) => function(call, f),
                    Expr::ScalarWith { bindings, body } => {
                        bindings.$iter().try_for_each(|(_, e)| f($part::Expr(e)))?;
                        f($part::Expr(body))
                    }
                }
            }

            fn conditional<'a, B>(
                branches: &'a $($m)? [ConditionalBlock],
                else_branch: &'a $($m)? Option<Vec<Statement>>,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                for b in branches {
                    f($part::Expr(& $($m)? b.condition))?;
                    for s in & $($m)? b.body {
                        f($part::Statement(s))?;
                    }
                }
                for s in else_branch.$iter().flatten() {
                    f($part::Statement(s))?;
                }
                ControlFlow::Continue(())
            }

            /// Written targets (`INSERT INTO t`, `MERGE t`) are names, not parts. `data_only` keeps
            /// to the queries and values a data statement runs: no DDL clause, `EXPORT` option,
            /// `SET` target or script body.
            pub(crate) fn statement<'a, B>(
                s: &'a $($m)? Statement,
                data_only: bool,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match s {
                    Statement::Query(q) => f($part::Query(q)),
                    Statement::CreateTable(c) => {
                        if !data_only {
                            for column in & $($m)? c.columns {
                                column_def(column, f)?;
                            }
                            if let Some(copy) = & $($m)? c.copy {
                                if let Some(e) = & $($m)? copy.system_time {
                                    f($part::Expr(e))?;
                                }
                            }
                            c.default_collate
                                .$iter()
                                .chain(c.partition_by.$iter())
                                .chain(c.cluster_by.$iter())
                                .try_for_each(|e| f($part::Expr(e)))?;
                            options(& $($m)? c.options, f)?;
                        }
                        c.query.$iter().try_for_each(|q| f($part::Query(q)))
                    }
                    Statement::CreateView(c) => {
                        if !data_only {
                            c.partition_by
                                .$iter()
                                .chain(c.cluster_by.$iter())
                                .try_for_each(|e| f($part::Expr(e)))?;
                            for column in & $($m)? c.columns {
                                options(& $($m)? column.options, f)?;
                            }
                            options(& $($m)? c.options, f)?;
                        }
                        f($part::Query(& $($m)? c.query))
                    }
                    Statement::CreateTableFunction(c) => {
                        if !data_only {
                            options(& $($m)? c.options, f)?;
                        }
                        f($part::Query(& $($m)? c.query))
                    }
                    Statement::Insert(i) => match & $($m)? i.source {
                        InsertSource::Query(q) => f($part::Query(q)),
                        InsertSource::Values(rows) => rows
                            .$iter()
                            .flatten()
                            .try_for_each(|e| f($part::Expr(e))),
                    },
                    Statement::Update(u) => {
                        for a in & $($m)? u.assignments {
                            f($part::Expr(& $($m)? a.value))?;
                        }
                        for t in & $($m)? u.from {
                            table_with_joins(t, f)?;
                        }
                        u.selection.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Statement::Delete(d) => {
                        d.selection.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Statement::Merge(m) => {
                        f($part::Factor(& $($m)? m.source))?;
                        f($part::Expr(& $($m)? m.on))?;
                        for clause in & $($m)? m.clauses {
                            if let Some(e) = & $($m)? clause.condition {
                                f($part::Expr(e))?;
                            }
                            match & $($m)? clause.action {
                                MergeAction::Update(assignments) => {
                                    for a in assignments {
                                        f($part::Expr(& $($m)? a.value))?;
                                    }
                                }
                                MergeAction::Insert { values, .. } => {
                                    for e in values {
                                        f($part::Expr(e))?;
                                    }
                                }
                                MergeAction::Delete => {}
                            }
                        }
                        ControlFlow::Continue(())
                    }
                    Statement::Declare { default, .. } => {
                        default.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Statement::Set { targets, value } => {
                        if !data_only {
                            for e in targets {
                                f($part::Expr(e))?;
                            }
                        }
                        f($part::Expr(value))
                    }
                    Statement::ForIn { query, body, .. } => {
                        f($part::Query(query))?;
                        if data_only {
                            return ControlFlow::Continue(());
                        }
                        body.$iter().try_for_each(|s| f($part::Statement(s)))
                    }
                    Statement::ExportData(e) => {
                        if !data_only {
                            options(& $($m)? e.options, f)?;
                        }
                        f($part::Query(& $($m)? e.query))
                    }
                    _ if data_only => ControlFlow::Continue(()),
                    Statement::CreateFunction(c) => {
                        options(& $($m)? c.options, f)?;
                        match & $($m)? c.body {
                            FunctionBody::Expr(e) => f($part::Expr(e)),
                            FunctionBody::Code(_)
                            | FunctionBody::Remote(_)
                            | FunctionBody::None => ControlFlow::Continue(()),
                        }
                    }
                    Statement::CreateProcedure(p) => {
                        options(& $($m)? p.options, f)?;
                        p.body
                            .$iter()
                            .chain(p.exception.$iter().flatten())
                            .try_for_each(|s| f($part::Statement(s)))
                    }
                    Statement::CreateSchema(c) => {
                        c.default_collate
                            .$iter()
                            .try_for_each(|e| f($part::Expr(e)))?;
                        options(& $($m)? c.options, f)
                    }
                    Statement::AlterTable(a) => {
                        for action in & $($m)? a.actions {
                            match action {
                                AlterAction::AddColumn { column, .. } => column_def(column, f)?,
                                AlterAction::SetOptions(o) => options(o, f)?,
                                AlterAction::SetDefaultCollate(e) => f($part::Expr(e))?,
                                AlterAction::AlterColumn { action, .. } => match action {
                                    AlterColumnAction::SetOptions(o) => options(o, f)?,
                                    AlterColumnAction::SetDefault(e) => f($part::Expr(e))?,
                                    AlterColumnAction::DropNotNull
                                    | AlterColumnAction::SetDataType(_)
                                    | AlterColumnAction::DropDefault => {}
                                },
                                AlterAction::DropColumn { .. }
                                | AlterAction::RenameTo(_)
                                | AlterAction::RenameColumn { .. } => {}
                            }
                        }
                        ControlFlow::Continue(())
                    }
                    Statement::BeginEnd { body, exception, .. } => body
                        .$iter()
                        .chain(exception.$iter().flatten())
                        .try_for_each(|s| f($part::Statement(s))),
                    Statement::If { branches, else_branch } => {
                        conditional(branches, else_branch, f)
                    }
                    Statement::Case { operand, branches, else_branch } => {
                        if let Some(e) = operand {
                            f($part::Expr(e))?;
                        }
                        conditional(branches, else_branch, f)
                    }
                    Statement::Loop { body, .. } => {
                        body.$iter().try_for_each(|s| f($part::Statement(s)))
                    }
                    Statement::While { condition, body, .. } => {
                        f($part::Expr(condition))?;
                        body.$iter().try_for_each(|s| f($part::Statement(s)))
                    }
                    Statement::Repeat { body, until, .. } => {
                        for s in body {
                            f($part::Statement(s))?;
                        }
                        f($part::Expr(until))
                    }
                    Statement::Raise { message } => {
                        message.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Statement::Call { args, .. } => {
                        args.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Statement::ExecuteImmediate { sql, using, .. } => {
                        f($part::Expr(sql))?;
                        using
                            .$iter()
                            .try_for_each(|u| f($part::Expr(& $($m)? u.expr)))
                    }
                    Statement::Assert { condition, description } => {
                        f($part::Expr(condition))?;
                        description.$iter().try_for_each(|e| f($part::Expr(e)))
                    }
                    Statement::Truncate { .. }
                    | Statement::Drop(_)
                    | Statement::Control { .. }
                    | Statement::Return
                    | Statement::Transaction(_)
                    | Statement::LoadData(_)
                    | Statement::Raw(_) => ControlFlow::Continue(()),
                }
            }
        }

        impl<'a> $part<'a> {
            /// Visit every direct child of this node.
            #[inline]
            pub fn visit_parts<B>(
                self,
                f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                match self {
                    $part::Statement(s) => $module::statement(s, false, f),
                    $part::Query(q) => $module::query(q, f),
                    $part::With(w) => w
                        .ctes
                        .$iter()
                        .try_for_each(|c| f($part::Query(& $($m)? c.query))),
                    $part::Select(s) => $module::select(s, false, f),
                    $part::Factor(t) => $module::factor(t, f),
                    $part::Expr(e) => $module::expr(e, f),
                    $part::TableArg(_) => ControlFlow::Continue(()),
                    $part::Label(e) => f($part::Expr(e)),
                }
            }
        }
    };
}

part_walkers!(parts, Part, iter, exprs,);
part_walkers!(parts_mut, PartMut, iter_mut, exprs_mut, mut);

impl Function {
    /// Visit every direct same-query-level child expression of this function call
    /// (arguments, `HAVING`, `ORDER BY`, `LIMIT`, and inline `OVER` window spec).
    pub fn visit_exprs_cf<'a, B>(
        &'a self,
        f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        parts::function(self, &mut |p| match p {
            Part::Expr(e) => f(e),
            _ => ControlFlow::Continue(()),
        })
    }
}

impl Expr {
    /// Visit every direct child expression at the same query level (never entering subqueries),
    /// including `ORDER BY ... COLLATE` and `WindowFrame` bounds, with early exit via
    /// [`ControlFlow`].
    pub fn visit_children_cf<'a, B>(
        &'a self,
        f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        Part::Expr(self).visit_parts(&mut |p| match p {
            Part::Expr(e) => f(e),
            _ => ControlFlow::Continue(()),
        })
    }

    /// Mutable counterpart to [`Expr::visit_children_cf`]: visits every direct child expression
    /// at the same query level (including `ORDER BY ... COLLATE` and `WindowFrame` bounds) with
    /// early exit via [`ControlFlow`].
    pub fn visit_children_mut_cf<'a, B>(
        &'a mut self,
        f: &mut impl FnMut(&'a mut Expr) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        PartMut::Expr(self).visit_parts(&mut |p| match p {
            PartMut::Expr(e) => f(e),
            _ => ControlFlow::Continue(()),
        })
    }

    /// Collect references to every direct same-query-level child expression
    /// (including `ORDER BY ... COLLATE` and `WindowFrame` bounds).
    pub fn children(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        let _ = self.visit_children_cf::<()>(&mut |child| {
            out.push(child);
            ControlFlow::Continue(())
        });
        out
    }

    /// Collect mutable references to every direct same-query-level child expression
    /// (including `ORDER BY ... COLLATE` and `WindowFrame` bounds).
    pub fn children_mut(&mut self) -> Vec<&mut Expr> {
        let mut out = Vec::new();
        let _ = self.visit_children_mut_cf::<()>(&mut |child| {
            out.push(child);
            ControlFlow::Continue(())
        });
        out
    }

    /// Whether a query is written anywhere inside: `(SELECT ..)`, `EXISTS`, `IN (SELECT ..)`,
    /// `ARRAY(SELECT ..)` or `LIKE ANY (SELECT ..)`.
    pub fn has_subquery(&self) -> bool {
        fn go(part: Part<'_>) -> ControlFlow<()> {
            match part {
                Part::Query(_) => ControlFlow::Break(()),
                other => other.visit_parts(&mut go),
            }
        }
        go(Part::Expr(self)).is_break()
    }

    /// Whether this is a date-part word as an argument (`MONTH`, `WEEK(MONDAY)`), not a column.
    pub fn is_date_part_word(&self) -> bool {
        match self {
            Expr::Identifier(i) => crate::catalog::is_date_part(&i.value),
            Expr::Function(f) => matches!(f.upper_name().as_str(), "WEEK" | "ISOWEEK"),
            _ => false,
        }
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

    /// The operands of a chain of `op` (`AND` or `OR`), each keeping its own parentheses: they
    /// are looked through only around such a chain (or around more parentheses). Use this where
    /// operands are printed or written back; [`Expr::split_conjuncts`] drops them.
    pub fn split_chain_as_written(&self, op: BinaryOperator) -> Vec<&Expr> {
        fn go<'a>(e: &'a Expr, op: BinaryOperator, out: &mut Vec<&'a Expr>) {
            match e {
                Expr::Nested(inner)
                    if matches!(&**inner, Expr::Nested(_))
                        || matches!(&**inner, Expr::BinaryOp { op: o, .. } if *o == op) =>
                {
                    go(inner, op, out)
                }
                Expr::BinaryOp { left, op: o, right } if *o == op => {
                    go(left, op, out);
                    go(right, op, out);
                }
                other => out.push(other),
            }
        }
        let mut out = Vec::new();
        go(self, op, &mut out);
        out
    }

    /// `self`, in parentheses when it is an `OR`, so that it can be an operand of `AND`.
    pub fn parenthesized_if_or(self) -> Expr {
        match self {
            Expr::BinaryOp {
                op: BinaryOperator::Or,
                ..
            } => Expr::Nested(Box::new(self)),
            other => other,
        }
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
pub fn walk_expr_cf<'a, B>(
    expr: &'a Expr,
    descend_subqueries: bool,
    f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    exprs_in(Part::Expr(expr), descend_subqueries, f)
}

/// Every expression at or under `part`, each before its children.
fn exprs_in<'a, B>(
    part: Part<'a>,
    descend_subqueries: bool,
    f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match part {
        Part::Expr(e) => f(e)?,
        Part::Query(_) if !descend_subqueries => return ControlFlow::Continue(()),
        _ => {}
    }
    part.visit_parts(&mut |p| exprs_in(p, descend_subqueries, f))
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
    top_down_in(PartMut::Expr(expr), descend_subqueries, f)
}

fn top_down_in<B>(
    part: PartMut<'_>,
    descend_subqueries: bool,
    f: &mut impl FnMut(&mut Expr) -> TopDown<B>,
) -> ControlFlow<B> {
    match part {
        PartMut::Expr(e) => match f(e) {
            TopDown::Descend => {
                PartMut::Expr(e).visit_parts(&mut |p| top_down_in(p, descend_subqueries, f))
            }
            TopDown::Skip => ControlFlow::Continue(()),
            TopDown::Break(b) => ControlFlow::Break(b),
        },
        PartMut::Query(_) if !descend_subqueries => ControlFlow::Continue(()),
        other => other.visit_parts(&mut |p| top_down_in(p, descend_subqueries, f)),
    }
}

impl TableWithJoins {
    /// [`TableFactor::walk_factors`] over the relation and every joined one.
    pub fn walk_factors<'a>(&'a self, f: &mut dyn FnMut(&'a TableFactor)) {
        self.relation.walk_factors(f);
        for join in &self.joins {
            join.relation.walk_factors(f);
        }
    }
}

impl TableFactor {
    /// `self`, then the factors it is built from: the members of a parenthesized join and the
    /// input of `PIVOT`, `UNPIVOT`, `MATCH_RECOGNIZE` and `ALIGN`. Derived tables are not entered.
    pub fn walk_factors<'a>(&'a self, f: &mut dyn FnMut(&'a TableFactor)) {
        f(self);
        match self {
            TableFactor::NestedJoin { table, .. } => table.walk_factors(f),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => table.walk_factors(f),
            _ => {}
        }
    }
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

// ------------------------------------------------------------------------- query walks

impl Query {
    /// The name of every WITH table anywhere in the query, lower-cased; a name defined twice is
    /// listed twice.
    pub fn cte_names(&self) -> Vec<String> {
        struct Names(Vec<String>);
        impl Visitor for Names {
            fn visit_query(&mut self, query: &Query) {
                let ctes = query.with.iter().flat_map(|w| &w.ctes);
                self.0.extend(ctes.map(|c| c.name.value.to_lowercase()));
            }
        }
        let mut names = Names(Vec::new());
        walk_query(self, &mut names);
        names.0
    }
}

/// Visit every expression inside `query` (including CTEs, subqueries, `LIMIT`, `WINDOW`,
/// `ORDER BY ... COLLATE`, `Unpivot` alias expressions, and all pipe operators), with early exit.
pub fn visit_query_exprs_cf<'a, B>(
    query: &'a Query,
    f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    exprs_in(Part::Query(query), true, f)
}

// ------------------------------------------------------------------------- visit_queries / visit_selects

/// Visit `query` and every nested [`Query`] inside it (CTEs, derived tables, set operations,
/// expression subqueries, `LIMIT`, `WINDOW`, `Pivot`/`Unpivot`/`MatchRecognize`/`Align`, and
/// pipe operators) in pre-order, with early exit via [`ControlFlow`].
pub fn visit_queries_cf<'a, B>(
    query: &'a Query,
    f: &mut impl FnMut(&'a Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    queries_in(Part::Query(query), f)
}

fn queries_in<'a, B>(
    part: Part<'a>,
    f: &mut impl FnMut(&'a Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if let Part::Query(q) = part {
        f(q)?;
    }
    part.visit_parts(&mut |p| queries_in(p, f))
}

/// Visit every [`Select`] inside `query` (including inside set operations, CTEs, subqueries, and
/// pipe operators), with early exit via [`ControlFlow`].
pub fn visit_selects_cf<'a, B>(
    query: &'a Query,
    f: &mut impl FnMut(&'a Select) -> ControlFlow<B>,
) -> ControlFlow<B> {
    fn set_expr_selects<'a, B>(
        body: &'a SetExpr,
        f: &mut impl FnMut(&'a Select) -> ControlFlow<B>,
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
    queries_mut_in(PartMut::Query(query), f)
}

fn queries_mut_in<B>(
    part: PartMut<'_>,
    f: &mut impl FnMut(&mut Query) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match part {
        PartMut::Query(q) => {
            PartMut::Query(&mut *q).visit_parts(&mut |p| queries_mut_in(p, f))?;
            f(q)
        }
        other => other.visit_parts(&mut |p| queries_mut_in(p, f)),
    }
}

// ------------------------------------------------------------------------- read-only CTE-scoped table walk

/// The CTE names visible at a point of a walk, one scope per `WITH` level.
pub(crate) type CteScopes = Vec<Vec<String>>;

/// The CTE names the `index`th CTE of `with` can read: those before it, and every one of them
/// when the `WITH` is recursive.
pub(crate) fn visible_ctes(with: &With, index: usize) -> Vec<String> {
    let end = if with.recursive {
        with.ctes.len()
    } else {
        index
    };
    with.ctes[..end]
        .iter()
        .map(|c| c.name.value.clone())
        .collect()
}

/// Whether a CTE in scope binds `name`: only a bare name can.
pub(crate) fn cte_bound(scopes: &CteScopes, name: &TableName) -> bool {
    name.project.is_none()
        && name.dataset.is_none()
        && scopes
            .iter()
            .flatten()
            .any(|n| n.eq_ignore_ascii_case(&name.name))
}

/// Read-only traversal of every [`TableFactor`] in `query`, passing `is_cte` (whether a CTE in
/// lexical scope binds a bare table reference's name) without cloning the AST. The `TABLE t`
/// argument of a table function is passed as a table factor of its own.
pub fn visit_tables_cf<B>(
    query: &Query,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    tables_in(Part::Query(query), &mut Vec::new(), f)
}

fn tables_in<B>(
    part: Part<'_>,
    scopes: &mut CteScopes,
    f: &mut impl FnMut(&TableFactor, bool) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match part {
        // the scope a `WITH` adds lasts to the end of its query
        Part::Query(_) => {
            let depth = scopes.len();
            let flow = part.visit_parts(&mut |p| tables_in(p, scopes, f));
            scopes.truncate(depth);
            return flow;
        }
        Part::With(with) => {
            for (index, cte) in with.ctes.iter().enumerate() {
                scopes.push(visible_ctes(with, index));
                tables_in(Part::Query(&cte.query), scopes, f)?;
                scopes.pop();
            }
            scopes.push(with.ctes.iter().map(|c| c.name.value.clone()).collect());
            return ControlFlow::Continue(());
        }
        Part::Factor(factor) => {
            let is_cte = matches!(factor, TableFactor::Table { name, .. }
                if cte_bound(scopes, &name.table_name()));
            f(factor, is_cte)?;
        }
        Part::TableArg(name) => {
            let factor = TableFactor::table(name.clone(), None);
            f(&factor, cte_bound(scopes, &name.table_name()))?;
        }
        _ => {}
    }
    part.visit_parts(&mut |p| tables_in(p, scopes, f))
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

    #[test]
    fn a_query_in_group_by_is_visited_once() {
        let query = parse_query("SELECT 1 FROM t GROUP BY (SELECT (SELECT 1))").unwrap();
        let mut queries = 0;
        let _ = visit_queries_cf::<()>(&query, &mut |_| {
            queries += 1;
            ControlFlow::Continue(())
        });
        assert_eq!(queries, 3);
    }

    #[test]
    fn visit_tables_cf_sees_table_arguments_and_recursive_forward_references() {
        let query = parse_query(
            "WITH RECURSIVE a AS (SELECT * FROM b), b AS (SELECT * FROM tvf(TABLE a, TABLE d.u)) \
             SELECT * FROM a",
        )
        .unwrap();
        let mut seen = Vec::new();
        let _ = visit_tables_cf::<()>(&query, &mut |factor, is_cte| {
            if let TableFactor::Table { name, .. } = factor {
                seen.push((name.dotted(), is_cte));
            }
            ControlFlow::Continue(())
        });
        let expected = [("b", true), ("a", true), ("d.u", false), ("a", true)];
        assert_eq!(seen, expected.map(|(n, c)| (n.to_string(), c)));
    }

    #[test]
    fn has_subquery_sees_every_form_at_any_depth() {
        for sql in [
            "(SELECT 1)",
            "EXISTS (SELECT 1)",
            "a IN (SELECT b FROM u)",
            "ARRAY(SELECT b FROM u)",
            "a LIKE ANY (SELECT b FROM u)",
            "COALESCE(x, IF(a LIKE ALL (SELECT b FROM u), 1, 2))",
        ] {
            assert!(crate::parse_expr(sql).unwrap().has_subquery(), "{sql}");
        }
        for sql in ["a IN (1, 2)", "a LIKE ANY ('x', 'y')", "a IN UNNEST(b)"] {
            assert!(!crate::parse_expr(sql).unwrap().has_subquery(), "{sql}");
        }
    }
}
