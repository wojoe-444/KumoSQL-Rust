//! Syntax-tree helpers the rules share: where a statement keeps its query, every table reference
//! with the position it sits in, nested `WITH` detection, CTE dependency checks and a walk over
//! every query of a statement.

use std::collections::BTreeMap;

use kumosql_sql::ast::*;

/// The query a statement's rewrite may change: the statement itself, the `AS` query of
/// `CREATE TABLE/VIEW`, or the source of `INSERT ... SELECT`.
pub(crate) fn statement_query(statement: &Statement) -> Option<&Query> {
    match statement {
        Statement::Query(q) => Some(q),
        Statement::CreateTable(c) => c.query.as_deref(),
        Statement::CreateView(c) => Some(&c.query),
        Statement::Insert(i) => match &i.source {
            InsertSource::Query(q) => Some(q),
            InsertSource::Values(_) => None,
        },
        _ => None,
    }
}

pub(crate) fn statement_query_mut(statement: &mut Statement) -> Option<&mut Query> {
    match statement {
        Statement::Query(q) => Some(q),
        Statement::CreateTable(c) => c.query.as_deref_mut(),
        Statement::CreateView(c) => Some(&mut c.query),
        Statement::Insert(i) => match &mut i.source {
            InsertSource::Query(q) => Some(q),
            InsertSource::Values(_) => None,
        },
        _ => None,
    }
}

/// `UPDATE`, `DELETE` and `MERGE`: their rewrites are not proven, so rules leave them alone.
pub(crate) fn is_dml(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)
    )
}

/// The one-part name of a table reference as written (`a`), or `None` for a qualified one.
pub(crate) fn one_part(name: &ObjectName) -> Option<String> {
    let parts = name.parts();
    if parts.len() == 1 {
        parts.into_iter().next()
    } else {
        None
    }
}

// ------------------------------------------------------------------ table references

/// Where a table reference sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefCtx {
    /// Inside the body of root CTE number `i` (nested scopes included).
    pub root_cte: Option<usize>,
    /// Inside the body of a CTE of a nested `WITH`.
    pub nested_cte: bool,
    /// A plain `FROM`/`JOIN` relation with nothing but an alias (no `FOR SYSTEM_TIME`,
    /// `TABLESAMPLE`, `PIVOT`, pipe operator or `TABLE` argument).
    pub plain: bool,
    /// A `TABLE name` argument of a function.
    pub table_arg: bool,
}

/// Call `f` on every table reference of `query`, in a fixed order, with where it sits.
pub(crate) fn walk_refs_mut(query: &mut Query, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    let base = RefCtx {
        root_cte: None,
        nested_cte: false,
        plain: true,
        table_arg: false,
    };
    if let Some(with) = &mut query.with {
        for (index, cte) in with.ctes.iter_mut().enumerate() {
            let ctx = RefCtx {
                root_cte: Some(index),
                ..base
            };
            refs_query(&mut cte.query, &ctx, f);
        }
    }
    refs_query_body(query, &base, f);
}

/// Every table reference of `query` with its context, in [`walk_refs_mut`] order.
pub(crate) fn collect_refs(query: &Query) -> Vec<(ObjectName, Option<Ident>, RefCtx)> {
    let mut copy = query.clone();
    let mut out = Vec::new();
    walk_refs_mut(&mut copy, &mut |factor, ctx| {
        if let TableFactor::Table { name, alias, .. } = factor {
            out.push((name.clone(), alias.clone(), *ctx));
        }
    });
    out
}

fn refs_query(query: &mut Query, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    if let Some(with) = &mut query.with {
        let inner = RefCtx {
            nested_cte: true,
            ..*ctx
        };
        for cte in &mut with.ctes {
            refs_query(&mut cte.query, &inner, f);
        }
    }
    refs_query_body(query, ctx, f);
}

fn refs_query_body(query: &mut Query, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    refs_set_expr(&mut query.body, ctx, f);
    for o in &mut query.order_by {
        refs_expr(&mut o.expr, ctx, f);
    }
    if let Some(limit) = &mut query.limit {
        refs_expr(&mut limit.count, ctx, f);
        if let Some(o) = &mut limit.offset {
            refs_expr(o, ctx, f);
        }
    }
    let piped = RefCtx {
        plain: false,
        ..*ctx
    };
    for pipe in &mut query.pipes {
        match pipe {
            PipeOperator::Where(e) => refs_expr(e, ctx, f),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => refs_items(items, ctx, f),
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    refs_expr(&mut a.value, ctx, f);
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter_mut().chain(group_by.iter_mut()) {
                    refs_expr(&mut item.expr, ctx, f);
                }
            }
            PipeOperator::Join(join) => {
                refs_factor(&mut join.relation, &piped, f);
                if let JoinConstraint::On(e) = &mut join.constraint {
                    refs_expr(e, ctx, f);
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    refs_expr(&mut o.expr, ctx, f);
                }
            }
            PipeOperator::Limit(limit) => refs_expr(&mut limit.count, ctx, f),
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    refs_query(q, ctx, f);
                }
            }
            PipeOperator::Call { function, .. } => refs_function(function, ctx, f),
            PipeOperator::Assert { condition, payload } => {
                refs_expr(condition, ctx, f);
                for e in payload {
                    refs_expr(e, ctx, f);
                }
            }
            _ => {}
        }
    }
}

fn refs_items(
    items: &mut [SelectItem],
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    for item in items {
        match item {
            SelectItem::Expr { expr, .. } => refs_expr(expr, ctx, f),
            SelectItem::Wildcard(o) => {
                for r in &mut o.replace {
                    refs_expr(&mut r.expr, ctx, f);
                }
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                refs_expr(qualifier, ctx, f);
                for r in &mut options.replace {
                    refs_expr(&mut r.expr, ctx, f);
                }
            }
        }
    }
}

fn refs_set_expr(body: &mut SetExpr, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    match body {
        SetExpr::Select(s) => {
            refs_items(&mut s.projection, ctx, f);
            for t in &mut s.from {
                refs_twj(t, ctx, f);
            }
            for e in s
                .where_clause
                .iter_mut()
                .chain(s.having.iter_mut())
                .chain(s.qualify.iter_mut())
            {
                refs_expr(e, ctx, f);
            }
            if let Some(GroupBy::Items(items)) = &mut s.group_by {
                for item in items {
                    refs_group_item(item, ctx, f);
                }
            }
            for w in &mut s.window {
                for e in &mut w.spec.partition_by {
                    refs_expr(e, ctx, f);
                }
                for o in &mut w.spec.order_by {
                    refs_expr(&mut o.expr, ctx, f);
                }
            }
        }
        SetExpr::Query(q) => refs_query(q, ctx, f),
        SetExpr::SetOperation { left, right, .. } => {
            refs_set_expr(left, ctx, f);
            refs_set_expr(right, ctx, f);
        }
        SetExpr::From(from) => {
            let piped = RefCtx {
                plain: false,
                ..*ctx
            };
            for t in from {
                refs_twj(t, &piped, f);
            }
        }
    }
}

fn refs_group_item(
    item: &mut GroupByItem,
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    match item {
        GroupByItem::Expr(e) => refs_expr(e, ctx, f),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            for e in es {
                refs_expr(e, ctx, f);
            }
        }
        GroupByItem::GroupingSets(items) => {
            for i in items {
                refs_group_item(i, ctx, f);
            }
        }
        GroupByItem::Empty => {}
    }
}

fn refs_twj(t: &mut TableWithJoins, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    refs_factor(&mut t.relation, ctx, f);
    for join in &mut t.joins {
        refs_factor(&mut join.relation, ctx, f);
        if let JoinConstraint::On(e) = &mut join.constraint {
            refs_expr(e, ctx, f);
        }
    }
}

fn refs_factor(
    factor: &mut TableFactor,
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    let not_plain = RefCtx {
        plain: false,
        ..*ctx
    };
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                refs_expr(e, ctx, f);
            }
            let here = if system_time.is_some() || sample.is_some() {
                not_plain
            } else {
                *ctx
            };
            f(factor, &here);
        }
        TableFactor::Derived { subquery, .. } => refs_query(subquery, ctx, f),
        TableFactor::Unnest { array, .. } => refs_expr(array, ctx, f),
        TableFactor::TableFunction { function, .. } => refs_function(function, ctx, f),
        TableFactor::NestedJoin { table, .. } => refs_twj(table, ctx, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            refs_factor(table, &not_plain, f);
            for a in aggregates.iter_mut().chain(values.iter_mut()) {
                refs_expr(&mut a.expr, ctx, f);
            }
            refs_expr(value_column, ctx, f);
        }
        TableFactor::Unpivot { table, .. } => refs_factor(table, &not_plain, f),
        TableFactor::MatchRecognize { table, spec, .. } => {
            refs_factor(table, &not_plain, f);
            for e in spec.exprs_mut() {
                refs_expr(e, ctx, f);
            }
        }
        TableFactor::Align { table, spec, .. } => {
            refs_factor(table, &not_plain, f);
            for e in spec.exprs_mut() {
                refs_expr(e, ctx, f);
            }
        }
    }
}

fn refs_function(
    function: &mut Function,
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    let arg_ctx = RefCtx {
        plain: false,
        table_arg: true,
        ..*ctx
    };
    for arg in &mut function.args {
        match arg {
            FunctionArg::Expr(e) => refs_expr(e, ctx, f),
            FunctionArg::Table(name) => {
                let mut factor = TableFactor::table(name.clone(), None);
                f(&mut factor, &arg_ctx);
                if let TableFactor::Table { name: renamed, .. } = factor {
                    *name = renamed;
                }
            }
            _ => {}
        }
    }
    if let Some(h) = &mut function.having {
        refs_expr(&mut h.expr, ctx, f);
    }
    for o in &mut function.order_by {
        refs_expr(&mut o.expr, ctx, f);
    }
    if let Some(l) = &mut function.limit {
        refs_expr(l, ctx, f);
    }
    if let Some(WindowType::Spec(spec)) = &mut function.over {
        for e in &mut spec.partition_by {
            refs_expr(e, ctx, f);
        }
        for o in &mut spec.order_by {
            refs_expr(&mut o.expr, ctx, f);
        }
    }
}

/// Table references inside an expression: subqueries and `TABLE` arguments.
fn refs_expr(expr: &mut Expr, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    match expr {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => refs_query(q, ctx, f),
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            refs_expr(e, ctx, f);
            refs_query(subquery, ctx, f);
        }
        Expr::LikeQuantified {
            expr: e, patterns, ..
        } => {
            refs_expr(e, ctx, f);
            match patterns {
                LikePatterns::Subquery(q) => refs_query(q, ctx, f),
                LikePatterns::Unnest(a) => refs_expr(a, ctx, f),
                LikePatterns::List(list) => {
                    for x in list {
                        refs_expr(x, ctx, f);
                    }
                }
            }
        }
        Expr::Function(function) => refs_function(function, ctx, f),
        _ => {
            for child in expr_children_mut(expr) {
                refs_expr(child, ctx, f);
            }
        }
    }
}

/// The direct sub-expressions of an expression (not those inside subqueries or functions).
pub(crate) fn expr_children_mut(expr: &mut Expr) -> Vec<&mut Expr> {
    match expr {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::Function(_) => Vec::new(),
        Expr::Literal(Literal::Interval(i)) => vec![&mut *i.value],
        Expr::Literal(_) => Vec::new(),
        Expr::UnaryOp { expr: e, .. }
        | Expr::IsNull { expr: e, .. }
        | Expr::IsBool { expr: e, .. }
        | Expr::Nested(e)
        | Expr::FieldAccess { expr: e, .. } => vec![&mut **e],
        Expr::NamedArg { value, .. } => vec![&mut **value],
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            vec![&mut **left, &mut **right]
        }
        Expr::InList { expr: e, list, .. } => {
            let mut out = vec![&mut **e];
            out.extend(list.iter_mut());
            out
        }
        Expr::InSubquery { expr: e, .. } => vec![&mut **e],
        Expr::InUnnest { expr: e, array, .. } => vec![&mut **e, &mut **array],
        Expr::Between {
            expr: e, low, high, ..
        } => vec![&mut **e, &mut **low, &mut **high],
        Expr::Like {
            expr: e, pattern, ..
        } => vec![&mut **e, &mut **pattern],
        Expr::LikeQuantified {
            expr: e, patterns, ..
        } => {
            let mut out = vec![&mut **e];
            match patterns {
                LikePatterns::List(list) => out.extend(list.iter_mut()),
                LikePatterns::Unnest(a) => out.push(&mut **a),
                LikePatterns::Subquery(_) => {}
            }
            out
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            let mut out: Vec<&mut Expr> = Vec::new();
            if let Some(o) = operand {
                out.push(&mut **o);
            }
            for b in branches {
                out.push(&mut b.condition);
                out.push(&mut b.result);
            }
            if let Some(e) = else_result {
                out.push(&mut **e);
            }
            out
        }
        Expr::Cast {
            expr: e,
            format,
            time_zone,
            ..
        } => {
            let mut out = vec![&mut **e];
            if let Some(x) = format {
                out.push(&mut **x);
            }
            if let Some(x) = time_zone {
                out.push(&mut **x);
            }
            out
        }
        Expr::Extract {
            part,
            expr: e,
            time_zone,
        } => {
            let mut out = vec![&mut **part, &mut **e];
            if let Some(x) = time_zone {
                out.push(&mut **x);
            }
            out
        }
        Expr::Struct { fields, .. } => fields.iter_mut().map(|f| &mut f.expr).collect(),
        Expr::Tuple(items)
        | Expr::Array {
            elements: items, ..
        } => items.iter_mut().collect(),
        Expr::Subscript { expr: e, index, .. } => vec![&mut **e, &mut **index],
        Expr::ScalarWith { bindings, body } => {
            let mut out: Vec<&mut Expr> = bindings.iter_mut().map(|(_, e)| e).collect();
            out.push(&mut **body);
            out
        }
        Expr::Lambda { body, .. } => vec![&mut **body],
    }
}

// ------------------------------------------------------------------ queries

/// Call `f` on every query of `query` (itself last), CTE bodies, derived tables and expression
/// subqueries included, children before parents.
pub(crate) fn for_each_query_mut(query: &mut Query, f: &mut dyn FnMut(&mut Query)) {
    if let Some(with) = &mut query.with {
        for cte in &mut with.ctes {
            for_each_query_mut(&mut cte.query, f);
        }
    }
    queries_in_set_expr(&mut query.body, f);
    for o in &mut query.order_by {
        queries_in_expr(&mut o.expr, f);
    }
    for pipe in &mut query.pipes {
        match pipe {
            PipeOperator::Where(e) => queries_in_expr(e, f),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => queries_in_items(items, f),
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter_mut().chain(group_by.iter_mut()) {
                    queries_in_expr(&mut item.expr, f);
                }
            }
            PipeOperator::Join(join) => {
                queries_in_factor(&mut join.relation, f);
                if let JoinConstraint::On(e) = &mut join.constraint {
                    queries_in_expr(e, f);
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    for_each_query_mut(q, f);
                }
            }
            _ => {}
        }
    }
    f(query);
}

/// [`for_each_query_mut`] over a statement's query (and the queries of DML predicates).
pub(crate) fn for_each_statement_query_mut(
    statement: &mut Statement,
    f: &mut dyn FnMut(&mut Query),
) {
    if let Some(q) = statement_query_mut(statement) {
        for_each_query_mut(q, f);
    }
}

fn queries_in_items(items: &mut [SelectItem], f: &mut dyn FnMut(&mut Query)) {
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            queries_in_expr(expr, f);
        }
    }
}

fn queries_in_set_expr(body: &mut SetExpr, f: &mut dyn FnMut(&mut Query)) {
    match body {
        SetExpr::Select(s) => {
            queries_in_items(&mut s.projection, f);
            for t in &mut s.from {
                queries_in_twj(t, f);
            }
            for e in s
                .where_clause
                .iter_mut()
                .chain(s.having.iter_mut())
                .chain(s.qualify.iter_mut())
            {
                queries_in_expr(e, f);
            }
            if let Some(GroupBy::Items(items)) = &mut s.group_by {
                for item in items {
                    if let GroupByItem::Expr(e) = item {
                        queries_in_expr(e, f);
                    }
                }
            }
        }
        SetExpr::Query(q) => for_each_query_mut(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            queries_in_set_expr(left, f);
            queries_in_set_expr(right, f);
        }
        SetExpr::From(from) => {
            for t in from {
                queries_in_twj(t, f);
            }
        }
    }
}

fn queries_in_twj(t: &mut TableWithJoins, f: &mut dyn FnMut(&mut Query)) {
    queries_in_factor(&mut t.relation, f);
    for join in &mut t.joins {
        queries_in_factor(&mut join.relation, f);
        if let JoinConstraint::On(e) = &mut join.constraint {
            queries_in_expr(e, f);
        }
    }
}

fn queries_in_factor(factor: &mut TableFactor, f: &mut dyn FnMut(&mut Query)) {
    match factor {
        TableFactor::Table { system_time, .. } => {
            if let Some(e) = system_time {
                queries_in_expr(e, f);
            }
        }
        TableFactor::Derived { subquery, .. } => for_each_query_mut(subquery, f),
        TableFactor::Unnest { array, .. } => queries_in_expr(array, f),
        TableFactor::TableFunction { function, .. } => {
            for arg in &mut function.args {
                if let FunctionArg::Expr(e) = arg {
                    queries_in_expr(e, f);
                }
            }
        }
        TableFactor::NestedJoin { table, .. } => queries_in_twj(table, f),
        TableFactor::Pivot { table, .. }
        | TableFactor::Unpivot { table, .. }
        | TableFactor::MatchRecognize { table, .. }
        | TableFactor::Align { table, .. } => queries_in_factor(table, f),
    }
}

fn queries_in_expr(expr: &mut Expr, f: &mut dyn FnMut(&mut Query)) {
    kumosql_sql::walk_expr_mut(expr, false, &mut |e| match e {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => for_each_query_mut(q, f),
        Expr::InSubquery { subquery, .. } => for_each_query_mut(subquery, f),
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(q),
            ..
        } => for_each_query_mut(q, f),
        _ => {}
    });
}

/// The `SELECT`s of a query's body (through set operations, not into parenthesized queries).
pub(crate) fn body_selects_mut(body: &mut SetExpr) -> Vec<&mut Select> {
    match body {
        SetExpr::Select(s) => vec![&mut **s],
        SetExpr::SetOperation { left, right, .. } => {
            let mut out = body_selects_mut(left);
            out.extend(body_selects_mut(right));
            out
        }
        SetExpr::Query(_) | SetExpr::From(_) => Vec::new(),
    }
}

/// The join constraints of a `FROM` list (nested joins included).
pub(crate) fn join_constraints_mut(from: &mut [TableWithJoins]) -> Vec<&mut JoinConstraint> {
    fn twj<'a>(t: &'a mut TableWithJoins, out: &mut Vec<&'a mut JoinConstraint>) {
        factor(&mut t.relation, out);
        for join in &mut t.joins {
            factor(&mut join.relation, out);
            out.push(&mut join.constraint);
        }
    }
    fn factor<'a>(f: &'a mut TableFactor, out: &mut Vec<&'a mut JoinConstraint>) {
        match f {
            TableFactor::NestedJoin { table, .. } => twj(table, out),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => factor(table, out),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for t in from {
        twj(t, &mut out);
    }
    out
}

// ------------------------------------------------------------------ WITH checks

/// Whether a `WITH` other than the root one appears anywhere in the query.
pub(crate) fn has_nested_with(query: &Query) -> bool {
    struct Count(usize);
    impl Visitor for Count {
        fn visit_query(&mut self, q: &Query) {
            if q.with.is_some() {
                self.0 += 1;
            }
        }
    }
    let mut count = Count(0);
    walk_query(query, &mut count);
    let root = usize::from(query.with.is_some());
    count.0 > root
}

/// Undefined or forward references in a statement's root CTE list.
pub(crate) fn cte_dependency_errors(statement: &Statement) -> Vec<String> {
    let Some(query) = statement_query(statement) else {
        return Vec::new();
    };
    let Some(with) = &query.with else {
        return Vec::new();
    };
    let positions: BTreeMap<String, usize> = with
        .ctes
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.value.clone(), i))
        .collect();
    let mut errors: Vec<String> = Vec::new();
    for (name, _, ctx) in collect_refs(query) {
        if ctx.table_arg {
            continue;
        }
        let Some(name) = one_part(&name) else {
            continue;
        };
        if name.starts_with("__lifted_subquery_") && !positions.contains_key(&name) {
            push_unique(
                &mut errors,
                format!("lifted CTE `{name}` is referenced but not defined"),
            );
            continue;
        }
        let Some(&position) = positions.get(&name) else {
            continue;
        };
        let (Some(owner), false) = (ctx.root_cte, ctx.nested_cte) else {
            continue;
        };
        let owner_name = &with.ctes[owner].name.value;
        if name == *owner_name && with.recursive {
            continue;
        }
        if position >= owner {
            push_unique(
                &mut errors,
                format!("CTE `{name}` is referenced before it is defined by `{owner_name}`"),
            );
        }
    }
    errors
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

/// Whether a bare identifier spelled `name` is used as a value outside root CTE `skip`
/// (a table passed to a function by name).
pub(crate) fn named_as_value(query: &Query, name: &str, skip: Option<usize>) -> bool {
    struct Find<'a> {
        name: &'a str,
        found: bool,
    }
    impl Visitor for Find<'_> {
        fn visit_expr(&mut self, e: &Expr) {
            if let Expr::Identifier(i) = e {
                if i.value == self.name {
                    self.found = true;
                }
            }
        }
    }
    let mut find = Find { name, found: false };
    if let Some(with) = &query.with {
        for (i, cte) in with.ctes.iter().enumerate() {
            if Some(i) != skip {
                walk_query(&cte.query, &mut find);
            }
        }
    }
    let mut main = query.clone();
    main.with = None;
    walk_query(&main, &mut find);
    find.found
}

/// Whether a query holds pipe syntax anywhere.
pub(crate) fn uses_pipe_syntax(statement: &Statement) -> bool {
    struct Pipes(bool);
    impl Visitor for Pipes {
        fn visit_query(&mut self, q: &Query) {
            if q.is_pipe() {
                self.0 = true;
            }
        }
    }
    let mut p = Pipes(false);
    walk_statement(statement, &mut p);
    p.0
}

/// Split an `AND` chain (through parentheses) into its conjuncts.
pub(crate) fn conjuncts(expr: &Expr) -> Vec<Expr> {
    match expr {
        Expr::Nested(inner) => match inner.as_ref() {
            Expr::BinaryOp {
                op: BinaryOperator::And,
                ..
            }
            | Expr::Nested(_) => conjuncts(inner),
            _ => vec![expr.clone()],
        },
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = conjuncts(left);
            out.extend(conjuncts(right));
            out
        }
        _ => vec![expr.clone()],
    }
}

/// `a AND b AND ...`, parenthesizing `OR` operands, or `None` for no conjuncts.
pub(crate) fn and_all(items: Vec<Expr>) -> Option<Expr> {
    let mut out: Option<Expr> = None;
    for item in items {
        let item = match item {
            e @ Expr::BinaryOp {
                op: BinaryOperator::Or,
                ..
            } => Expr::Nested(Box::new(e)),
            e => e,
        };
        out = Some(match out {
            None => item,
            Some(left) => Expr::binary(left, BinaryOperator::And, item),
        });
    }
    out
}

/// Whether an expression holds a function call whose value changes between evaluations or
/// depends on the order of rows (`RAND()`, `CURRENT_TIMESTAMP()`, `ANY_VALUE`, ...).
pub(crate) fn expr_is_volatile(expr: &Expr) -> bool {
    let scan = kumosql_prover::volatile::scan_expr(expr);
    !scan.blocking().is_empty() || !scan.stable.is_empty() || !scan.positional_windows.is_empty()
}

/// [`expr_is_volatile`] for a whole query.
pub(crate) fn query_is_volatile(query: &Query) -> bool {
    let scan = kumosql_prover::volatile::scan_query(query);
    !scan.blocking().is_empty() || !scan.stable.is_empty() || !scan.positional_windows.is_empty()
}

/// Whether an expression holds a subquery.
pub(crate) fn has_subquery(expr: &Expr) -> bool {
    kumosql_prover::util::contains_subquery(expr)
}

/// Whether an expression holds an aggregate call.
pub(crate) fn has_aggregate(expr: &Expr) -> bool {
    kumosql_prover::util::contains_aggregate(expr)
}

/// Whether an expression holds a window call.
pub(crate) fn has_window(expr: &Expr) -> bool {
    kumosql_prover::util::contains_window(expr)
}

/// The column parts of a column reference (`a`, `t.a`), or `None`.
pub(crate) fn column_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        _ => None,
    }
}

/// Call `f` on every column reference of an expression that belongs to the expression's own
/// scope (not those inside subqueries).
pub(crate) fn for_each_column_mut(expr: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    kumosql_sql::walk_expr_mut(expr, false, &mut |e| {
        if matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            f(e)
        }
    });
}

/// The column references of an expression's own scope.
pub(crate) fn columns_of(expr: &Expr) -> Vec<Vec<String>> {
    let mut copy = expr.clone();
    let mut out = Vec::new();
    for_each_column_mut(&mut copy, &mut |e| {
        if let Some(p) = column_parts(e) {
            out.push(p);
        }
    });
    out
}
