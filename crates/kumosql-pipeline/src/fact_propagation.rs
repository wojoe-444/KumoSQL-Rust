//! From parsed queries and column lineage to [`kumosql_facts::propagation`] steps.
//!
//! `kumosql-facts` carries facts across [`Step`]s and knows nothing of SQL. This module reads a
//! query's syntax tree and its lineage ([`trace_query`]) and describes what the query does to
//! rows, one step per relational operation, naming each intermediate relation
//! (`model#s1`, `model#cte.name`, `model#b0`). [`plan_pipeline`] does so for every model of a
//! [`Pipeline`] and [`propagate_pipeline`] runs the propagator over the whole thing.
//!
//! # What is modeled
//!
//! * `SELECT` of plain columns (renames, aliases, `*` with `EXCEPT`) over a table, a CTE or a
//!   derived table, one output row per input row;
//! * `WHERE`: the conjuncts made of column and literal comparisons, `IS [NOT] NULL`, `IN` lists,
//!   `BETWEEN`, `IS [NOT] DISTINCT FROM`, `AND`/`OR`/`NOT` (anything else is left out and the
//!   filter marked incomplete); `HAVING` over grouping keys; `QUALIFY` and `LIMIT` as unknown
//!   sub-bags; `SELECT DISTINCT`;
//! * plain `GROUP BY` (columns, expressions, ordinals) and global aggregates;
//! * `UNION ALL` / `UNION DISTINCT` chains;
//! * joins become [`Step::Join`] over a relation that exposes every input column as
//!   `alias.column`. The `ON` condition is split into `=` keys, conjuncts over one side (a
//!   structured left or right condition) and an unmodeled residual; the join rule decides what
//!   survives coverage, fanout and null extension.
//!
//! Everything else (`INTERSECT`, `EXCEPT`, `ROLLUP`, `UNNEST`, pivots, table functions, pipe
//! syntax, recursive CTEs, time travel, `INSERT`/`MERGE`, incremental models, models with
//! pre/post operations or other writers, `*` over unknown columns) becomes an [`OpaqueStep`]:
//! facts stop and the report says why. Unknown over wrong.
//!
//! # Lineage as a gate
//!
//! The lineage tracer is the authority on whether a query is fully resolved. A model whose trace
//! has unresolved columns, an opaque `*`, or whose direct column chains disagree with the
//! tracer's sources for any output, is treated as opaque.
//!
//! This module reads queries and builds data. It performs no I/O, executes no SQL and contacts
//! nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use kumosql_facts::propagation::{
    ColumnBinding, FilterStep, GroupKey, GroupStep, JoinKind, JoinStep, OpaqueKind, OpaqueStep,
    ProjectStep, PropagationPlan, PropagationReport, Propagator, Step, UnionStep,
};
use kumosql_facts::{col, lit, Column, FactGraph, Predicate, Term, Value};
use kumosql_sql::ast::{self, *};
use kumosql_sql::printer::expr_to_sql;

use crate::lineage::{expr_address, trace_query, Catalog, TracedQuery, AGGREGATES};
use crate::pipeline::Pipeline;
use crate::types::{ColumnRef, ModelKind, Transform};

/// The steps one query was described by.
#[derive(Debug, Clone, Default)]
pub struct QueryPlan {
    /// The steps, in dependency order. The last one produces the query's output relation.
    pub steps: Vec<Step>,
    /// The output column names, when known.
    pub columns: Vec<String>,
    /// Why parts of the query are unmodeled (structure only).
    pub notes: Vec<String>,
}

/// The steps of a whole pipeline.
#[derive(Debug, Clone, Default)]
pub struct PipelinePlan {
    /// Every step of every modeled model, plus opaque steps for the rest.
    pub plan: PropagationPlan,
    /// Per model: why it is opaque, or notes about what was left out.
    pub notes: BTreeMap<String, Vec<String>>,
}

/// Describes `query` (producing relation `output`) as steps.
///
/// Table names resolve through `catalog` (the lineage catalog: model and source keys and their
/// columns). The lineage trace of the query gates the result: see the module documentation.
pub fn plan_query(output: &str, query: &Query, catalog: &dyn Catalog) -> QueryPlan {
    let mut planner = Planner::new(catalog);
    let columns = planner.plan_query(query, output, &Ctes::new());
    let mut plan = QueryPlan {
        steps: planner.steps,
        columns: columns.clone().unwrap_or_default(),
        notes: planner.notes,
    };
    // Lineage is the gate.
    match trace_query(query, catalog, None) {
        Err(_) => {
            plan = opaque_plan(
                output,
                query,
                catalog,
                "lineage trace timed out",
                OpaqueKind::UnknownLineage,
            )
        }
        Ok(traced) => {
            if let Some(problem) = lineage_problem(&traced, &planner.origin, output, &plan.columns)
            {
                plan = opaque_plan(output, query, catalog, &problem, OpaqueKind::UnknownLineage);
            }
        }
    }
    plan
}

fn opaque_plan(
    output: &str,
    query: &Query,
    catalog: &dyn Catalog,
    detail: &str,
    kind: OpaqueKind,
) -> QueryPlan {
    QueryPlan {
        steps: vec![Step::Opaque(OpaqueStep::new(
            tables_read(query, catalog),
            output,
            kind,
            detail,
        ))],
        columns: Vec::new(),
        notes: vec![detail.to_owned()],
    }
}

/// Reasons the trace does not support the plan, if any.
fn lineage_problem(
    traced: &TracedQuery,
    origin: &HashMap<String, HashMap<String, ColumnRef>>,
    output: &str,
    columns: &[String],
) -> Option<String> {
    if let Some(reason) = &traced.opaque {
        return Some(format!("lineage is opaque: {reason}"));
    }
    if !traced.unresolved.is_empty() {
        return Some("lineage has unresolved column references".to_owned());
    }
    if traced.function_calls > 0 || !traced.star_tables.is_empty() {
        return Some("lineage could not expand a table function or `*`".to_owned());
    }
    // Direct chains must agree with the tracer.
    let known = origin.get(output)?;
    for c in columns {
        let Some(mine) = known.get(c) else { continue };
        let Some(theirs) = traced.columns.iter().find(|t| t.name == *c) else {
            return Some(format!("lineage has no column `{c}`"));
        };
        let direct = matches!(theirs.transform, Transform::Passthrough | Transform::Rename);
        let same = theirs.sources.len() == 1
            && theirs.sources.iter().next().is_some_and(|s| {
                s.table.eq_ignore_ascii_case(&mine.table)
                    && s.column.eq_ignore_ascii_case(&mine.column)
                    && s.path.is_empty()
            });
        if !(direct && same) {
            return Some(format!(
                "lineage disagrees that output `{c}` is the column `{}` unchanged",
                mine.column
            ));
        }
    }
    None
}

/// Every table a query reads, resolved through the catalog where it can be.
fn tables_read(query: &Query, catalog: &dyn Catalog) -> Vec<String> {
    struct Tables(Vec<TableName>);
    impl Visitor for Tables {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table { name, .. } = factor {
                self.0.push(name.table_name());
            }
        }
    }
    let mut v = Tables(Vec::new());
    ast::walk_query(query, &mut v);
    let mut out: Vec<String> =
        v.0.iter()
            .map(|t| catalog.resolve(t).unwrap_or_else(|| t.dotted()))
            .collect();
    out.sort();
    out.dedup();
    out
}

// ------------------------------------------------------------------------ planner

type Ctes = HashMap<String, String>;

/// How a FROM item joins what precedes it: kind, constraint, `NATURAL`.
type JoinSpec<'a> = (ast::JoinKind, &'a JoinConstraint, bool);

struct Planner<'a> {
    catalog: &'a dyn Catalog,
    steps: Vec<Step>,
    notes: Vec<String>,
    columns_of: HashMap<String, Vec<String>>,
    /// relation -> column -> the base column it is, unchanged, through direct steps.
    origin: HashMap<String, HashMap<String, ColumnRef>>,
    counter: usize,
}

/// One table factor of a FROM clause as the planner sees it.
struct Source {
    qualifier: String,
    relation: String,
    columns: Option<Vec<String>>,
}

/// Column names visible after the FROM clause.
struct Scope {
    relation: String,
    /// (qualifier lowercase, name as the source spells it, name in `relation`)
    entries: Vec<(String, String, String)>,
    /// With one source whose columns are unknown, any unqualified name is that source's.
    open_qualifier: Option<String>,
}

impl Scope {
    fn resolve(&self, parts: &[String]) -> Option<String> {
        match parts {
            [name] => {
                let hits: Vec<&(String, String, String)> = self
                    .entries
                    .iter()
                    .filter(|(_, n, _)| n.eq_ignore_ascii_case(name))
                    .collect();
                match hits.as_slice() {
                    [one] => Some(one.2.clone()),
                    [] if self.open_qualifier.is_some() => Some(name.clone()),
                    _ => None,
                }
            }
            [q, name] => {
                let q = q.to_ascii_lowercase();
                let hits: Vec<&(String, String, String)> = self
                    .entries
                    .iter()
                    .filter(|(eq, n, _)| *eq == q && n.eq_ignore_ascii_case(name))
                    .collect();
                match hits.as_slice() {
                    [one] => Some(one.2.clone()),
                    [] if self.open_qualifier.as_deref() == Some(q.as_str()) => Some(name.clone()),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

fn ident_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr.unnested() {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(p) => Some(p.iter().map(|i| i.value.clone()).collect()),
        _ => None,
    }
}

impl<'a> Planner<'a> {
    fn new(catalog: &'a dyn Catalog) -> Self {
        Planner {
            catalog,
            steps: Vec::new(),
            notes: Vec::new(),
            columns_of: HashMap::new(),
            origin: HashMap::new(),
            counter: 0,
        }
    }

    fn temp(&mut self, out: &str, tag: &str) -> String {
        self.counter += 1;
        format!("{out}#{tag}{}", self.counter)
    }

    fn opaque(
        &mut self,
        inputs: Vec<String>,
        out: &str,
        kind: OpaqueKind,
        detail: &str,
    ) -> Option<Vec<String>> {
        self.notes.push(detail.to_owned());
        self.steps
            .push(Step::Opaque(OpaqueStep::new(inputs, out, kind, detail)));
        None
    }

    fn opaque_query(&mut self, q: &ast::Query, out: &str, detail: &str) -> Option<Vec<String>> {
        let inputs = tables_read(q, self.catalog);
        self.opaque(inputs, out, OpaqueKind::Unmodeled, detail)
    }

    // ---------------------------------------------------------------- queries

    fn plan_query(&mut self, q: &ast::Query, out: &str, outer: &Ctes) -> Option<Vec<String>> {
        if !q.pipes.is_empty() {
            return self.opaque_query(q, out, "pipe syntax");
        }
        let mut ctes = outer.clone();
        if let Some(with) = &q.with {
            if with.recursive {
                return self.opaque_query(q, out, "recursive CTE");
            }
            for cte in &with.ctes {
                let name = cte.name.value.to_ascii_lowercase();
                let rel = format!("{out}#cte.{name}");
                let cols = self.plan_query(&cte.query, &rel, &ctes);
                if let Some(cols) = cols {
                    self.columns_of.insert(rel.clone(), cols);
                }
                ctes.insert(name, rel);
            }
        }
        if q.limit.is_some() {
            let body_rel = self.temp(out, "limit_in");
            let cols = self.plan_body(&q.body, &body_rel, &ctes)?;
            self.columns_of.insert(body_rel.clone(), cols.clone());
            self.copy_origin(&body_rel, out);
            self.steps
                .push(Step::Filter(FilterStep::subset(body_rel, out)));
            return Some(cols);
        }
        self.plan_body(&q.body, out, &ctes)
    }

    fn copy_origin(&mut self, from: &str, to: &str) {
        if let Some(o) = self.origin.get(from).cloned() {
            self.origin.insert(to.to_owned(), o);
        }
    }

    fn plan_body(&mut self, body: &SetExpr, out: &str, ctes: &Ctes) -> Option<Vec<String>> {
        match body {
            SetExpr::Select(s) => self.plan_select(s, out, ctes),
            SetExpr::Query(q) => self.plan_query(q, out, ctes),
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier,
                mode: None,
                corresponding: None,
                ..
            } if matches!(quantifier, SetQuantifier::All | SetQuantifier::Distinct) => {
                self.plan_union(body, *quantifier, out, ctes)
            }
            SetExpr::SetOperation { op, .. } => {
                let mut tables = Vec::new();
                let probe = ast::Query::from_body(body.clone());
                tables.extend(tables_read(&probe, self.catalog));
                self.opaque(
                    tables,
                    out,
                    OpaqueKind::Unmodeled,
                    &format!("{} is not modeled", op.keyword()),
                )
            }
            SetExpr::From(_) => {
                let probe = ast::Query::from_body(body.clone());
                self.opaque_query(&probe, out, "pipe syntax")
            }
        }
    }

    fn plan_union(
        &mut self,
        body: &SetExpr,
        quantifier: SetQuantifier,
        out: &str,
        ctes: &Ctes,
    ) -> Option<Vec<String>> {
        let mut leaves: Vec<&SetExpr> = Vec::new();
        flatten_union(body, quantifier, &mut leaves);
        let mut branches: Vec<(String, Vec<String>)> = Vec::new();
        let mut failed = false;
        for (i, leaf) in leaves.iter().enumerate() {
            let rel = format!("{out}#b{i}");
            match self.plan_body(leaf, &rel, ctes) {
                Some(cols) => {
                    self.columns_of.insert(rel.clone(), cols.clone());
                    branches.push((rel, cols));
                }
                None => {
                    failed = true;
                    branches.push((rel, Vec::new()));
                }
            }
        }
        let arity = branches.first().map(|b| b.1.len()).unwrap_or(0);
        if failed || arity == 0 || branches.iter().any(|b| b.1.len() != arity) {
            let inputs = branches.iter().map(|b| b.0.clone()).collect();
            return self.opaque(
                inputs,
                out,
                OpaqueKind::Unmodeled,
                "a union branch is opaque or the branches differ in width",
            );
        }
        let columns = branches[0].1.clone();
        let mut step = UnionStep::new(out, columns.clone());
        for (rel, cols) in &branches {
            step = step.branch(rel.clone(), cols.clone());
        }
        if quantifier == SetQuantifier::Distinct {
            step = step.distinct();
        }
        self.steps.push(Step::Union(step));
        Some(columns)
    }

    // ---------------------------------------------------------------- select

    fn plan_select(&mut self, s: &Select, out: &str, ctes: &Ctes) -> Option<Vec<String>> {
        let probe = ast::Query::from_select(s.clone());
        if s.select_as.is_some() {
            return self.opaque_query(&probe, out, "SELECT AS STRUCT/VALUE");
        }
        if s.from.is_empty() {
            return self.opaque(Vec::new(), out, OpaqueKind::Unmodeled, "no FROM clause");
        }
        let scope = self.plan_from(s, out, ctes, &probe)?;
        let mut current = scope.relation.clone();

        // WHERE
        if let Some(w) = &s.where_clause {
            let (predicate, complete) =
                predicate_of(w, &|e| ident_parts(e).and_then(|p| scope.resolve(&p)));
            let next = self.temp(out, "where");
            self.copy_origin(&current, &next);
            self.copy_columns(&current, &next);
            let mut f = FilterStep::where_clause(current.clone(), next.clone(), predicate);
            if !complete {
                f = f.incomplete();
                self.notes
                    .push("WHERE has conditions the rules do not model".to_owned());
            }
            self.steps.push(Step::Filter(f));
            current = next;
        }
        if s.qualify.is_some() {
            let next = self.temp(out, "qualify");
            self.copy_origin(&current, &next);
            self.copy_columns(&current, &next);
            self.steps.push(Step::Filter(FilterStep::subset(
                current.clone(),
                next.clone(),
            )));
            current = next;
        }

        // select list
        let items = self.select_items(s, &scope, out, &probe)?;
        let names: Vec<String> = items.iter().map(|i| i.output.clone()).collect();
        let mut seen = HashSet::new();
        if !names.iter().all(|n| seen.insert(n.to_ascii_lowercase())) {
            return self.opaque_query(&probe, out, "duplicate output column names");
        }

        let aggregated = items.iter().any(|i| i.aggregate) || s.having.is_some();
        let grouped = s.group_by.is_some() || aggregated;
        let stage_out = |this: &mut Self, last: bool| -> String {
            if last {
                out.to_owned()
            } else {
                this.temp(out, "s")
            }
        };
        let after_group = s.having.is_some() || s.distinct;
        if grouped {
            let keys = match &s.group_by {
                None => Vec::new(),
                Some(GroupBy::Items(items_ast)) => {
                    let mut keys = Vec::new();
                    for g in items_ast {
                        match g {
                            GroupByItem::Expr(e) => keys.push(e.clone()),
                            _ => {
                                return self.opaque_query(
                                    &probe,
                                    out,
                                    "ROLLUP, CUBE or GROUPING SETS",
                                );
                            }
                        }
                    }
                    keys
                }
                Some(GroupBy::All) => {
                    return self.opaque_query(&probe, out, "GROUP BY ALL");
                }
            };
            let target = stage_out(self, !after_group);
            let mut step = GroupStep::new(current.clone(), target.clone());
            let mut key_outputs: Vec<(String, String)> = Vec::new(); // (input column, output)
            let mut used: HashSet<usize> = HashSet::new();
            for k in &keys {
                let key_expr = ordinal(k, &items).map(|i| &items[i].expr_ast).unwrap_or(k);
                let source = ident_parts(key_expr).and_then(|p| scope.resolve(&p));
                // the select item that carries this key
                let carrier = items.iter().enumerate().find(|(i, it)| {
                    !used.contains(i)
                        && match (&it.kind, &source) {
                            (ItemKind::Column(c), Some(s)) => c.eq_ignore_ascii_case(s),
                            (ItemKind::Expr, None) => it.expr_ast == *key_expr,
                            _ => false,
                        }
                });
                match (carrier, source) {
                    (Some((i, it)), Some(src)) => {
                        used.insert(i);
                        key_outputs.push((src.clone(), it.output.clone()));
                        step = step.key(GroupKey::column(src, it.output.clone()));
                    }
                    (Some((i, it)), None) => {
                        used.insert(i);
                        step = step.key(GroupKey::expression(it.output.clone()));
                    }
                    (None, src) => {
                        step = step.key(GroupKey::hidden(src.map(Column::new)));
                    }
                }
            }
            for (i, it) in items.iter().enumerate() {
                if !used.contains(&i) {
                    step = step.aggregate(it.output.clone());
                }
            }
            let mut origins = HashMap::new();
            for (src, o) in &key_outputs {
                if let Some(ob) = self.origin.get(&current).and_then(|m| m.get(src)) {
                    origins.insert(o.clone(), ob.clone());
                }
            }
            self.origin.insert(target.clone(), origins);
            self.columns_of.insert(target.clone(), names.clone());
            self.steps.push(Step::Group(step));
            current = target;

            if let Some(h) = &s.having {
                let by_input: HashMap<String, String> = key_outputs.iter().cloned().collect();
                let (predicate, _) = predicate_of(h, &|e| {
                    ident_parts(e)
                        .and_then(|p| scope.resolve(&p))
                        .and_then(|c| by_input.get(&c).cloned())
                });
                let target = stage_out(self, !s.distinct);
                self.copy_origin(&current, &target);
                self.columns_of.insert(target.clone(), names.clone());
                // A HAVING condition is only partly modeled (keys), never exact.
                self.steps.push(Step::Filter(
                    FilterStep::where_clause(current.clone(), target.clone(), predicate)
                        .incomplete(),
                ));
                current = target;
            }
        } else {
            let target = stage_out(self, !s.distinct);
            let mut step = ProjectStep::new(current.clone(), target.clone());
            let mut origins = HashMap::new();
            for it in &items {
                match &it.kind {
                    ItemKind::Column(src) => {
                        step.columns
                            .push(ColumnBinding::direct(it.output.clone(), src.clone()));
                        if let Some(o) = self.origin.get(&current).and_then(|m| m.get(src)) {
                            origins.insert(it.output.clone(), o.clone());
                        }
                    }
                    ItemKind::Expr => step.columns.push(ColumnBinding::opaque(
                        it.output.clone(),
                        "expression",
                        it.reads.clone(),
                    )),
                }
            }
            self.origin.insert(target.clone(), origins);
            self.columns_of.insert(target.clone(), names.clone());
            self.steps.push(Step::Project(step));
            current = target;
        }

        if s.distinct {
            self.copy_origin(&current, out);
            self.columns_of.insert(out.to_owned(), names.clone());
            self.steps.push(Step::Filter(
                FilterStep::subset(current, out).distinct_over(names.clone()),
            ));
        }
        self.columns_of.insert(out.to_owned(), names.clone());
        Some(names)
    }

    fn copy_columns(&mut self, from: &str, to: &str) {
        if let Some(c) = self.columns_of.get(from).cloned() {
            self.columns_of.insert(to.to_owned(), c);
        }
    }

    // ---------------------------------------------------------------- FROM

    fn source(
        &mut self,
        factor: &TableFactor,
        out: &str,
        ctes: &Ctes,
        probe: &ast::Query,
    ) -> Option<Source> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let parts = name.parts();
                let qualifier = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| parts.last().cloned().unwrap_or_default())
                    .to_ascii_lowercase();
                if let [single] = parts.as_slice() {
                    if let Some(rel) = ctes.get(&single.to_ascii_lowercase()) {
                        let columns = self.columns_of.get(rel).cloned();
                        if columns.is_none() {
                            self.opaque_query(probe, out, "a CTE is opaque");
                            return None;
                        }
                        return Some(Source {
                            qualifier,
                            relation: rel.clone(),
                            columns,
                        });
                    }
                }
                let table = name.table_name();
                if crate::lineage::is_template_token(&table.name) {
                    self.opaque_query(probe, out, "a masked table reference");
                    return None;
                }
                let key = self
                    .catalog
                    .resolve(&table)
                    .unwrap_or_else(|| table.dotted());
                let columns = self.catalog.columns(&key);
                if let Some(cols) = &columns {
                    let origins = cols
                        .iter()
                        .map(|c| (c.clone(), ColumnRef::new(key.clone(), c.clone())))
                        .collect();
                    self.origin.entry(key.clone()).or_insert(origins);
                    self.columns_of
                        .entry(key.clone())
                        .or_insert_with(|| cols.clone());
                }
                Some(Source {
                    qualifier,
                    relation: key,
                    columns,
                })
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } => {
                let rel = self.temp(out, "from");
                let cols = self.plan_query(subquery, &rel, ctes);
                let cols = match cols {
                    Some(c) => c,
                    None => {
                        self.opaque_query(probe, out, "a derived table is opaque");
                        return None;
                    }
                };
                self.columns_of.insert(rel.clone(), cols.clone());
                Some(Source {
                    qualifier: alias
                        .as_ref()
                        .map(|a| a.value.to_ascii_lowercase())
                        .unwrap_or_default(),
                    relation: rel,
                    columns: Some(cols),
                })
            }
            _ => {
                self.opaque_query(
                    probe,
                    out,
                    "UNNEST, pivot, table function, sample or time travel in FROM",
                );
                None
            }
        }
    }

    fn plan_from(
        &mut self,
        s: &Select,
        out: &str,
        ctes: &Ctes,
        probe: &ast::Query,
    ) -> Option<Scope> {
        if s.from.len() == 1 && s.from[0].joins.is_empty() {
            let src = self.source(&s.from[0].relation, out, ctes, probe)?;
            let entries = src
                .columns
                .iter()
                .flatten()
                .map(|c| (src.qualifier.clone(), c.clone(), c.clone()))
                .collect();
            return Some(Scope {
                relation: src.relation.clone(),
                entries,
                open_qualifier: src.columns.is_none().then(|| src.qualifier.clone()),
            });
        }
        // Joins: every input must have known columns; the joined relation exposes them as
        // `qualifier.column`.
        let mut flat: Vec<(Option<JoinSpec<'_>>, Source)> = Vec::new();
        for (i, twj) in s.from.iter().enumerate() {
            let first = self.source(&twj.relation, out, ctes, probe)?;
            flat.push((
                if i == 0 {
                    None
                } else {
                    Some((ast::JoinKind::Cross, &JoinConstraint::None, false))
                },
                first,
            ));
            for j in &twj.joins {
                let src = self.source(&j.relation, out, ctes, probe)?;
                flat.push((Some((j.kind, &j.constraint, j.natural)), src));
            }
        }
        let mut qualifiers = HashSet::new();
        for (_, src) in &flat {
            if src.qualifier.is_empty()
                || !qualifiers.insert(src.qualifier.clone())
                || src.columns.is_none()
            {
                self.opaque_query(
                    probe,
                    out,
                    "a join input has no unique alias or unknown columns",
                );
                return None;
            }
        }
        let mut iter = flat.into_iter();
        let (_, first) = iter.next()?;
        let mut left_rel = first.relation.clone();
        let mut left_names: Vec<(String, String, String)> = first
            .columns
            .iter()
            .flatten()
            .map(|c| {
                (
                    first.qualifier.clone(),
                    c.clone(),
                    format!("{}.{}", first.qualifier, c),
                )
            })
            .collect();
        let mut left_is_raw = Some(first);
        for (join, right) in iter {
            let (kind, constraint, natural) = join?;
            if natural {
                self.opaque_query(probe, out, "NATURAL JOIN");
                return None;
            }
            let joined = self.temp(out, "join");
            let right_cols = right.columns.clone().unwrap_or_default();
            let jk = match (kind, constraint) {
                (ast::JoinKind::Inner, JoinConstraint::None) | (ast::JoinKind::Cross, _) => {
                    JoinKind::Cross
                }
                (ast::JoinKind::Inner, _) => JoinKind::Inner,
                (ast::JoinKind::Left, _) => JoinKind::Left,
                (ast::JoinKind::Right, _) => JoinKind::Right,
                (ast::JoinKind::Full, _) => JoinKind::Full,
            };
            let mut step =
                JoinStep::new(joined.clone(), jk, left_rel.clone(), right.relation.clone());
            // left columns
            if let Some(raw) = &left_is_raw {
                for c in raw.columns.iter().flatten() {
                    step = step.left_column(format!("{}.{}", raw.qualifier, c), c.clone());
                }
            } else {
                for (_, _, n) in &left_names {
                    step = step.left_column(n.clone(), n.clone());
                }
            }
            for c in &right_cols {
                step = step.right_column(format!("{}.{}", right.qualifier, c), c.clone());
            }
            // condition
            let right_entries: Vec<(String, String, String)> = right_cols
                .iter()
                .map(|c| (right.qualifier.clone(), c.clone(), c.clone()))
                .collect();
            let (mut residual, mut keys) = (Vec::new(), Vec::new());
            let (mut left_conds, mut right_conds): (Vec<Predicate>, Vec<Predicate>) =
                (Vec::new(), Vec::new());
            let left_for_keys: Vec<(String, String, String)> = if let Some(raw) = &left_is_raw {
                raw.columns
                    .iter()
                    .flatten()
                    .map(|c| (raw.qualifier.clone(), c.clone(), c.clone()))
                    .collect()
            } else {
                left_names.clone()
            };
            let resolve_side = |parts: &[String]| -> Option<(bool, String)> {
                let find = |entries: &[(String, String, String)]| -> Vec<String> {
                    entries
                        .iter()
                        .filter(|(q, n, _)| match parts {
                            [name] => n.eq_ignore_ascii_case(name),
                            [qual, name] => {
                                *q == qual.to_ascii_lowercase() && n.eq_ignore_ascii_case(name)
                            }
                            _ => false,
                        })
                        .map(|(_, _, rel_name)| rel_name.clone())
                        .collect()
                };
                let (l, r) = (find(&left_for_keys), find(&right_entries));
                match (l.as_slice(), r.as_slice()) {
                    ([one], []) => Some((true, one.clone())),
                    ([], [one]) => Some((false, one.clone())),
                    _ => None,
                }
            };
            match constraint {
                JoinConstraint::On(e) => {
                    for c in conjunct_exprs(e) {
                        let pair = match c.unnested() {
                            Expr::BinaryOp {
                                left,
                                op: BinaryOperator::Eq,
                                right,
                            } => {
                                match (
                                    ident_parts(left).and_then(|p| resolve_side(&p)),
                                    ident_parts(right).and_then(|p| resolve_side(&p)),
                                ) {
                                    (Some((true, l)), Some((false, r)))
                                    | (Some((false, r)), Some((true, l))) => Some((l, r)),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        match pair {
                            Some((l, r)) => keys.push((l, r)),
                            None => {
                                // A conjunct over one side's columns only becomes a structured
                                // side condition; anything else stays an unmodeled residual.
                                let side_only = |want_left: bool| {
                                    to_predicate(c, &|e| {
                                        ident_parts(e)
                                            .and_then(|p| resolve_side(&p))
                                            .filter(|(is_left, _)| *is_left == want_left)
                                            .map(|(_, name)| name)
                                    })
                                };
                                if let Some(p) = side_only(true) {
                                    left_conds.push(p);
                                } else if let Some(p) = side_only(false) {
                                    right_conds.push(p);
                                } else {
                                    residual.push(expr_to_sql(c));
                                }
                            }
                        }
                    }
                }
                JoinConstraint::Using(cols) => {
                    for c in cols {
                        let l = left_for_keys
                            .iter()
                            .find(|(_, n, _)| n.eq_ignore_ascii_case(&c.value));
                        let r = right_entries
                            .iter()
                            .find(|(_, n, _)| n.eq_ignore_ascii_case(&c.value));
                        match (l, r) {
                            (Some(l), Some(r)) => keys.push((l.2.clone(), r.2.clone())),
                            _ => residual.push(format!("USING({})", c.value)),
                        }
                    }
                }
                JoinConstraint::None => {}
            }
            for (l, r) in keys {
                step = step.on(l, r);
            }
            for p in left_conds {
                step = step.with_left_condition(p);
            }
            for p in right_conds {
                step = step.with_right_condition(p);
            }
            if !residual.is_empty() {
                step = step.with_residual(residual.join(" AND "));
            }
            self.steps.push(Step::Join(step));
            left_names.extend(right_cols.iter().map(|c| {
                (
                    right.qualifier.clone(),
                    c.clone(),
                    format!("{}.{}", right.qualifier, c),
                )
            }));
            let all_names: Vec<String> = left_names.iter().map(|(_, _, n)| n.clone()).collect();
            self.columns_of.insert(joined.clone(), all_names);
            self.origin.insert(joined.clone(), HashMap::new());
            left_rel = joined;
            left_is_raw = None;
        }
        Some(Scope {
            relation: left_rel,
            entries: left_names,
            open_qualifier: None,
        })
    }

    // ---------------------------------------------------------------- select list

    fn select_items(
        &mut self,
        s: &Select,
        scope: &Scope,
        out: &str,
        probe: &ast::Query,
    ) -> Option<Vec<Item>> {
        let mut items: Vec<Item> = Vec::new();
        let inside = subquery_expr_addresses(s);
        for (idx, item) in s.projection.iter().enumerate() {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let output = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| expr.implicit_name())
                        .unwrap_or_else(|| format!("f{idx}_"));
                    let direct = ident_parts(expr).and_then(|p| scope.resolve(&p));
                    let (reads, aggregate) = expr_facts(expr, scope, &inside);
                    items.push(match direct {
                        Some(c) => Item {
                            output,
                            kind: ItemKind::Column(c),
                            reads,
                            aggregate: false,
                            expr_ast: expr.unnested().clone(),
                        },
                        None => Item {
                            output,
                            kind: ItemKind::Expr,
                            reads,
                            aggregate,
                            expr_ast: expr.unnested().clone(),
                        },
                    });
                }
                SelectItem::Wildcard(opts) => {
                    if scope.open_qualifier.is_some() {
                        self.opaque_query(probe, out, "`*` over a table with unknown columns");
                        return None;
                    }
                    for (_, name, rel_name) in &scope.entries {
                        wildcard_item(&mut items, name, rel_name, opts);
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let q = match ident_parts(qualifier).as_deref() {
                        Some([q]) => q.to_ascii_lowercase(),
                        _ => {
                            self.opaque_query(probe, out, "`.*` over a struct");
                            return None;
                        }
                    };
                    if scope.open_qualifier.is_some() {
                        self.opaque_query(probe, out, "`*` over a table with unknown columns");
                        return None;
                    }
                    for (eq, name, rel_name) in &scope.entries {
                        if *eq == q {
                            wildcard_item(&mut items, name, rel_name, options);
                        }
                    }
                }
            }
        }
        Some(items)
    }
}

fn wildcard_item(items: &mut Vec<Item>, name: &str, rel_name: &str, opts: &WildcardOptions) {
    if opts
        .except
        .iter()
        .any(|e| e.value.eq_ignore_ascii_case(name))
    {
        return;
    }
    if let Some(r) = opts.replace.iter().find(|r| {
        r.alias
            .as_ref()
            .is_some_and(|a| a.value.eq_ignore_ascii_case(name))
    }) {
        items.push(Item {
            output: name.to_owned(),
            kind: ItemKind::Expr,
            reads: vec![Column::new(rel_name)],
            aggregate: false,
            expr_ast: r.expr.clone(),
        });
        return;
    }
    items.push(Item {
        output: name.to_owned(),
        kind: ItemKind::Column(rel_name.to_owned()),
        reads: Vec::new(),
        aggregate: false,
        expr_ast: Expr::Identifier(Ident::new(name)),
    });
}

struct Item {
    output: String,
    kind: ItemKind,
    reads: Vec<Column>,
    aggregate: bool,
    expr_ast: Expr,
}

enum ItemKind {
    /// The named column of the FROM relation, unchanged.
    Column(String),
    /// Anything else.
    Expr,
}

/// The select item a `GROUP BY 2` ordinal points at.
fn ordinal(expr: &Expr, items: &[Item]) -> Option<usize> {
    if let Expr::Literal(Literal::Int(n)) = expr.unnested() {
        let n: usize = n.parse().ok()?;
        if (1..=items.len()).contains(&n) {
            return Some(n - 1);
        }
    }
    None
}

fn flatten_union<'a>(body: &'a SetExpr, quantifier: SetQuantifier, out: &mut Vec<&'a SetExpr>) {
    match body {
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier: q,
            mode: None,
            corresponding: None,
            left,
            right,
        } if *q == quantifier => {
            flatten_union(left, quantifier, out);
            flatten_union(right, quantifier, out);
        }
        other => out.push(other),
    }
}

/// Addresses of every expression inside a subquery of the select, so an aggregate there is not
/// mistaken for one of the select itself.
fn subquery_expr_addresses(s: &Select) -> HashSet<usize> {
    struct Inner(HashSet<usize>);
    impl Visitor for Inner {
        fn visit_expr(&mut self, e: &Expr) {
            self.0.insert(expr_address(e));
        }
    }
    struct Outer(HashSet<usize>);
    impl Visitor for Outer {
        fn visit_query(&mut self, q: &ast::Query) {
            let mut inner = Inner(HashSet::new());
            ast::walk_query(q, &mut inner);
            self.0.extend(inner.0);
        }
    }
    let mut v = Outer(HashSet::new());
    ast::walk_select(s, &mut v);
    v.0
}

/// The columns an expression reads (resolved names) and whether it contains an aggregate call
/// that is not inside a subquery or a window.
fn expr_facts(expr: &Expr, scope: &Scope, inside: &HashSet<usize>) -> (Vec<Column>, bool) {
    struct V<'a> {
        scope: &'a Scope,
        inside: &'a HashSet<usize>,
        reads: BTreeSet<String>,
        aggregate: bool,
    }
    impl Visitor for V<'_> {
        fn visit_expr(&mut self, e: &Expr) {
            match e {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                    if let Some(c) = ident_parts(e).and_then(|p| self.scope.resolve(&p)) {
                        self.reads.insert(c);
                    }
                }
                Expr::Function(f)
                    if f.over.is_none() && !self.inside.contains(&expr_address(e)) =>
                {
                    let name = f.upper_name();
                    let name = name.strip_prefix("SAFE.").unwrap_or(&name);
                    if AGGREGATES.contains(&name) {
                        self.aggregate = true;
                    }
                }
                _ => {}
            }
        }
    }
    let mut v = V {
        scope,
        inside,
        reads: BTreeSet::new(),
        aggregate: false,
    };
    ast::walk_expr(expr, &mut v);
    (v.reads.into_iter().map(Column::new).collect(), v.aggregate)
}

// ------------------------------------------------------------------------ predicates

fn conjunct_exprs(e: &Expr) -> Vec<&Expr> {
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut v = conjunct_exprs(left);
            v.extend(conjunct_exprs(right));
            v
        }
        other => vec![other],
    }
}

/// The modeled part of a `WHERE`/`HAVING` condition and whether it is all of it.
fn predicate_of(e: &Expr, resolve: &dyn Fn(&Expr) -> Option<String>) -> (Predicate, bool) {
    let mut parts = Vec::new();
    let mut complete = true;
    for c in conjunct_exprs(e) {
        match to_predicate(c, resolve) {
            Some(p) => parts.push(p),
            None => complete = false,
        }
    }
    (
        match parts.len() {
            0 => Predicate::True,
            1 => parts.remove(0),
            _ => Predicate::all(parts),
        },
        complete,
    )
}

fn to_term(e: &Expr, resolve: &dyn Fn(&Expr) -> Option<String>) -> Option<Term> {
    match e.unnested() {
        Expr::Literal(Literal::Null) => Some(lit(Value::Null)),
        Expr::Literal(Literal::Bool(b)) => Some(lit(*b)),
        Expr::Literal(Literal::Int(n)) => n.parse::<i64>().ok().map(lit),
        Expr::Literal(Literal::String(s)) => Some(lit(s.value.clone())),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.unnested() {
            Expr::Literal(Literal::Int(n)) => {
                n.parse::<i64>().ok().and_then(|n| n.checked_neg()).map(lit)
            }
            _ => None,
        },
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => resolve(e).map(col),
        _ => None,
    }
}

fn to_column_term(e: &Expr, resolve: &dyn Fn(&Expr) -> Option<String>) -> Option<Term> {
    match e.unnested() {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => resolve(e).map(col),
        _ => None,
    }
}

fn to_predicate(e: &Expr, resolve: &dyn Fn(&Expr) -> Option<String>) -> Option<Predicate> {
    match e.unnested() {
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => Some(Predicate::all([
                to_predicate(left, resolve)?,
                to_predicate(right, resolve)?,
            ])),
            BinaryOperator::Or => Some(Predicate::any([
                to_predicate(left, resolve)?,
                to_predicate(right, resolve)?,
            ])),
            BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq => {
                let (l, r) = (to_term(left, resolve)?, to_term(right, resolve)?);
                Some(match op {
                    BinaryOperator::Eq => Predicate::eq(l, r),
                    BinaryOperator::NotEq => Predicate::ne(l, r),
                    BinaryOperator::Lt => Predicate::lt(l, r),
                    BinaryOperator::LtEq => Predicate::le(l, r),
                    BinaryOperator::Gt => Predicate::gt(l, r),
                    _ => Predicate::ge(l, r),
                })
            }
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Some(to_predicate(expr, resolve)?.negate()),
        Expr::IsNull { expr, negated } => {
            let p = Predicate::is_null(to_column_term(expr, resolve)?);
            Some(if *negated { p.negate() } else { p })
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let (l, r) = (to_term(left, resolve)?, to_term(right, resolve)?);
            Some(if *negated {
                Predicate::not_distinct(l, r)
            } else {
                Predicate::distinct(l, r)
            })
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let term = to_column_term(expr, resolve)?;
            let mut values = Vec::new();
            for item in list {
                match to_term(item, resolve)? {
                    Term::Value { value } => values.push(value),
                    Term::Column { .. } => return None,
                }
            }
            if values.is_empty() {
                return None;
            }
            let p = Predicate::in_list(term, values);
            Some(if *negated { p.negate() } else { p })
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            let t = to_term(expr, resolve)?;
            let p = Predicate::all([
                Predicate::ge(t.clone(), to_term(low, resolve)?),
                Predicate::le(t, to_term(high, resolve)?),
            ]);
            Some(if *negated { p.negate() } else { p })
        }
        _ => None,
    }
}

// ------------------------------------------------------------------------ pipelines

/// Describes every model of `pipeline` as steps.
///
/// Models that are declarations, assertions or tests get no step: facts about them are
/// assumptions. An incremental model, a model of a computed type, one with pre/post operations or
/// written by other statements, and one whose query could not be read is an opaque step.
pub fn plan_pipeline(pipeline: &Pipeline) -> PipelinePlan {
    let schema = crate::analysis::known_schema(pipeline);
    let catalog = crate::analysis::SchemaCatalog {
        pipeline,
        schema: &schema,
    };
    let foreign: BTreeSet<String> = pipeline
        .table_writes()
        .into_iter()
        .flat_map(|(writer, tables)| tables.into_iter().filter(move |t| *t != writer))
        .collect();
    let mut out = PipelinePlan::default();
    for (key, model) in &pipeline.models {
        let upstream: Vec<String> = pipeline
            .upstream()
            .get(key)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let opaque = |kind: OpaqueKind, detail: &str, out: &mut PipelinePlan| {
            out.plan.push(OpaqueStep::new(
                upstream.clone(),
                key.as_str(),
                kind,
                detail,
            ));
            out.notes
                .entry(key.clone())
                .or_default()
                .push(detail.to_owned());
        };
        match model.kind {
            ModelKind::Declaration
            | ModelKind::Assertion
            | ModelKind::Test
            | ModelKind::Operations => continue,
            ModelKind::Incremental => {
                opaque(
                    OpaqueKind::Incremental,
                    "incremental model: rows depend on earlier runs",
                    &mut out,
                );
                continue;
            }
            ModelKind::Unknown => {
                opaque(
                    OpaqueKind::Unmodeled,
                    "the model type is computed",
                    &mut out,
                );
                continue;
            }
            ModelKind::Table | ModelKind::View | ModelKind::MaterializedView | ModelKind::Sql => {}
        }
        if !model.pre_operations.is_empty() || !model.post_operations.is_empty() {
            opaque(
                OpaqueKind::Unmodeled,
                "pre/post operations can change the rows",
                &mut out,
            );
            continue;
        }
        if foreign.contains(key) {
            opaque(
                OpaqueKind::Unmodeled,
                "other statements also write this table",
                &mut out,
            );
            continue;
        }
        if pipeline.cyclic_models().contains(key) {
            // The driver would skip it anyway; make the reason explicit.
            out.notes
                .entry(key.clone())
                .or_default()
                .push("part of a dependency cycle".to_owned());
        }
        let Some(query) = pipeline.model_query(key) else {
            opaque(
                OpaqueKind::UnknownLineage,
                "the query could not be read",
                &mut out,
            );
            continue;
        };
        let planned = plan_query(key, query, &catalog);
        out.plan.extend(planned.steps);
        if !planned.notes.is_empty() {
            out.notes
                .entry(key.clone())
                .or_default()
                .extend(planned.notes);
        }
    }
    out
}

/// Plans `pipeline` and carries the facts already in `graph` through it.
///
/// Facts are keyed by model and source keys (the lineage's table keys) and column names as the
/// models spell them. Assume the facts you hold (contracts, assertions) with
/// [`FactGraph::assume`] first; the report says what flowed, what stopped and why.
pub fn propagate_pipeline(
    pipeline: &Pipeline,
    graph: &mut FactGraph,
    propagator: &Propagator,
) -> (PipelinePlan, PropagationReport) {
    let plan = plan_pipeline(pipeline);
    let report = propagator.run(&plan.plan, graph);
    (plan, report)
}
