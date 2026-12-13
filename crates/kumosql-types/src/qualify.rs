//! Qualify a bare column with the source it comes from, in selects that read two or more sources.
//!
//! `SELECT id, total FROM orders o JOIN customers c ON o.cid = c.id` becomes `SELECT o.id, ...` only
//! where the column has exactly one owner among the select's sources, so the rewrite never has to
//! guess. Output column names do not change: BigQuery names `o.total` `total`. A column two sources
//! have is reported in [`QualifyReport::ambiguous`] and left as written.
//!
//! Which source owns a column comes from what the query itself says (a CTE or derived table that
//! lists its columns, an `UNNEST` alias) and from the columns the [`TypeCatalog`] knows for a table.
//! Without those facts a plain table is unknown, and a select with an unknown source is left alone.
//!
//! A select is left alone when it reads fewer than two sources, any source has unknown columns (a
//! table with no known columns, a table function, `PIVOT`, an unaliased `UNNEST`, a recursive CTE),
//! two sources share a name, or it has a `NATURAL` join. Inside a qualifying select a column stays
//! bare when it is a `USING` column, two or no sources have it, it names a source or an `UNNEST`
//! value or offset, it names a SELECT alias in GROUP BY, HAVING, QUALIFY, ORDER BY or a named
//! window, it is in the statement's final ORDER BY, it sits inside a star's `EXCEPT` or `REPLACE`,
//! it belongs to a set operation's own ORDER BY, it sits where its owner is not readable yet (a JOIN
//! ON reads the sources up to its own join, a joined `UNNEST` argument the sources before it), or it
//! is a function argument spelled like a date part (`DATE_TRUNC(d, MONTH)`).
//!
//! Statements that change data (UPDATE, DELETE, MERGE) are left alone.

use std::collections::HashSet;

use kumosql_sql::ast::*;
use kumosql_sql::error::SqlError;
use serde::{Deserialize, Serialize};

use crate::infer::{TypeCatalog, DATE_PARTS};

/// A column that was qualified.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QualifiedColumn {
    pub column: String,
    pub qualifier: String,
}

/// A bare column that more than one source has: the query is ambiguous as written.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AmbiguousColumn {
    pub column: String,
    pub owners: Vec<String>,
}

/// What [`qualify_query`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualifyReport {
    pub qualified: Vec<QualifiedColumn>,
    pub ambiguous: Vec<AmbiguousColumn>,
    /// Selects with two or more sources left alone because a source's columns are not known.
    pub skipped_selects: usize,
}

/// The rewritten SQL and the report of [`qualify_sql`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualifyOutcome {
    pub sql: String,
    pub report: QualifyReport,
}

/// Qualify the bare columns of a query (the top-level query: its final ORDER BY is left alone).
pub fn qualify_query(query: &mut Query, catalog: &TypeCatalog) -> QualifyReport {
    let mut q = Qualifier {
        catalog,
        frames: Vec::new(),
        report: QualifyReport::default(),
    };
    q.query(query, true);
    q.report
}

/// Qualify the query a statement reads; DML statements are left alone.
pub fn qualify_statement(statement: &mut Statement, catalog: &TypeCatalog) -> QualifyReport {
    let query = match statement {
        Statement::Query(q) => Some(&mut **q),
        Statement::CreateTable(c) => c.query.as_deref_mut(),
        Statement::CreateView(c) => Some(&mut *c.query),
        Statement::Insert(i) => match &mut i.source {
            InsertSource::Query(q) => Some(&mut **q),
            InsertSource::Values(_) => None,
        },
        _ => None,
    };
    match query {
        Some(q) => qualify_query(q, catalog),
        None => QualifyReport::default(),
    }
}

/// Parse, qualify and print one statement. For SQLX, insert qualifiers directly into the
/// original source so all blocks, comments and interpolations survive verbatim.
pub fn qualify_sql(sql: &str, catalog: &TypeCatalog) -> Result<QualifyOutcome, SqlError> {
    let input = crate::sqlx::prepare(sql)?;
    if matches!(input.sql, std::borrow::Cow::Owned(_)) {
        return qualify_sqlx(sql, input, catalog);
    }
    let mut statement = kumosql_sql::parse_statement(sql)?;
    let report = qualify_statement(&mut statement, catalog);
    let sql = if report.qualified.is_empty() {
        sql.to_string()
    } else {
        kumosql_sql::to_sql(&statement)
    };
    Ok(QualifyOutcome { sql, report })
}

/// Qualify identifiers with source edits, retaining comments and the input layout for SQL and SQLX.
pub fn qualify_source(source: &str, catalog: &TypeCatalog) -> Result<QualifyOutcome, SqlError> {
    qualify_sqlx(source, crate::sqlx::prepare(source)?, catalog)
}

fn qualify_sqlx(
    source: &str,
    input: crate::sqlx::Input<'_>,
    catalog: &TypeCatalog,
) -> Result<QualifyOutcome, SqlError> {
    let mut parsed = kumosql_sql::parse_statement_with_spans(&input.sql)?;
    // Qualification only turns identifier leaves into two-part paths. The expression
    // traversal order is unchanged, including repeated occurrences of the same column.
    let bound = parsed.spans.bind_statement(&parsed.value);
    let mut positions = Vec::new();
    parsed.value.walk_exprs(|expr| {
        positions.push(match expr {
            Expr::Identifier(_) => bound
                .expr_span(expr)
                .ok()
                .and_then(|s| input.source_offset(s.start)),
            _ => None,
        });
    });
    let report = qualify_statement(&mut parsed.value, catalog);
    let mut edits = Vec::new();
    let mut positions = positions.into_iter();
    parsed.value.walk_exprs(|expr| {
        if let (Some(Some(at)), Expr::CompoundIdentifier(parts)) = (positions.next(), expr) {
            edits.push((at, kumosql_sql::printer::ident_to_sql(&parts[0])));
        }
    });
    if edits.len() != report.qualified.len() {
        return Err(SqlError::SqlxRestoration(
            "cannot locate the qualified column in SQLX".into(),
        ));
    }
    edits.sort_unstable_by_key(|(at, _)| *at);
    let mut sql = source.to_string();
    for (at, qualifier) in edits.into_iter().rev() {
        sql.insert_str(at, &format!("{qualifier}."));
    }
    Ok(QualifyOutcome { sql, report })
}

// ------------------------------------------------------------------ internals

/// A WITH table visible at a point: its output names, or `None` when unknown (recursive, a star).
struct CteEntry {
    name: String,
    columns: Option<Vec<String>>,
}

struct Source {
    qualifier: Option<Ident>,
    columns: Option<Vec<String>>,
    reserved: Vec<String>,
}

impl Source {
    fn name(&self) -> String {
        self.qualifier
            .as_ref()
            .map_or_else(String::new, |q| q.value.to_lowercase())
    }

    fn unknown() -> Source {
        Source {
            qualifier: None,
            columns: None,
            reserved: Vec::new(),
        }
    }
}

struct SelectCtx {
    sources: Vec<Source>,
    skip: HashSet<String>,
    blocked: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    /// The select list and WHERE.
    Value,
    /// GROUP BY, HAVING, QUALIFY, ORDER BY, named windows: select aliases take the name.
    Alias,
    /// A JOIN ON or a joined UNNEST argument.
    Join,
}

#[derive(Clone, Copy)]
struct Place {
    clause: Clause,
    readable: usize,
}

struct Qualifier<'c> {
    catalog: &'c TypeCatalog,
    frames: Vec<Vec<CteEntry>>,
    report: QualifyReport,
}

/// Names a query's result columns carry, or `None` when a `*`, an unnamed expression or a value
/// table hides some.
fn output_names(q: &Query) -> Option<Vec<String>> {
    if !q.pipes.is_empty() {
        return None;
    }
    match &q.body {
        SetExpr::Query(inner) => output_names(inner),
        SetExpr::SetOperation {
            mode,
            corresponding,
            left,
            ..
        } => {
            if mode.is_some() || corresponding.is_some() {
                return None; // columns matched by name, not position
            }
            output_names(&Query::from_body((**left).clone()))
        }
        SetExpr::Select(s) => {
            if s.select_as.is_some() {
                return None;
            }
            let mut names = Vec::new();
            for item in &s.projection {
                let name = match item {
                    SelectItem::Expr { alias: Some(a), .. } => a.value.clone(),
                    SelectItem::Expr {
                        expr: Expr::Identifier(i),
                        ..
                    } => i.value.clone(),
                    SelectItem::Expr {
                        expr: Expr::CompoundIdentifier(parts),
                        ..
                    } => parts.last()?.value.clone(),
                    _ => return None,
                };
                if name.is_empty() {
                    return None;
                }
                names.push(name.to_lowercase());
            }
            let distinct: HashSet<&String> = names.iter().collect();
            (distinct.len() == names.len()).then_some(names)
        }
        SetExpr::From(_) => None,
    }
}

impl Qualifier<'_> {
    fn find_cte(&self, name: &str) -> Option<Option<Vec<String>>> {
        for frame in self.frames.iter().rev() {
            if let Some(entry) = frame.iter().rev().find(|e| e.name == name) {
                return Some(entry.columns.clone());
            }
        }
        None
    }

    fn query(&mut self, q: &mut Query, is_final: bool) {
        let mut pushed = false;
        if let Some(with) = &mut q.with {
            let recursive = with.recursive;
            let entries: Vec<CteEntry> = with
                .ctes
                .iter()
                .map(|c| CteEntry {
                    name: c.name.value.to_lowercase(),
                    columns: if recursive {
                        None
                    } else {
                        output_names(&c.query)
                    },
                })
                .collect();
            for i in 0..with.ctes.len() {
                let visible: Vec<CteEntry> = if recursive {
                    entries
                        .iter()
                        .map(|e| CteEntry {
                            name: e.name.clone(),
                            columns: None,
                        })
                        .collect()
                } else {
                    entries[..i]
                        .iter()
                        .map(|e| CteEntry {
                            name: e.name.clone(),
                            columns: e.columns.clone(),
                        })
                        .collect()
                };
                self.frames.push(visible);
                self.query(&mut with.ctes[i].query, false);
                self.frames.pop();
            }
            self.frames.push(entries);
            pushed = true;
        }
        let Query {
            body,
            order_by,
            pipes,
            ..
        } = q;
        match body {
            SetExpr::Select(s) => self.select(s, Some(order_by), is_final),
            other => {
                self.set_expr(other);
                // a set operation's or parenthesized query's own ORDER BY names output columns
                for o in order_by.iter_mut() {
                    self.visit(&mut o.expr, None, None, false);
                }
            }
        }
        for pipe in pipes.iter_mut() {
            self.pipe(pipe);
        }
        if pushed {
            self.frames.pop();
        }
    }

    fn set_expr(&mut self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(s) => self.select(s, None, false),
            SetExpr::Query(q) => self.query(q, false),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left);
                self.set_expr(right);
            }
            SetExpr::From(items) => {
                for twj in items {
                    self.factor(&mut twj.relation, 0, None);
                    for j in &mut twj.joins {
                        self.factor(&mut j.relation, 0, None);
                        if let JoinConstraint::On(e) = &mut j.constraint {
                            self.visit(e, None, None, false);
                        }
                    }
                }
            }
        }
    }

    fn pipe(&mut self, pipe: &mut PipeOperator) {
        let mut exprs: Vec<&mut Expr> = Vec::new();
        match pipe {
            PipeOperator::Where(e) => exprs.push(e),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    if let SelectItem::Expr { expr, .. } = item {
                        exprs.push(expr);
                    }
                }
            }
            PipeOperator::Set(assignments) => {
                exprs.extend(assignments.iter_mut().map(|a| &mut a.value))
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => exprs.extend(
                items
                    .iter_mut()
                    .chain(group_by.iter_mut())
                    .map(|i| &mut i.expr),
            ),
            PipeOperator::Join(j) => {
                self.factor(&mut j.relation, 0, None);
                if let JoinConstraint::On(e) = &mut j.constraint {
                    exprs.push(e);
                }
            }
            PipeOperator::OrderBy(items) => exprs.extend(items.iter_mut().map(|o| &mut o.expr)),
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    self.query(q, false);
                }
            }
            _ => {}
        }
        for e in exprs {
            self.visit(e, None, None, false);
        }
    }

    fn select_ctx(&mut self, s: &Select) -> Option<SelectCtx> {
        if s.from.is_empty() {
            return None;
        }
        let mut sources = Vec::new();
        let mut using = HashSet::new();
        for twj in &s.from {
            sources.push(self.source(&twj.relation));
            for j in &twj.joins {
                if j.natural {
                    return None;
                }
                if let JoinConstraint::Using(names) = &j.constraint {
                    using.extend(names.iter().map(|n| n.value.to_lowercase()));
                }
                sources.push(self.source(&j.relation));
            }
        }
        if sources.len() < 2 {
            return None;
        }
        if sources
            .iter()
            .any(|s| s.qualifier.is_none() || s.columns.is_none())
        {
            self.report.skipped_selects += 1;
            return None;
        }
        let names: Vec<String> = sources.iter().map(Source::name).collect();
        if names.iter().collect::<HashSet<_>>().len() != names.len() {
            return None;
        }
        let mut skip = using;
        skip.extend(names);
        for source in &sources {
            skip.extend(source.reserved.iter().cloned());
        }
        Some(SelectCtx {
            sources,
            skip,
            blocked: blocked_names(s),
        })
    }

    fn source(&self, f: &TableFactor) -> Source {
        match f {
            TableFactor::Table { name, alias, .. } => {
                let last = name.0.last();
                let base = name.base_name();
                let qualifier = alias.clone().or_else(|| {
                    Some(Ident {
                        value: base.clone(),
                        quoted: last.is_some_and(|i| i.quoted),
                    })
                });
                if name.parts().len() == 1 {
                    if let Some(columns) = self.find_cte(&base.to_lowercase()) {
                        return Source {
                            qualifier,
                            columns,
                            reserved: Vec::new(),
                        };
                    }
                }
                let columns = self
                    .catalog
                    .lookup(&name.dotted())
                    .filter(|cols| !cols.is_empty())
                    .map(|cols| cols.iter().map(|c| c.name.to_lowercase()).collect());
                Source {
                    qualifier,
                    columns,
                    reserved: Vec::new(),
                }
            }
            TableFactor::Derived {
                subquery,
                alias: Some(a),
                sample: None,
            } => Source {
                qualifier: Some(a.clone()),
                columns: output_names(subquery),
                reserved: Vec::new(),
            },
            TableFactor::Unnest {
                alias: Some(a),
                with_offset,
                ..
            } => {
                // UNNEST(xs) AS x: the alias names the element, so it is a column, not a qualifier
                let mut reserved = vec![a.value.to_lowercase()];
                if let Some(offset) = with_offset {
                    reserved.push(
                        offset
                            .as_ref()
                            .map_or_else(|| "offset".to_string(), |o| o.value.to_lowercase()),
                    );
                }
                Source {
                    qualifier: Some(a.clone()),
                    columns: Some(Vec::new()),
                    reserved,
                }
            }
            _ => Source::unknown(),
        }
    }

    fn select(&mut self, s: &mut Select, order_by: Option<&mut Vec<OrderByExpr>>, is_final: bool) {
        let ctx = self.select_ctx(s);
        let ctx = ctx.as_ref();
        let all = ctx.map_or(0, |c| c.sources.len());
        let value = Some(Place {
            clause: Clause::Value,
            readable: all,
        });
        let alias = Some(Place {
            clause: Clause::Alias,
            readable: all,
        });
        for item in &mut s.projection {
            match item {
                SelectItem::Expr { expr, .. } => self.visit(expr, value, ctx, false),
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    // BigQuery reads the names inside a star's EXCEPT and REPLACE bare
                    for r in &mut o.replace {
                        self.visit(&mut r.expr, None, None, false);
                    }
                }
            }
        }
        let mut index = 0;
        for twj in &mut s.from {
            self.factor(&mut twj.relation, index, ctx);
            index += 1;
            for j in &mut twj.joins {
                self.factor(&mut j.relation, index, ctx);
                if let JoinConstraint::On(e) = &mut j.constraint {
                    let place = Some(Place {
                        clause: Clause::Join,
                        readable: index + 1,
                    });
                    self.visit(e, place, ctx, false);
                }
                index += 1;
            }
        }
        if let Some(e) = &mut s.where_clause {
            self.visit(e, value, ctx, false);
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            for item in items {
                self.group_item(item, alias, ctx);
            }
        }
        for e in s.having.iter_mut().chain(s.qualify.iter_mut()) {
            self.visit(e, alias, ctx, false);
        }
        for w in &mut s.window {
            for e in &mut w.spec.partition_by {
                self.visit(e, alias, ctx, false);
            }
            for o in &mut w.spec.order_by {
                self.visit(&mut o.expr, alias, ctx, false);
            }
        }
        if let Some(order_by) = order_by {
            // the statement's final ORDER BY is left exactly as written
            let place = if is_final { None } else { alias };
            for o in order_by {
                self.visit(&mut o.expr, place, if is_final { None } else { ctx }, false);
            }
        }
    }

    fn group_item(
        &mut self,
        item: &mut GroupByItem,
        place: Option<Place>,
        ctx: Option<&SelectCtx>,
    ) {
        match item {
            GroupByItem::Expr(e) => self.visit(e, place, ctx, false),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    self.visit(e, place, ctx, false);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for i in items {
                    self.group_item(i, place, ctx);
                }
            }
            GroupByItem::Empty => {}
        }
    }

    fn factor(&mut self, f: &mut TableFactor, index: usize, ctx: Option<&SelectCtx>) {
        match f {
            TableFactor::Derived { subquery, .. } => self.query(subquery, false),
            TableFactor::Unnest { array, .. } => {
                // a joined UNNEST argument reads only the sources before it
                let place = (index > 0).then_some(Place {
                    clause: Clause::Join,
                    readable: index,
                });
                self.visit(array, place, ctx.filter(|_| index > 0), false);
            }
            TableFactor::TableFunction { function, .. } => {
                for arg in &mut function.args {
                    if let FunctionArg::Expr(e) = arg {
                        self.visit(e, None, None, false);
                    }
                }
            }
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&mut table.relation, 0, None);
                for j in &mut table.joins {
                    self.factor(&mut j.relation, 0, None);
                    if let JoinConstraint::On(e) = &mut j.constraint {
                        self.visit(e, None, None, false);
                    }
                }
            }
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => self.factor(table, 0, None),
            TableFactor::Table { system_time, .. } => {
                if let Some(e) = system_time {
                    self.visit(e, None, None, false);
                }
            }
        }
    }

    fn visit(
        &mut self,
        e: &mut Expr,
        place: Option<Place>,
        ctx: Option<&SelectCtx>,
        in_function: bool,
    ) {
        match e {
            Expr::Identifier(ident) => {
                if let (Some(place), Some(ctx)) = (place, ctx) {
                    if let Some(qualifier) = self.decide(ident, place, ctx, in_function) {
                        let column = ident.clone();
                        self.report.qualified.push(QualifiedColumn {
                            column: column.value.clone(),
                            qualifier: qualifier.value.clone(),
                        });
                        *e = Expr::CompoundIdentifier(vec![qualifier, column]);
                    }
                }
            }
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => self.query(q, false),
            Expr::InSubquery { expr, subquery, .. } => {
                self.visit(expr, place, ctx, false);
                self.query(subquery, false);
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                self.visit(expr, place, ctx, false);
                match patterns {
                    LikePatterns::List(list) => {
                        for x in list {
                            self.visit(x, place, ctx, false);
                        }
                    }
                    LikePatterns::Unnest(a) => self.visit(a, place, ctx, false),
                    LikePatterns::Subquery(q) => self.query(q, false),
                }
            }
            // a lambda's parameters and a WITH expression's variables shadow columns
            Expr::Lambda { .. } => {}
            Expr::ScalarWith { bindings, body } => {
                for (_, x) in bindings {
                    self.visit(x, None, None, false);
                }
                self.visit(body, None, None, false);
            }
            Expr::Function(f) => {
                for arg in &mut f.args {
                    if let FunctionArg::Expr(x) = arg {
                        self.visit(x, place, ctx, true);
                    }
                }
                if let Some(h) = &mut f.having {
                    self.visit(&mut h.expr, place, ctx, false);
                }
                for o in &mut f.order_by {
                    self.visit(&mut o.expr, place, ctx, false);
                }
                if let Some(l) = &mut f.limit {
                    self.visit(l, None, None, false);
                }
                if let Some(WindowType::Spec(spec)) = &mut f.over {
                    for x in &mut spec.partition_by {
                        self.visit(x, place, ctx, false);
                    }
                    for o in &mut spec.order_by {
                        self.visit(&mut o.expr, place, ctx, false);
                    }
                }
            }
            Expr::Extract {
                expr, time_zone, ..
            } => {
                // the part (YEAR, WEEK(MONDAY)) is not a column
                self.visit(expr, place, ctx, false);
                if let Some(tz) = time_zone {
                    self.visit(tz, place, ctx, false);
                }
            }
            other => {
                for child in children_mut(other) {
                    self.visit(child, place, ctx, false);
                }
            }
        }
    }

    fn decide(
        &mut self,
        ident: &Ident,
        place: Place,
        ctx: &SelectCtx,
        in_function: bool,
    ) -> Option<Ident> {
        let name = ident.value.to_lowercase();
        if ctx.skip.contains(&name) || crate::sqlx::dynamic(&ident.value) {
            return None;
        }
        if place.clause == Clause::Alias && ctx.blocked.contains(&name) {
            return None;
        }
        if in_function && DATE_PARTS.contains(&ident.value.to_ascii_uppercase().as_str()) {
            return None;
        }
        let owners: Vec<usize> = ctx
            .sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.columns.as_ref().is_some_and(|c| c.contains(&name)))
            .map(|(i, _)| i)
            .collect();
        let readable: Vec<usize> = owners
            .iter()
            .copied()
            .filter(|i| *i < place.readable)
            .collect();
        if readable.len() > 1 {
            let entry = AmbiguousColumn {
                column: ident.value.clone(),
                owners: readable.iter().map(|i| ctx.sources[*i].name()).collect(),
            };
            if !self.report.ambiguous.contains(&entry) {
                self.report.ambiguous.push(entry);
            }
            return None;
        }
        if owners.len() != 1 || owners[0] >= place.readable {
            return None;
        }
        ctx.sources[owners[0]]
            .qualifier
            .clone()
            .filter(|q| !crate::sqlx::dynamic(&q.value))
    }
}

/// Names that GROUP BY, HAVING, QUALIFY, ORDER BY and a named window may read as an output of the
/// select: every alias, every `* REPLACE` name, and the name of any item that is not a bare column.
fn blocked_names(s: &Select) -> HashSet<String> {
    let mut names = HashSet::new();
    for item in &s.projection {
        match item {
            SelectItem::Expr { alias: Some(a), .. } => {
                names.insert(a.value.to_lowercase());
            }
            SelectItem::Expr { expr, alias: None } => match expr.unnested() {
                Expr::CompoundIdentifier(parts) => {
                    if let Some(last) = parts.last() {
                        names.insert(last.value.to_lowercase());
                    }
                }
                Expr::FieldAccess { field, .. } => {
                    names.insert(field.value.to_lowercase());
                }
                _ => {}
            },
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                for r in &o.replace {
                    if let Some(a) = &r.alias {
                        names.insert(a.value.to_lowercase());
                    }
                }
            }
        }
    }
    names
}

/// The direct sub-expressions of an expression, mutably (subqueries handled by the caller).
fn children_mut(e: &mut Expr) -> Vec<&mut Expr> {
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default
        | Expr::Lambda { .. }
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::ScalarWith { .. }
        | Expr::Function(_)
        | Expr::Extract { .. }
        | Expr::InSubquery { .. }
        | Expr::LikeQuantified { .. } => vec![],
        Expr::Literal(Literal::Interval(i)) => vec![&mut i.value],
        Expr::Literal(_) => vec![],
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Nested(expr)
        | Expr::FieldAccess { expr, .. } => vec![expr],
        Expr::NamedArg { value, .. } => vec![value],
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            vec![left, right]
        }
        Expr::InList { expr, list, .. } => std::iter::once(&mut **expr)
            .chain(list.iter_mut())
            .collect(),
        Expr::InUnnest { expr, array, .. } => vec![expr, array],
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            let mut out: Vec<&mut Expr> = operand.iter_mut().map(|o| &mut **o).collect();
            for b in branches {
                out.push(&mut b.condition);
                out.push(&mut b.result);
            }
            out.extend(else_result.iter_mut().map(|e| &mut **e));
            out
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            let mut out = vec![&mut **expr];
            out.extend(format.iter_mut().map(|e| &mut **e));
            out.extend(time_zone.iter_mut().map(|e| &mut **e));
            out
        }
        Expr::Struct { fields, .. } => fields.iter_mut().map(|f| &mut f.expr).collect(),
        Expr::Tuple(items)
        | Expr::Array {
            elements: items, ..
        } => items.iter_mut().collect(),
        Expr::Subscript { expr, index, .. } => vec![expr, index],
    }
}
