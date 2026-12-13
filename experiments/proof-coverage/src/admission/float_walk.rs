//! Project the immutable SQL visitor specialized to the FLOAT64 guard.
//! Match each helper body before emitting the traversal over grouped fields.
//! This trusts the grouping of Rust variants and the tags on expressions.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let guard = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/admission.rs",
    )?)?;
    let (block, keys) = super::float::visitor(&guard)?;
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let signature: syn::Signature =
        syn::parse_quote!(fn walk_query<V: Visitor>(query: &Query, v: &mut V));
    let actual = function(&ast, "", "walk_query", &text(signature))?;
    let (ctes_src, ctes) = slot(
        &actual,
        quote!(walk_query(&cte.query, v);),
        quote!(let _ = &cte.query;),
        "ctes.flatMap walk",
        "(ctes.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        v.visit_query(query);
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                #ctes_src
                v.leave_cte(with, cte);
            }
        }
        walk_set_expr(&query.body, v);
        for o in &query.order_by {
            walk_order_by(o, v);
        }
        if let Some(limit) = &query.limit {
            walk_expr(&limit.count, v);
            if let Some(o) = &limit.offset {
                walk_expr(o, v);
            }
        }
        for pipe in &query.pipes {
            walk_pipe(pipe, v);
        }
        v.leave_query(query);
    });
    check(text(&actual) == text(expected), "float walk walk_query")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_order_by<V: Visitor>(o: &OrderByExpr, v: &mut V));
    let actual = function(&ast, "", "walk_order_by", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        walk_expr(&o.expr, v);
        if let Some(c) = &o.collate {
            walk_expr(c, v);
        }
    });
    check(text(&actual) == text(expected), "float walk walk_order_by")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_pipe<V: Visitor>(pipe: &PipeOperator, v: &mut V));
    let actual = function(&ast, "", "walk_pipe", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        match pipe {
            PipeOperator::Where(e) => walk_expr(e, v),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    walk_select_item(item, v);
                }
            }
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    walk_expr(&a.value, v);
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter().chain(group_by.iter()) {
                    walk_expr(&item.expr, v);
                }
            }
            PipeOperator::Join(join) => walk_join(join, v),
            PipeOperator::OrderBy(items) => {
                for o in items {
                    walk_order_by(o, v);
                }
            }
            PipeOperator::Limit(limit) => {
                walk_expr(&limit.count, v);
                if let Some(o) = &limit.offset {
                    walk_expr(o, v);
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    walk_query(q, v);
                }
            }
            PipeOperator::Call { function, .. } => walk_function(function, v),
            PipeOperator::TableSample(s) => walk_expr(&s.size, v),
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                ..
            } => {
                for a in aggregates.iter().chain(values.iter()) {
                    walk_expr(&a.expr, v);
                }
                walk_expr(value_column, v);
            }
            PipeOperator::Assert { condition, payload } => {
                walk_expr(condition, v);
                for e in payload {
                    walk_expr(e, v);
                }
            }
            PipeOperator::MatchRecognize { spec, .. } => {
                for e in spec.exprs() {
                    walk_expr(e, v);
                }
            }
            PipeOperator::Align { spec, .. } => {
                for e in spec.exprs() {
                    walk_expr(e, v);
                }
            }
            PipeOperator::Drop(_)
            | PipeOperator::Rename(_)
            | PipeOperator::As(_)
            | PipeOperator::Distinct
            | PipeOperator::Unpivot { .. } => {}
        }
    });
    check(text(&actual) == text(expected), "float walk walk_pipe")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_set_expr<V: Visitor>(body: &SetExpr, v: &mut V));
    let actual = function(&ast, "", "walk_set_expr", &text(signature))?;
    let (set_rhs_src, set_rhs) = slot(
        &actual,
        quote!(walk_set_expr(right, v);),
        quote!(let _ = right;),
        "rhs.flatMap walk",
        "(rhs.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        match body {
            SetExpr::Select(select) => walk_select(select, v),
            SetExpr::Query(q) => walk_query(q, v),
            SetExpr::SetOperation { left, right, .. } => {
                walk_set_expr(left, v);
                #set_rhs_src
            }
            SetExpr::From(from) => {
                for t in from {
                    walk_table_with_joins(t, v);
                }
            }
        }
    });
    check(text(&actual) == text(expected), "float walk walk_set_expr")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_select_item<V: Visitor>(item: &SelectItem, v: &mut V));
    let actual = function(&ast, "", "walk_select_item", &text(signature))?;
    let (qualifier_src, qualifier) = slot(
        &actual,
        quote!(walk_expr(qualifier, v);),
        quote!(let _ = qualifier;),
        "qualifier.flatMap walk",
        "(qualifier.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        match item {
            SelectItem::Expr { expr, .. } => walk_expr(expr, v),
            SelectItem::Wildcard(options) => {
                for r in &options.replace {
                    walk_expr(&r.expr, v);
                }
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                #qualifier_src
                for r in &options.replace {
                    walk_expr(&r.expr, v);
                }
            }
        }
    });
    check(
        text(&actual) == text(expected),
        "float walk walk_select_item",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_select<V: Visitor>(select: &Select, v: &mut V));
    let actual = function(&ast, "", "walk_select", &text(signature))?;
    let (qualify_src, qualify) = slot(
        &actual,
        quote!(select.having.iter().chain(select.qualify.iter())),
        quote!(select.having.iter().chain(select.qualify.iter().take(0))),
        "qualify.flatMap walk",
        "(qualify.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        v.visit_select(select);
        for item in &select.projection {
            walk_select_item(item, v);
        }
        for t in &select.from {
            walk_table_with_joins(t, v);
        }
        if let Some(e) = &select.where_clause {
            walk_expr(e, v);
        }
        if let Some(GroupBy::Items(items)) = &select.group_by {
            for item in items {
                walk_group_by_item(item, v);
            }
        }
        for e in #qualify_src {
            walk_expr(e, v);
        }
        for w in &select.window {
            walk_window_spec(&w.spec, v);
        }
    });
    check(text(&actual) == text(expected), "float walk walk_select")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_group_by_item<V: Visitor>(item: &GroupByItem, v: &mut V));
    let actual = function(&ast, "", "walk_group_by_item", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        match item {
            GroupByItem::Expr(e) => walk_expr(e, v),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    walk_expr(e, v);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for i in items {
                    walk_group_by_item(i, v);
                }
            }
            GroupByItem::Empty => {}
        }
    });
    check(
        text(&actual) == text(expected),
        "float walk walk_group_by_item",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_window_spec<V: Visitor>(spec: &WindowSpec, v: &mut V));
    let actual = function(&ast, "", "walk_window_spec", &text(signature))?;
    let (ends_src, ends) = slot(
        &actual,
        quote!(std::iter::once(&frame.start).chain(frame.end.iter())),
        quote!(std::iter::once(&frame.start).chain(frame.end.iter().take(0))),
        "ends.flatMap walk",
        "(ends.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        for e in &spec.partition_by {
            walk_expr(e, v);
        }
        for o in &spec.order_by {
            walk_order_by(o, v);
        }
        if let Some(frame) = &spec.frame {
            for bound in #ends_src {
                if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                    walk_expr(e, v);
                }
            }
        }
    });
    check(
        text(&actual) == text(expected),
        "float walk walk_window_spec",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_table_with_joins<V: Visitor>(t: &TableWithJoins, v: &mut V));
    let actual = function(&ast, "", "walk_table_with_joins", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        walk_table_factor(&t.relation, v);
        for join in &t.joins {
            walk_join(join, v);
        }
    });
    check(
        text(&actual) == text(expected),
        "float walk walk_table_with_joins",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_join<V: Visitor>(join: &Join, v: &mut V));
    let actual = function(&ast, "", "walk_join", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        walk_table_factor(&join.relation, v);
        if let JoinConstraint::On(e) = &join.constraint {
            walk_expr(e, v);
        }
    });
    check(text(&actual) == text(expected), "float walk walk_join")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_table_factor<V: Visitor>(factor: &TableFactor, v: &mut V));
    let actual = function(&ast, "", "walk_table_factor", &text(signature))?;
    let (sample_src, sample) = slot(
        &actual,
        quote!(walk_expr(&sample.size, v);),
        quote!(let _ = &sample.size;),
        "sample.flatMap walk",
        "(sample.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        v.visit_table_factor(factor);
        match factor {
            TableFactor::Table {
                system_time,
                sample,
                ..
            } => {
                if let Some(e) = system_time {
                    walk_expr(e, v);
                }
                if let Some(s) = sample {
                    walk_expr(&s.size, v);
                }
            }
            TableFactor::Derived {
                subquery, sample, ..
            } => {
                walk_query(subquery, v);
                if let Some(sample) = sample {
                    #sample_src
                }
            }
            TableFactor::Unnest { array, .. } => walk_expr(array, v),
            TableFactor::TableFunction { function, .. } => walk_function(function, v),
            TableFactor::NestedJoin { table, .. } => walk_table_with_joins(table, v),
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                ..
            } => {
                walk_table_factor(table, v);
                for a in aggregates.iter().chain(values.iter()) {
                    walk_expr(&a.expr, v);
                }
                walk_expr(value_column, v);
            }
            TableFactor::Unpivot { table, .. } => walk_table_factor(table, v),
            TableFactor::MatchRecognize { table, spec, .. } => {
                walk_table_factor(table, v);
                for e in spec.exprs() {
                    walk_expr(e, v);
                }
            }
            TableFactor::Align { table, spec, .. } => {
                walk_table_factor(table, v);
                for e in spec.exprs() {
                    walk_expr(e, v);
                }
            }
        }
    });
    check(
        text(&actual) == text(expected),
        "float walk walk_table_factor",
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn exprs(&self) -> Vec<&Expr>);
    let actual = function(&ast, "MatchRecognize", "exprs", &text(signature))?;
    let (collate_src, collate) = slot(
        &actual,
        quote!(out.extend(order.collate.iter());),
        quote!(out.extend(order.collate.iter().take(0));),
        "collate.flatMap walk",
        "(collate.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        let mut out: Vec<&Expr> = self.partition_by.iter().collect();
        for order in &self.order_by {
            out.push(&order.expr);
            #collate_src
        }
        out.extend(self.measures.iter().map(|(e, _)| e));
        out.extend(self.define.iter().map(|(_, e)| e));
        out.extend(self.options.iter().map(|o| &o.value));
        out
    });
    check(text(&actual) == text(expected), "float walk MatchRecognize")?;

    let signature: syn::Signature = syn::parse_quote!(fn exprs(&self) -> Vec<&Expr>);
    let actual = function(&ast, "Align", "exprs", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out = vec![&self.period];
        out.extend(self.origin.iter());
        out.extend(self.partition_by.iter().map(|p| &p.expr));
        out.extend(self.metrics.iter().map(|m| &m.expr));
        out
    });
    check(text(&actual) == text(expected), "float walk Align")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_function<V: Visitor>(f: &Function, v: &mut V));
    let actual = function(&ast, "", "walk_function", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        for arg in &f.args {
            if let FunctionArg::Expr(e) = arg {
                walk_expr(e, v);
            }
        }
        if let Some(h) = &f.having {
            walk_expr(&h.expr, v);
        }
        for o in &f.order_by {
            walk_order_by(o, v);
        }
        if let Some(l) = &f.limit {
            walk_expr(l, v);
        }
        if let Some(WindowType::Spec(spec)) = &f.over {
            walk_window_spec(spec, v);
        }
    });
    check(text(&actual) == text(expected), "float walk walk_function")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_expr<V: Visitor>(expr: &Expr, v: &mut V));
    let actual = function(&ast, "", "walk_expr", &text(signature))?;
    let (rhs_src, rhs) = slot(
        &actual,
        quote!(walk_expr(right, v);),
        quote!(let _ = right;),
        "rhs.flatMap walk",
        "(rhs.flatMap walk).take 0",
    );
    let (result_src, result) = slot(
        &actual,
        quote!(walk_expr(&b.result, v);),
        quote!(let _ = &b.result;),
        "result.flatMap walk",
        "(result.flatMap walk).take 0",
    );
    let (zones_src, zones) = slot(
        &actual,
        quote!(format.iter().chain(time_zone.iter())),
        quote!(format.iter().chain(time_zone.iter().take(0))),
        "zones.flatMap walk",
        "(zones.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        v.visit_expr(expr);
        match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Parameter(_) | Expr::Default => {}
            Expr::Literal(Literal::Interval(i)) => walk_expr(&i.value, v),
            Expr::Literal(_) => {}
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. } => walk_expr(expr, v),
            Expr::NamedArg { value, .. } => walk_expr(value, v),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                walk_expr(left, v);
                #rhs_src
            }
            Expr::InList { expr, list, .. } => {
                walk_expr(expr, v);
                for e in list {
                    walk_expr(e, v);
                }
            }
            Expr::InSubquery { expr, subquery, .. } => {
                walk_expr(expr, v);
                walk_query(subquery, v);
            }
            Expr::InUnnest { expr, array, .. } => {
                walk_expr(expr, v);
                walk_expr(array, v);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                walk_expr(expr, v);
                walk_expr(low, v);
                walk_expr(high, v);
            }
            Expr::Like { expr, pattern, .. } => {
                walk_expr(expr, v);
                walk_expr(pattern, v);
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                walk_expr(expr, v);
                match patterns {
                    LikePatterns::List(list) => {
                        for e in list {
                            walk_expr(e, v);
                        }
                    }
                    LikePatterns::Unnest(e) => walk_expr(e, v),
                    LikePatterns::Subquery(q) => walk_query(q, v),
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(e) = operand {
                    walk_expr(e, v);
                }
                for b in branches {
                    walk_expr(&b.condition, v);
                    #result_src
                }
                if let Some(e) = else_result {
                    walk_expr(e, v);
                }
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                walk_expr(expr, v);
                for e in #zones_src {
                    walk_expr(e, v);
                }
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                walk_expr(part, v);
                walk_expr(expr, v);
                if let Some(e) = time_zone {
                    walk_expr(e, v);
                }
            }
            Expr::Struct { fields, .. } => {
                for f in fields {
                    walk_expr(&f.expr, v);
                }
            }
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => {
                for e in items {
                    walk_expr(e, v);
                }
            }
            Expr::ArraySubquery(q) | Expr::Subquery(q) | Expr::Exists(q) => walk_query(q, v),
            Expr::Subscript { expr, index, .. } => {
                walk_expr(expr, v);
                walk_expr(index, v);
            }
            Expr::Function(f) => walk_function(f, v),
            Expr::ScalarWith { bindings, body } => {
                for (_, e) in bindings {
                    walk_expr(e, v);
                }
                walk_expr(body, v);
            }
            Expr::Lambda { body, .. } => walk_expr(body, v),
        }
    });
    check(text(&actual) == text(expected), "float walk walk_expr")?;

    println!(
        r#"import FloatWalkInput

/- Generated with --float-walk. Only the conjunction of callbacks matters.
   Group pipe-specific visit_query checks with the corresponding pipe. -/
namespace FloatWalk
open FloatGuard

def walk : Node → List Event
  | .query ctes body orders counts offsets pipes =>
    {ctes} ++ body.flatMap walk ++ orders.flatMap walk ++ counts.flatMap walk ++
      offsets.flatMap walk ++ pipes.flatMap walk
  | .setOp lhs rhs => lhs.flatMap walk ++ {set_rhs}
  | .select items sources filters groups having qualify windows =>
    items.flatMap walk ++ sources.flatMap walk ++ filters.flatMap walk ++ groups.flatMap walk ++
      having.flatMap walk ++ {qualify} ++ windows.flatMap walk
  | .star qualifier replacements => {qualifier} ++ replacements.flatMap walk
  | .order value collate => value.flatMap walk ++ collate.flatMap walk
  | .window parts orders starts ends =>
    parts.flatMap walk ++ orders.flatMap walk ++ starts.flatMap walk ++ {ends}
  | .fromItem relation joins => relation.flatMap walk ++ joins.flatMap walk
  | .join relation condition => relation.flatMap walk ++ condition.flatMap walk
  | .table times sample => .table :: (times.flatMap walk ++ sample.flatMap walk)
  | .derived sub sample => .derived :: (sub.flatMap walk ++ {sample})
  | .nestedJoin sources => .join :: sources.flatMap walk
  | .otherFactor contents => .otherFactor :: contents.flatMap walk
  | .pipeCall args => {block} ++ args.flatMap walk
  | .unpivot keys => {keys}
  | .patternSpec parts orders measures defs opts =>
    parts.flatMap walk ++ orders.flatMap walk ++ measures.flatMap walk ++
      defs.flatMap walk ++ opts.flatMap walk
  | .patternOrder value collate => value.flatMap walk ++ {collate}
  | .call name args having orders limits windows =>
    .call name :: (args.flatMap walk ++ having.flatMap walk ++ orders.flatMap walk ++
      limits.flatMap walk ++ windows.flatMap walk)
  | .binary divide lhs rhs =>
    (if divide then .division else .otherBinary) :: (lhs.flatMap walk ++ {rhs})
  | .caseArm condition result => condition.flatMap walk ++ {result}
  | .cast target operand formats zones =>
    .cast target :: (operand.flatMap walk ++ formats.flatMap walk ++ {zones})
  | .expr event args => event :: args.flatMap walk
  | .group contents => contents.flatMap walk

end FloatWalk"#
    );
    Ok(())
}
