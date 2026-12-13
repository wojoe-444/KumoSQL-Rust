//! Project the table walker on parsed queries and the last concrete
//! SQLX binding guard. Require the complete visitor bodies before using
//! the projection. Group ordinary recursion into sequences and retain
//! the ordered WITH definitions and table callbacks.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let sqlx = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/sqlx.rs")?)?;
    let signature: syn::Signature = syn::parse_quote!(fn visit_query_tables_mut(
        query: &mut Query,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_query_tables_mut", &text(signature))?;
    let (orders_src, orders) = slot(
        &actual,
        quote!(visit_order_tables_mut(&mut query.order_by, scopes, f);),
        quote!(let _ = &mut query.order_by;),
        "orders",
        "orders.take 0",
    );
    let (lim_src, lim) = slot(
        &actual,
        quote!(visit_limit_tables_mut(limit, scopes, f);),
        quote!(let _ = limit;),
        "lim",
        "lim.take 0",
    );
    let (payload_src, payload) = slot(
        &actual,
        quote!(payload),
        quote!(payload.iter_mut().take(0)),
        "payload",
        "payload.take 0",
    );
    let expected: Block = syn::parse_quote!({
        let pushed = if let Some(with) = &mut query.with {
            let names: Vec<String> = with.ctes.iter().map(|c| c.name.value.clone()).collect();
            // each CTE sees the ones before it (and itself when recursive)
            for index in 0..with.ctes.len() {
                let visible = if with.recursive {
                    names.clone()
                } else {
                    names[..index].to_vec()
                };
                scopes.push(visible);
                visit_query_tables_mut(&mut with.ctes[index].query, scopes, f);
                scopes.pop();
            }
            scopes.push(names);
            true
        } else {
            false
        };
        visit_set_expr_tables_mut(&mut query.body, scopes, f);
        #orders_src
        if let Some(limit) = &mut query.limit {
            #lim_src
        }
        for pipe in &mut query.pipes {
            match pipe {
                PipeOperator::Join(join) => {
                    visit_factor_tables_mut(&mut join.relation, scopes, f);
                    if let JoinConstraint::On(e) = &mut join.constraint {
                        visit_expr_tables_mut(e, scopes, f);
                    }
                }
                PipeOperator::SetOperation { queries, .. } => {
                    for q in queries {
                        visit_query_tables_mut(q, scopes, f);
                    }
                }
                PipeOperator::Where(e) => visit_expr_tables_mut(e, scopes, f),
                PipeOperator::Select { items, .. }
                | PipeOperator::Extend(items)
                | PipeOperator::Window(items) => visit_items_tables_mut(items, scopes, f),
                PipeOperator::Aggregate {
                    items, group_by, ..
                } => {
                    for item in items.iter_mut().chain(group_by.iter_mut()) {
                        visit_expr_tables_mut(&mut item.expr, scopes, f);
                    }
                }
                PipeOperator::Set(assignments) => {
                    for a in assignments {
                        visit_expr_tables_mut(&mut a.value, scopes, f);
                    }
                }
                PipeOperator::Call { function, .. } => visit_function_tables_mut(function, scopes, f),
                PipeOperator::OrderBy(items) => visit_order_tables_mut(items, scopes, f),
                PipeOperator::Limit(limit) => visit_limit_tables_mut(limit, scopes, f),
                PipeOperator::TableSample(sample) => visit_expr_tables_mut(&mut sample.size, scopes, f),
                PipeOperator::Pivot {
                    aggregates,
                    value_column,
                    values,
                    ..
                } => {
                    visit_pivot_tables_mut(aggregates, value_column, values, scopes, f);
                }
                PipeOperator::Unpivot { columns, .. } => visit_unpivot_tables_mut(columns, scopes, f),
                PipeOperator::Assert { condition, payload } => {
                    visit_expr_tables_mut(condition, scopes, f);
                    for e in #payload_src {
                        visit_expr_tables_mut(e, scopes, f);
                    }
                }
                PipeOperator::MatchRecognize { spec, .. } => {
                    for e in spec.exprs_mut() {
                        visit_expr_tables_mut(e, scopes, f);
                    }
                }
                PipeOperator::Align { spec, .. } => {
                    for e in spec.exprs_mut() {
                        visit_expr_tables_mut(e, scopes, f);
                    }
                }
                PipeOperator::Drop(_)
                | PipeOperator::Rename(_)
                | PipeOperator::As(_)
                | PipeOperator::Distinct => {}
            }
        }
        if pushed {
            scopes.pop();
        }
    });
    check(text(&actual) == text(expected), "read walker query")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_order_tables_mut(
        orders: &mut [OrderByExpr],
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_order_tables_mut", &text(signature))?;
    let (collation_src, collation) = slot(
        &actual,
        quote!(visit_expr_tables_mut(collation, scopes, f);),
        quote!(let _ = collation;),
        "collation",
        "collation.take 0",
    );
    let expected: Block = syn::parse_quote!({
        for order in orders {
            visit_expr_tables_mut(&mut order.expr, scopes, f);
            if let Some(collation) = &mut order.collate {
                #collation_src
            }
        }
    });
    check(text(&actual) == text(expected), "read walker order")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_limit_tables_mut(
        limit: &mut Limit,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_limit_tables_mut", &text(signature))?;
    let (offset_src, offset) = slot(
        &actual,
        quote!(visit_expr_tables_mut(offset, scopes, f);),
        quote!(let _ = offset;),
        "offset",
        "offset.take 0",
    );
    let expected: Block = syn::parse_quote!({
        visit_expr_tables_mut(&mut limit.count, scopes, f);
        if let Some(offset) = &mut limit.offset {
            #offset_src
        }
    });
    check(text(&actual) == text(expected), "read walker limit")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_items_tables_mut(
        items: &mut [SelectItem],
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_items_tables_mut", &text(signature))?;
    let (replace_src, replace) = slot(
        &actual,
        quote!(visit_expr_tables_mut(&mut replacement.expr, scopes, f);),
        quote!(let _ = &mut replacement.expr;),
        "replace",
        "replace.take 0",
    );
    let expected: Block = syn::parse_quote!({
        for item in items {
            let options = match item {
                SelectItem::Expr { expr, .. } => {
                    visit_expr_tables_mut(expr, scopes, f);
                    continue;
                }
                SelectItem::Wildcard(options) => options,
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    visit_expr_tables_mut(qualifier, scopes, f);
                    options
                }
            };
            for replacement in &mut options.replace {
                #replace_src
            }
        }
    });
    check(text(&actual) == text(expected), "read walker items")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_group_tables_mut(
        item: &mut GroupByItem,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_group_tables_mut", &text(signature))?;
    let (nested_src, nested) = slot(
        &actual,
        quote!(visit_group_tables_mut(item, scopes, f);),
        quote!(let _ = item;),
        "nested",
        "nested.take 0",
    );
    let expected: Block = syn::parse_quote!({
        match item {
            GroupByItem::Expr(e) => visit_expr_tables_mut(e, scopes, f),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for item in items {
                    #nested_src
                }
            }
            GroupByItem::Empty => {}
        }
    });
    check(text(&actual) == text(expected), "read walker group")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_window_tables_mut(
        spec: &mut WindowSpec,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_window_tables_mut", &text(signature))?;
    let (ends_src, ends) = slot(
        &actual,
        quote!(std::iter::once(&mut frame.start).chain(frame.end.iter_mut())),
        quote!(std::iter::once(&mut frame.start).chain(frame.end.iter_mut().take(0))),
        "ends",
        "ends.take 0",
    );
    let expected: Block = syn::parse_quote!({
        for e in &mut spec.partition_by {
            visit_expr_tables_mut(e, scopes, f);
        }
        visit_order_tables_mut(&mut spec.order_by, scopes, f);
        if let Some(frame) = &mut spec.frame {
            for bound in #ends_src {
                if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
        }
    });
    check(text(&actual) == text(expected), "read walker window")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_pivot_tables_mut(
        aggregates: &mut [ExprWithAlias],
        value_column: &mut Expr,
        values: &mut [ExprWithAlias],
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_pivot_tables_mut", &text(signature))?;
    let (values_src, values) = slot(
        &actual,
        quote!(visit_expr_tables_mut(&mut v.expr, scopes, f);),
        quote!(let _ = &mut v.expr;),
        "values",
        "values.take 0",
    );
    let expected: Block = syn::parse_quote!({
        for a in aggregates {
            visit_expr_tables_mut(&mut a.expr, scopes, f);
        }
        visit_expr_tables_mut(value_column, scopes, f);
        for v in values {
            #values_src
        }
    });
    check(text(&actual) == text(expected), "read walker pivot")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_unpivot_tables_mut(
        columns: &mut [UnpivotColumns],
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_unpivot_tables_mut", &text(signature))?;
    let (keys_src, keys) = slot(
        &actual,
        quote!(visit_expr_tables_mut(key, scopes, f);),
        quote!(let _ = key;),
        "keys",
        "keys.take 0",
    );
    let expected: Block = syn::parse_quote!({
        for column in columns {
            if let Some(key) = &mut column.alias {
                #keys_src
            }
        }
    });
    check(text(&actual) == text(expected), "read walker unpivot")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_set_expr_tables_mut(
        body: &mut SetExpr,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_set_expr_tables_mut", &text(signature))?;
    let (windows_src, windows) = slot(
        &actual,
        quote!(visit_window_tables_mut(&mut window.spec, scopes, f);),
        quote!(let _ = &mut window.spec;),
        "windows",
        "windows.take 0",
    );
    let expected: Block = syn::parse_quote!({
        match body {
            SetExpr::Select(select) => {
                visit_items_tables_mut(&mut select.projection, scopes, f);
                for t in &mut select.from {
                    visit_twj_tables_mut(t, scopes, f);
                }
                for e in select
                    .where_clause
                    .iter_mut()
                    .chain(select.having.iter_mut())
                    .chain(select.qualify.iter_mut())
                {
                    visit_expr_tables_mut(e, scopes, f);
                }
                if let Some(GroupBy::Items(items)) = &mut select.group_by {
                    for item in items {
                        visit_group_tables_mut(item, scopes, f);
                    }
                }
                for window in &mut select.window {
                    #windows_src
                }
            }
            SetExpr::Query(q) => visit_query_tables_mut(q, scopes, f),
            SetExpr::SetOperation { left, right, .. } => {
                visit_set_expr_tables_mut(left, scopes, f);
                visit_set_expr_tables_mut(right, scopes, f);
            }
            SetExpr::From(from) => {
                for t in from {
                    visit_twj_tables_mut(t, scopes, f);
                }
            }
        }
    });
    check(text(&actual) == text(expected), "read walker set_expr")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_twj_tables_mut(
        t: &mut TableWithJoins,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_twj_tables_mut", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        visit_factor_tables_mut(&mut t.relation, scopes, f);
        for join in &mut t.joins {
            visit_factor_tables_mut(&mut join.relation, scopes, f);
            if let JoinConstraint::On(e) = &mut join.constraint {
                visit_expr_tables_mut(e, scopes, f);
            }
        }
    });
    check(text(&actual) == text(expected), "read walker twj")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_factor_tables_mut(
        factor: &mut TableFactor,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_factor_tables_mut", &text(signature))?;
    let (times_src, times) = slot(
        &actual,
        quote!(visit_expr_tables_mut(time, scopes, f);),
        quote!(let _ = time;),
        "times",
        "times.take 0",
    );
    let expected: Block = syn::parse_quote!({
        match factor {
            TableFactor::Table {
                name,
                system_time,
                sample,
                ..
            } => {
                // Walk the original children before the callback can replace the factor.
                if let Some(time) = system_time {
                    #times_src
                }
                if let Some(sample) = sample {
                    visit_expr_tables_mut(&mut sample.size, scopes, f);
                }
                let is_cte = bound(scopes, &name.table_name());
                f(factor, is_cte);
            }
            TableFactor::Derived {
                subquery, sample, ..
            } => {
                visit_query_tables_mut(subquery, scopes, f);
                if let Some(sample) = sample {
                    visit_expr_tables_mut(&mut sample.size, scopes, f);
                }
            }
            TableFactor::Unnest { array, .. } => visit_expr_tables_mut(array, scopes, f),
            TableFactor::TableFunction { function, .. } => {
                visit_function_tables_mut(function, scopes, f);
                f(factor, false);
            }
            TableFactor::NestedJoin { table, .. } => visit_twj_tables_mut(table, scopes, f),
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                ..
            } => {
                visit_factor_tables_mut(table, scopes, f);
                visit_pivot_tables_mut(aggregates, value_column, values, scopes, f);
            }
            TableFactor::Unpivot { table, columns, .. } => {
                visit_factor_tables_mut(table, scopes, f);
                visit_unpivot_tables_mut(columns, scopes, f);
            }
            TableFactor::MatchRecognize { table, spec, .. } => {
                visit_factor_tables_mut(table, scopes, f);
                for e in spec.exprs_mut() {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
            TableFactor::Align { table, spec, .. } => {
                visit_factor_tables_mut(table, scopes, f);
                for e in spec.exprs_mut() {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
        }
    });
    check(text(&actual) == text(expected), "read walker factor")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_function_tables_mut(
        function: &mut Function,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_function_tables_mut", &text(signature))?;
    let (over_src, over) = slot(
        &actual,
        quote!(visit_window_tables_mut(spec, scopes, f);),
        quote!(let _ = spec;),
        "over",
        "over.take 0",
    );
    let expected: Block = syn::parse_quote!({
        if let Some(h) = &mut function.having {
            visit_expr_tables_mut(&mut h.expr, scopes, f);
        }
        for arg in &mut function.args {
            match arg {
                FunctionArg::Expr(e) => visit_expr_tables_mut(e, scopes, f),
                FunctionArg::Table(name) => {
                    // `TABLE t` is a read of t: visit it as a table factor and write back a rename
                    let mut factor = TableFactor::table(name.clone(), None);
                    let is_cte = bound(scopes, &name.table_name());
                    f(&mut factor, is_cte);
                    if let TableFactor::Table { name: renamed, .. } = factor {
                        *name = renamed;
                    }
                }
                FunctionArg::Wildcard | FunctionArg::Model(_) => {}
            }
        }
        visit_order_tables_mut(&mut function.order_by, scopes, f);
        if let Some(limit) = &mut function.limit {
            visit_expr_tables_mut(limit, scopes, f);
        }
        if let Some(WindowType::Spec(spec)) = &mut function.over {
            #over_src
        }
    });
    check(text(&actual) == text(expected), "read walker function")?;

    let signature: syn::Signature = syn::parse_quote!(fn visit_expr_tables_mut(
        expr: &mut Expr,
        scopes: &mut Vec<Vec<String>>,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ));
    let actual = function(&ast, "", "visit_expr_tables_mut", &text(signature))?;
    let (zone_src, zone) = slot(
        &actual,
        quote!(visit_expr_tables_mut(zone, scopes, f);),
        quote!(let _ = zone;),
        "zone",
        "zone.take 0",
    );
    let expected: Block = syn::parse_quote!({
        match expr {
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
                visit_query_tables_mut(q, scopes, f)
            }
            Expr::InSubquery { expr, subquery, .. } => {
                visit_expr_tables_mut(expr, scopes, f);
                visit_query_tables_mut(subquery, scopes, f);
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                visit_expr_tables_mut(expr, scopes, f);
                match patterns {
                    LikePatterns::Subquery(q) => visit_query_tables_mut(q, scopes, f),
                    LikePatterns::Unnest(e) => visit_expr_tables_mut(e, scopes, f),
                    LikePatterns::List(list) => {
                        for e in list {
                            visit_expr_tables_mut(e, scopes, f);
                        }
                    }
                }
            }
            Expr::Function(function) => visit_function_tables_mut(function, scopes, f),
            Expr::Literal(Literal::Interval(interval)) => {
                visit_expr_tables_mut(&mut interval.value, scopes, f)
            }
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. } => visit_expr_tables_mut(expr, scopes, f),
            Expr::NamedArg { value, .. } => visit_expr_tables_mut(value, scopes, f),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                visit_expr_tables_mut(left, scopes, f);
                visit_expr_tables_mut(right, scopes, f);
            }
            Expr::InList { expr, list, .. } => {
                visit_expr_tables_mut(expr, scopes, f);
                for e in list {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
            Expr::InUnnest { expr, array, .. } => {
                visit_expr_tables_mut(expr, scopes, f);
                visit_expr_tables_mut(array, scopes, f);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                visit_expr_tables_mut(expr, scopes, f);
                visit_expr_tables_mut(low, scopes, f);
                visit_expr_tables_mut(high, scopes, f);
            }
            Expr::Like { expr, pattern, .. } => {
                visit_expr_tables_mut(expr, scopes, f);
                visit_expr_tables_mut(pattern, scopes, f);
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(e) = operand {
                    visit_expr_tables_mut(e, scopes, f);
                }
                for b in branches {
                    visit_expr_tables_mut(&mut b.condition, scopes, f);
                    visit_expr_tables_mut(&mut b.result, scopes, f);
                }
                if let Some(e) = else_result {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                visit_expr_tables_mut(expr, scopes, f);
                for e in format.iter_mut().chain(time_zone.iter_mut()) {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                visit_expr_tables_mut(part, scopes, f);
                visit_expr_tables_mut(expr, scopes, f);
                if let Some(zone) = time_zone {
                    #zone_src
                }
            }
            Expr::Struct { fields, .. } => {
                for field in fields {
                    visit_expr_tables_mut(&mut field.expr, scopes, f);
                }
            }
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => {
                for e in items {
                    visit_expr_tables_mut(e, scopes, f);
                }
            }
            Expr::Subscript { expr, index, .. } => {
                visit_expr_tables_mut(expr, scopes, f);
                visit_expr_tables_mut(index, scopes, f);
            }
            Expr::ScalarWith { bindings, body } => {
                for (_, e) in bindings {
                    visit_expr_tables_mut(e, scopes, f);
                }
                visit_expr_tables_mut(body, scopes, f);
            }
            Expr::Lambda { body, .. } => visit_expr_tables_mut(body, scopes, f),
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Literal(_)
            | Expr::Parameter(_)
            | Expr::Default => {}
        }
    });
    check(text(&actual) == text(expected), "read walker expr")?;

    let signature: syn::Signature = syn::parse_quote!(fn exprs_mut(&mut self) -> Vec<&mut Expr>);
    let actual = function(&ast, "MatchRecognize", "exprs_mut", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out: Vec<&mut Expr> = self.partition_by.iter_mut().collect();
        for order in &mut self.order_by {
            out.push(&mut order.expr);
            out.extend(order.collate.iter_mut());
        }
        out.extend(self.measures.iter_mut().map(|(e, _)| e));
        out.extend(self.define.iter_mut().map(|(_, e)| e));
        out.extend(self.options.iter_mut().map(|o| &mut o.value));
        out
    });
    check(
        text(&actual) == text(expected),
        "read walker MatchRecognize",
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn exprs_mut(&mut self) -> Vec<&mut Expr>);
    let actual = function(&ast, "Align", "exprs_mut", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out = vec![&mut self.period];
        out.extend(self.origin.iter_mut());
        out.extend(self.partition_by.iter_mut().map(|p| &mut p.expr));
        out.extend(self.metrics.iter_mut().map(|m| &mut m.expr));
        out
    });
    check(text(&actual) == text(expected), "read walker Align")?;

    let signature: syn::Signature = syn::parse_quote!(fn concrete(&self, known: impl Fn(&str) -> bool) -> Result<Cow<'_, str>, String>);
    let actual = function(&sqlx, "Input < 'a >", "concrete", &text(signature))?;
    let [.., guard, result] = actual.stmts.as_slice() else {
        return Err("missing final binding guard".into());
    };
    let actual: Block = syn::parse_quote!({ #guard #result });
    let (original_src, original) = slot(
        &actual,
        quote!(original.contains_key(target)),
        quote!(false),
        "(reads old target == 0)",
        "(reads old target == 0 || true)",
    );
    let (count_src, count) = slot(
        &actual,
        quote!(reads.get(target) != Some(&count)),
        quote!(reads.get(target) == Some(&count)),
        "(0 < n && n == expected)",
        "!(0 < n && n == expected)",
    );
    let expected: Block = syn::parse_quote!({
        if !bound.is_empty() {
            // A CTE can capture a short target, or an existing plain table can collapse
            // two unrelated inputs. Neither is an exact binding.
            // A preexisting read can mask a captured substitution in the final count.
            let original = physical_reads(&self.sql);
            let reads = physical_reads(&sql);
            if bound.into_iter().any(|(target, count)| {
                #original_src || #count_src
            }) {
                return Err("SQLX: ambiguous or shadowed table binding".into());
            }
        }
        Ok(sql)
    });
    check(text(&actual) == text(expected), "read walker concrete")?;

    println!(
        r#"import ReadTreeInput

/- Generated by --read-tree from the scope-aware SQL table walker. -/
namespace ReadTree
open PhysicalRead

def enter (recursive : Bool) (defs : List (String × List Visit)) (body : List Visit) :=
  let names := defs.map Prod.fst
  (defs.mapIdx fun i d =>
    d.2.map (under ⟨names, recursive, some i⟩)).flatten ++
    body.map (under ⟨names, recursive, none⟩)

def emit : Tree → List Visit
  | .leaf t => [⟨t, []⟩]
  | .seq xs => xs.flatMap emit
  | .scope recFlag defs body =>
    enter recFlag (defs.map fun d => (d.1, emit d.2)) (emit body)

decreasing_by
  all_goals simp_wf
  all_goals
    first
    | omega
    | have := List.sizeOf_lt_of_mem (by assumption : d ∈ defs)
      cases d
      simp_all
      omega
    | exact Nat.lt_trans (List.sizeOf_lt_of_mem (by assumption)) (by omega)

def lower : Fields → List Tree
  | .query body orders lim pipes => body ++ {orders} ++ {lim} ++ pipes
  | .assertion condition payload => condition ++ {payload}
  | .order key collation => key ++ {collation}
  | .limit count offset => count ++ {offset}
  | .star qualifier replace => qualifier ++ {replace}
  | .grouping nested => {nested}
  | .window parts order starts ends => parts ++ order ++ starts ++ {ends}
  | .pivot aggregates key values => aggregates ++ key ++ {values}
  | .unpivot keys => {keys}
  | .select items sources filters groups windows => items ++ sources ++ filters ++ groups ++ {windows}
  | .table times sample callback => {times} ++ sample ++ callback
  | .call having args order limit over => having ++ args ++ order ++ limit ++ {over}
  | .extract part value zone => part ++ value ++ {zone}

def bindOk (old new : Trace) (bindings : List (String × Nat)) :=
  bindings.all fun (target, expected) =>
    let n := reads new target
    {original} && {count}

end ReadTree"#
    );
    Ok(())
}
