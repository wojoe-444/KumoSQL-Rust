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
//! * select items that are a function of one column the comparison theorems of
//!   `kumosql_prover::comparison` describe (`CAST`/`SAFE_CAST` to `INT64`, `NUMERIC`,
//!   `BIGNUMERIC` or `FLOAT64`, `LOWER`, `ROUND`, `COALESCE(x, 0)`, `DATE`) become
//!   [`ColumnSource::Transformed`](kumosql_facts::propagation::ColumnSource::Transformed)
//!   bindings with the proved guarantees. The input domain is the declared type of the base
//!   column (`Catalog::column_type`); without one every guarantee is unknown. Only exact
//!   widenings (and same-type casts) reflect identity, so only they carry keys;
//! * `WHERE`: the conjuncts made of column and literal comparisons, `IS [NOT] NULL`, `IN` lists,
//!   `BETWEEN`, `IS [NOT] DISTINCT FROM`, `AND`/`OR`/`NOT` (anything else is left out and the
//!   filter marked incomplete); `HAVING` over grouping keys; `QUALIFY` and `LIMIT` as unknown
//!   sub-bags; `SELECT DISTINCT`;
//! * top-level `WHERE` conjuncts `EXISTS (...)`, `NOT EXISTS (...)` and `x IN (SELECT c ...)`
//!   over one table or CTE, correlated by at least one `inner = outer` column equality, become
//!   [`JoinKind::Semi`] and [`JoinKind::Anti`] steps after the filter of the other conjuncts.
//!   `NOT IN`, subqueries under `OR`/`NOT`, ambiguous names, aggregates, `LIMIT`, joins and
//!   nested subqueries in the subquery stay an unknown sub-bag, with a note saying why;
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
    ProjectStep, PropagationPlan, PropagationReport, Propagator, Step, TransferGuarantee,
    UnionStep, ValueTransform,
};
use kumosql_facts::{col, lit, CmpOp, Column, FactGraph, Predicate, Term, Value};
use kumosql_prover::comparison::{self, Domain, Guarantee};
use kumosql_prover::schema::base_type;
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
            let problem = lineage_problem(&traced, &planner.origin, output, &plan.columns)
                .or_else(|| transform_lineage_problem(&traced, &planner.derived, output));
            if let Some(problem) = problem {
                plan = opaque_plan(output, query, catalog, &problem, OpaqueKind::UnknownLineage);
            }
        }
    }
    plan
}

/// Reasons the trace does not support a transformed output column: it must read exactly the
/// one base column the plan says its function reads.
fn transform_lineage_problem(
    traced: &TracedQuery,
    derived: &HashMap<String, HashMap<String, ColumnRef>>,
    output: &str,
) -> Option<String> {
    for (c, mine) in derived.get(output)? {
        let Some(theirs) = traced.columns.iter().find(|t| t.name == *c) else {
            return Some(format!("lineage has no column `{c}`"));
        };
        let scalar = !matches!(
            theirs.transform,
            Transform::Aggregated | Transform::Windowed | Transform::Unknown | Transform::Union
        );
        let same = theirs.sources.len() == 1
            && theirs.sources.iter().next().is_some_and(|s| {
                s.table.eq_ignore_ascii_case(&mine.table)
                    && s.column.eq_ignore_ascii_case(&mine.column)
                    && s.path.is_empty()
            });
        if !(scalar && same) {
            return Some(format!(
                "lineage disagrees that output `{c}` is a function of the column `{}` alone",
                mine.column
            ));
        }
    }
    None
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
    /// Like `origin`, for join outputs (`alias.column`). Used only to look up declared types:
    /// it does not take part in the lineage gate.
    typing: HashMap<String, HashMap<String, ColumnRef>>,
    /// relation -> transformed output column -> the base column its function reads.
    derived: HashMap<String, HashMap<String, ColumnRef>>,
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
            typing: HashMap::new(),
            derived: HashMap::new(),
            counter: 0,
        }
    }

    /// The base column `column` of `relation` is, unchanged, when known.
    fn base_column(&self, relation: &str, column: &str) -> Option<&ColumnRef> {
        self.origin
            .get(relation)
            .and_then(|m| m.get(column))
            .or_else(|| self.typing.get(relation).and_then(|m| m.get(column)))
            .filter(|r| r.path.is_empty())
    }

    /// The normalized declared type (`INT64`, `NUMERIC`, `STRING`) of a column, when a schema
    /// declares the base column it is.
    fn declared_type(&self, relation: &str, column: &str) -> Option<String> {
        let r = self.base_column(relation, column)?;
        self.catalog
            .column_type(&r.table, &r.column)
            .map(|t| base_type(&t))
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
        if let Some(o) = self.typing.get(from).cloned() {
            self.typing.insert(to.to_owned(), o);
        }
        if let Some(o) = self.derived.get(from).cloned() {
            self.derived.insert(to.to_owned(), o);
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

        // WHERE: top-level EXISTS, NOT EXISTS and IN (subquery) conjuncts become semi and anti
        // joins after the filter of the other conjuncts.
        if let Some(w) = &s.where_clause {
            let mut rest: Vec<&Expr> = Vec::new();
            let mut subqueries: Vec<(JoinKind, SubqueryShape<'_>)> = Vec::new();
            for c in w.split_conjuncts() {
                match subquery_conjunct(c) {
                    Conjunct::Plain => {
                        if contains_subquery(c) {
                            self.notes.push(
                                "WHERE has a subquery under OR, NOT or an expression, which is not modeled"
                                    .to_owned(),
                            );
                        }
                        rest.push(c);
                    }
                    Conjunct::Semi(kind, shape) => subqueries.push((kind, shape)),
                    Conjunct::Unsupported(why) => {
                        self.notes.push(why.to_owned());
                        rest.push(c);
                    }
                }
            }
            if !rest.is_empty() {
                let (predicate, complete) = predicate_of_conjuncts(&rest, &|e| {
                    ident_parts(e).and_then(|p| scope.resolve(&p))
                });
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
            for (kind, shape) in subqueries {
                match self.semi_join(kind, &shape, &scope, &current, out, ctes) {
                    Ok(next) => current = next,
                    Err(why) => {
                        // The conjunct still filters rows: keep an unknown sub-bag.
                        self.notes.push(why);
                        let next = self.temp(out, "where");
                        self.copy_origin(&current, &next);
                        self.copy_columns(&current, &next);
                        self.steps.push(Step::Filter(FilterStep::subset(
                            current.clone(),
                            next.clone(),
                        )));
                        current = next;
                    }
                }
            }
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
            let mut derived = HashMap::new();
            for it in &items {
                match &it.kind {
                    ItemKind::Column(src) => {
                        step.columns
                            .push(ColumnBinding::direct(it.output.clone(), src.clone()));
                        if let Some(o) = self.origin.get(&current).and_then(|m| m.get(src)) {
                            origins.insert(it.output.clone(), o.clone());
                        }
                    }
                    ItemKind::Expr => match self.value_transform(&it.expr_ast, &scope, &current) {
                        Some((src, transform)) => {
                            if let Some(r) = self.base_column(&current, &src) {
                                derived.insert(it.output.clone(), r.clone());
                            }
                            step.columns.push(ColumnBinding::transformed(
                                it.output.clone(),
                                src,
                                transform,
                            ));
                        }
                        None => step.columns.push(ColumnBinding::opaque(
                            it.output.clone(),
                            "expression",
                            it.reads.clone(),
                        )),
                    },
                }
            }
            self.derived.insert(target.clone(), derived);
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
                    for c in e.split_conjuncts() {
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
            // Base columns of the joined relation, for declared types only.
            let mut typing: HashMap<String, ColumnRef> = HashMap::new();
            match &left_is_raw {
                Some(raw) => {
                    for c in raw.columns.iter().flatten() {
                        if let Some(r) = self.base_column(&raw.relation, c) {
                            typing.insert(format!("{}.{}", raw.qualifier, c), r.clone());
                        }
                    }
                }
                None => {
                    for (_, _, n) in &left_names {
                        if let Some(r) = self.base_column(&left_rel, n) {
                            typing.insert(n.clone(), r.clone());
                        }
                    }
                }
            }
            for c in &right_cols {
                if let Some(r) = self.base_column(&right.relation, c) {
                    typing.insert(format!("{}.{}", right.qualifier, c), r.clone());
                }
            }
            self.typing.insert(joined.clone(), typing);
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

/// Controls which SQL predicate forms [`translate_predicate`] accepts beyond the core
/// relational/3VL subset shared by fact propagation and assertion mining.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PredicateTranslateOptions {
    /// Translate `IS [NOT] TRUE` and `IS [NOT] FALSE` (as `x = b AND x IS NOT NULL`).
    /// `IS [NOT] UNKNOWN` is always declined.
    pub allow_is_bool: bool,
    /// Translate bare `BOOL` literals and bare column references at predicate position, as well
    /// as literal subjects in `IS NULL` and `IN`.
    pub allow_bare_bool: bool,
    /// Translate empty `IN ()` lists instead of declining them.
    pub allow_empty_in: bool,
    /// Parse hexadecimal integer literals (`0x...` / `0X...`) in addition to decimal integers.
    pub allow_hex_int: bool,
    /// Translate `+` and `-` over columns and `INT64` literals into `Term::Arith`.
    pub allow_arith: bool,
}

/// Structured reason why [`translate_predicate`] declined an expression.
/// Names construct kinds only — never raw SQL or literal values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PredicateDecline<E = ()> {
    /// The caller-supplied column resolver rejected a column expression.
    Column(E),
    /// The expression construct is not supported under the active [`PredicateTranslateOptions`].
    Unsupported(&'static str),
}

const PROPAGATION_PREDICATE_OPTIONS: PredicateTranslateOptions = PredicateTranslateOptions {
    allow_is_bool: false,
    allow_bare_bool: false,
    allow_empty_in: false,
    allow_hex_int: false,
    allow_arith: false,
};

fn expr_kind_label(e: &Expr) -> &'static str {
    match e {
        Expr::Function(_) => "a function call",
        Expr::Case { .. } => "a CASE expression",
        Expr::Cast { .. } => "a cast",
        Expr::Like { .. } | Expr::LikeQuantified { .. } => "LIKE",
        Expr::BinaryOp { .. } | Expr::UnaryOp { .. } => "arithmetic or an unsupported operator",
        Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } | Expr::ArraySubquery(_) => {
            "a subquery"
        }
        Expr::InUnnest { .. } => "IN UNNEST",
        Expr::Parameter(_) => "a query parameter",
        Expr::FieldAccess { .. } | Expr::Subscript { .. } => "a nested field or array element",
        Expr::Extract { .. } => "EXTRACT",
        Expr::Struct { .. } | Expr::Tuple(_) | Expr::Array { .. } => "a struct or array value",
        Expr::Literal(Literal::Float(_) | Literal::Numeric(_) | Literal::BigNumeric(_)) => {
            "a floating point or numeric literal"
        }
        Expr::Literal(
            Literal::Date(_) | Literal::Datetime(_) | Literal::Time(_) | Literal::Timestamp(_),
        ) => "a date or time literal",
        Expr::Literal(_) => "a literal of an unsupported type",
        _ => "an unsupported expression",
    }
}

fn parse_int_literal(text: &str, negative: bool, allow_hex: bool) -> Option<i64> {
    let digits = text.trim();
    let magnitude: i128 = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        if !allow_hex {
            return None;
        }
        i128::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse::<i128>().ok()?
    };
    let value = if negative { -magnitude } else { magnitude };
    i64::try_from(value).ok()
}

fn translate_literal<E>(
    e: &Expr,
    options: PredicateTranslateOptions,
) -> Result<Option<Value>, PredicateDecline<E>> {
    Ok(match e.unnested() {
        Expr::Literal(Literal::Null) => Some(Value::Null),
        Expr::Literal(Literal::Bool(b)) => Some(Value::Bool(*b)),
        Expr::Literal(Literal::Int(text)) => Some(Value::Int(
            parse_int_literal(text, false, options.allow_hex_int)
                .ok_or(PredicateDecline::Unsupported("an integer outside INT64"))?,
        )),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.unnested() {
            Expr::Literal(Literal::Int(text)) => Some(Value::Int(
                parse_int_literal(text, true, options.allow_hex_int)
                    .ok_or(PredicateDecline::Unsupported("an integer outside INT64"))?,
            )),
            _ => None,
        },
        Expr::Literal(Literal::String(s)) => Some(Value::Str(s.value.clone())),
        _ => None,
    })
}

fn translate_term<E, F: FnMut(&Expr) -> Result<Column, E>>(
    e: &Expr,
    options: PredicateTranslateOptions,
    resolve_column: &mut F,
) -> Result<Term, PredicateDecline<E>> {
    let inner = e.unnested();
    if let Some(value) = translate_literal(inner, options)? {
        return Ok(lit(value));
    }
    if options.allow_arith {
        if let Expr::BinaryOp {
            left,
            op: op @ (BinaryOperator::Plus | BinaryOperator::Minus),
            right,
        } = inner
        {
            let arith_op = if *op == BinaryOperator::Plus {
                kumosql_facts::ArithOp::Add
            } else {
                kumosql_facts::ArithOp::Sub
            };
            let l = match translate_term(left, options, resolve_column)? {
                Term::Value { value } if !matches!(value, Value::Int(_)) => {
                    return Err(PredicateDecline::Unsupported(
                        "arithmetic on a literal that is not an integer",
                    ));
                }
                t => t,
            };
            let r = match translate_term(right, options, resolve_column)? {
                Term::Value { value } if !matches!(value, Value::Int(_)) => {
                    return Err(PredicateDecline::Unsupported(
                        "arithmetic on a literal that is not an integer",
                    ));
                }
                t => t,
            };
            return Ok(Term::arith(arith_op, l, r));
        }
    }
    resolve_column(inner)
        .map(col)
        .map_err(PredicateDecline::Column)
}

fn translate_subject<E, F: FnMut(&Expr) -> Result<Column, E>>(
    e: &Expr,
    options: PredicateTranslateOptions,
    resolve_column: &mut F,
) -> Result<Term, PredicateDecline<E>> {
    let inner = e.unnested();
    if !options.allow_bare_bool
        && !matches!(inner, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
    {
        return Err(PredicateDecline::Unsupported(expr_kind_label(inner)));
    }
    translate_term(inner, options, resolve_column)
}

fn cmp_of(op: BinaryOperator) -> Option<CmpOp> {
    Some(match op {
        BinaryOperator::Eq => CmpOp::Eq,
        BinaryOperator::NotEq => CmpOp::Ne,
        BinaryOperator::Lt => CmpOp::Lt,
        BinaryOperator::LtEq => CmpOp::Le,
        BinaryOperator::Gt => CmpOp::Gt,
        BinaryOperator::GtEq => CmpOp::Ge,
        _ => return None,
    })
}

/// Translate a SQL condition into an exact [`Predicate`] under SQL three-valued logic.
///
/// `resolve_column` maps an unnested column expression to a [`Column`], or returns a caller error
/// `E`. Declines with [`PredicateDecline`] without quoting source text or literal values.
pub fn translate_predicate<E>(
    e: &Expr,
    options: PredicateTranslateOptions,
    resolve_column: &mut impl FnMut(&Expr) -> Result<Column, E>,
) -> Result<Predicate, PredicateDecline<E>> {
    translate_predicate_inner(e, options, resolve_column)
}

fn translate_predicate_inner<E, F: FnMut(&Expr) -> Result<Column, E>>(
    e: &Expr,
    options: PredicateTranslateOptions,
    resolve_column: &mut F,
) -> Result<Predicate, PredicateDecline<E>> {
    match e.unnested() {
        Expr::Literal(Literal::Bool(b)) if options.allow_bare_bool => Ok(if *b {
            Predicate::True
        } else {
            Predicate::False
        }),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => Ok(Predicate::all([
            translate_predicate_inner(left, options, resolve_column)?,
            translate_predicate_inner(right, options, resolve_column)?,
        ])),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => Ok(Predicate::any([
            translate_predicate_inner(left, options, resolve_column)?,
            translate_predicate_inner(right, options, resolve_column)?,
        ])),
        Expr::BinaryOp { left, op, right } => match cmp_of(*op) {
            Some(cmp) => Ok(Predicate::compare(
                cmp,
                translate_term(left, options, resolve_column)?,
                translate_term(right, options, resolve_column)?,
            )),
            None => Err(PredicateDecline::Unsupported(
                "arithmetic or an unsupported operator",
            )),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Ok(translate_predicate_inner(expr, options, resolve_column)?.negate()),
        Expr::IsNull { expr, negated } => {
            let p = Predicate::is_null(translate_subject(expr, options, resolve_column)?);
            Ok(if *negated { p.negate() } else { p })
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Ok(Predicate::compare(
            if *negated {
                CmpOp::NotDistinct
            } else {
                CmpOp::Distinct
            },
            translate_term(left, options, resolve_column)?,
            translate_term(right, options, resolve_column)?,
        )),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let mut values = Vec::with_capacity(list.len());
            for item in list {
                match translate_literal(item, options)? {
                    Some(v) => values.push(v),
                    None => {
                        return Err(PredicateDecline::Unsupported(
                            "an IN list holding something but literals",
                        ));
                    }
                }
            }
            if values.is_empty() && !options.allow_empty_in {
                return Err(PredicateDecline::Unsupported("an empty IN list"));
            }
            let p = Predicate::in_list(translate_subject(expr, options, resolve_column)?, values);
            Ok(if *negated { p.negate() } else { p })
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            let subject = translate_term(expr, options, resolve_column)?;
            let p = Predicate::all([
                Predicate::ge(
                    subject.clone(),
                    translate_term(low, options, resolve_column)?,
                ),
                Predicate::le(subject, translate_term(high, options, resolve_column)?),
            ]);
            Ok(if *negated { p.negate() } else { p })
        }
        // `x IS TRUE` is a two-valued test: a NULL is not TRUE. `x = TRUE AND x IS NOT NULL` is
        // FALSE on NULL where `x = TRUE` alone would be UNKNOWN.
        Expr::IsBool {
            expr,
            value: Some(wanted),
            negated,
        } if options.allow_is_bool => {
            let subject = translate_term(expr, options, resolve_column)?;
            let p = Predicate::all([
                Predicate::eq(subject.clone(), lit(*wanted)),
                Predicate::is_not_null(subject),
            ]);
            Ok(if *negated { p.negate() } else { p })
        }
        Expr::IsBool { value: None, .. } => Err(PredicateDecline::Unsupported("IS UNKNOWN")),
        Expr::IsBool { value: Some(_), .. } => {
            Err(PredicateDecline::Unsupported("IS TRUE or IS FALSE"))
        }
        // A bare boolean column in a condition: TRUE exactly when the column is TRUE.
        other @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_)) if options.allow_bare_bool => {
            Ok(Predicate::eq(
                col(resolve_column(other).map_err(PredicateDecline::Column)?),
                lit(true),
            ))
        }
        other => Err(PredicateDecline::Unsupported(expr_kind_label(other))),
    }
}

/// The modeled part of a `WHERE`/`HAVING` condition and whether it is all of it.
fn predicate_of(e: &Expr, resolve: &dyn Fn(&Expr) -> Option<String>) -> (Predicate, bool) {
    predicate_of_conjuncts(&e.split_conjuncts(), resolve)
}

/// [`predicate_of`] for a list of conjuncts.
fn predicate_of_conjuncts(
    conjuncts: &[&Expr],
    resolve: &dyn Fn(&Expr) -> Option<String>,
) -> (Predicate, bool) {
    let mut parts = Vec::new();
    let mut complete = true;
    for c in conjuncts.iter().copied() {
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

fn to_predicate(e: &Expr, resolve: &dyn Fn(&Expr) -> Option<String>) -> Option<Predicate> {
    translate_predicate(e, PROPAGATION_PREDICATE_OPTIONS, &mut |expr| {
        resolve(expr).map(Column::new).ok_or(())
    })
    .ok()
}

// ------------------------------------------------------------------------ value transforms

/// Resolves a function's operand to (input column, normalized declared type).
type OperandOf<'a> = dyn Fn(&Expr) -> Option<(String, Option<String>)> + 'a;

/// The function of one column a select item computes, if it is one the comparison theorems of
/// `kumosql_prover::comparison` describe:
///
/// * `CAST` / `SAFE_CAST` of a column to `INT64`, `NUMERIC`, `BIGNUMERIC` or `FLOAT64` (no
///   precision parameters, no `FORMAT`);
/// * `LOWER(column)`, `ROUND(column)`, `COALESCE(column, 0)` and `DATE(column)`.
///
/// The input domain comes from the declared type of the base column (`Catalog::column_type`).
/// Without one every guarantee is unknown. The function is still recorded, so the report says
/// why a fact stopped. Anything else is `None` (an opaque expression).
fn transform_of(expr: &Expr, input: &OperandOf<'_>) -> Option<(String, ValueTransform)> {
    use comparison::Transform as T;
    use Domain::*;
    let unresolved = "an unresolved type";
    match expr.unnested() {
        Expr::Cast {
            expr,
            data_type,
            safe,
            format: None,
            time_zone: None,
        } => {
            let to = match data_type {
                DataType::Int64 => Int64,
                DataType::Float64 => Float64,
                DataType::Numeric(None) => Numeric,
                DataType::BigNumeric(None) => BigNumeric,
                _ => return None,
            };
            let (src, ty) = input(expr)?;
            let from = ty.as_deref().map_or(Unknown, Domain::from_base_type);
            let t = if from == to && from != Unknown {
                T::Rename(from)
            } else if (from, to) == (Int64, Float64) {
                T::Int64ToFloat64
            } else {
                T::Widen { from, to }
            };
            let name = format!(
                "{}CAST({} AS {})",
                if *safe { "SAFE_" } else { "" },
                ty.as_deref().unwrap_or(unresolved),
                domain_name(to)
            );
            Some((src, value_transform(name, t.transfer())))
        }
        Expr::Function(f)
            if f.over.is_none()
                && !f.distinct
                && f.null_treatment.is_none()
                && f.having.is_none()
                && f.order_by.is_empty()
                && f.limit.is_none() =>
        {
            let args: Vec<&Expr> = f
                .args
                .iter()
                .map(|a| match a {
                    FunctionArg::Expr(e) => Some(e),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            let name = f.upper_name();
            let (needs, t) = match (name.as_str(), args.as_slice()) {
                ("LOWER", [_]) => ("STRING", T::LowerBinaryString),
                ("ROUND", [_]) => ("NUMERIC", T::RoundNumericToUnits),
                ("DATE", [_]) => ("TIMESTAMP", T::DateOfUtcTimestamp),
                ("COALESCE", [_, zero]) if matches!(zero.unnested(), Expr::Literal(Literal::Int(n)) if n == "0") => {
                    ("INT64", T::CoalesceInt64Zero)
                }
                _ => return None,
            };
            let (src, ty) = input(args[0])?;
            let shown = ty.as_deref().unwrap_or(unresolved);
            let label = if name == "COALESCE" {
                format!("COALESCE({shown}, 0)")
            } else {
                format!("{name}({shown})")
            };
            let transfer = if ty.as_deref() == Some(needs) {
                t.transfer()
            } else {
                let reason = Guarantee::Unknown("the input type is not the one the theorem covers");
                comparison::Transfer {
                    preserves: reason,
                    reflects: reason,
                    null_faithful: reason,
                }
            };
            Some((src, value_transform(label, transfer)))
        }
        _ => None,
    }
}

fn domain_name(d: Domain) -> &'static str {
    match d {
        Domain::Int64 => "INT64",
        Domain::Numeric => "NUMERIC",
        Domain::BigNumeric => "BIGNUMERIC",
        Domain::Float64 => "FLOAT64",
        _ => "an unsupported type",
    }
}

fn value_transform(function: String, t: comparison::Transfer) -> ValueTransform {
    let g = |g: Guarantee| match g {
        Guarantee::Established(r) => TransferGuarantee::established(r),
        Guarantee::Violated(r) => TransferGuarantee::violated(r),
        Guarantee::Unknown(r) => TransferGuarantee::unknown(r),
    };
    ValueTransform {
        function,
        preserves: g(t.preserves),
        reflects: g(t.reflects),
        null_faithful: g(t.null_faithful),
    }
}

impl Planner<'_> {
    /// See [`transform_of`]. The operand must be a column of `relation` in `scope`.
    fn value_transform(
        &self,
        expr: &Expr,
        scope: &Scope,
        relation: &str,
    ) -> Option<(String, ValueTransform)> {
        transform_of(expr, &|e| {
            let c = ident_parts(e).and_then(|p| scope.resolve(&p))?;
            let ty = self.declared_type(relation, &c);
            Some((c, ty))
        })
    }
}

// ------------------------------------------------------------------------ subqueries in WHERE

/// A top-level `WHERE` conjunct with a subquery the planner may turn into a semi or anti join.
enum SubqueryShape<'q> {
    /// `[NOT] EXISTS (query)`.
    Exists(&'q ast::Query),
    /// `probe IN (query)`.
    In {
        probe: &'q Expr,
        query: &'q ast::Query,
    },
}

enum Conjunct<'q> {
    /// No subquery at the top of the conjunct.
    Plain,
    Semi(JoinKind, SubqueryShape<'q>),
    /// A subquery shape that is never a semi or anti join.
    Unsupported(&'static str),
}

const NOT_IN: &str = "NOT IN (subquery) is not modeled: it is UNKNOWN when the subquery returns a NULL, so it is not an anti join";

fn subquery_conjunct(c: &Expr) -> Conjunct<'_> {
    match c.unnested() {
        Expr::Exists(q) => Conjunct::Semi(JoinKind::Semi, SubqueryShape::Exists(q)),
        Expr::InSubquery {
            expr,
            subquery,
            negated: false,
        } => Conjunct::Semi(
            JoinKind::Semi,
            SubqueryShape::In {
                probe: expr,
                query: subquery,
            },
        ),
        Expr::InSubquery { negated: true, .. } => Conjunct::Unsupported(NOT_IN),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => match expr.unnested() {
            Expr::Exists(q) => Conjunct::Semi(JoinKind::Anti, SubqueryShape::Exists(q)),
            Expr::InSubquery { negated: false, .. } => Conjunct::Unsupported(NOT_IN),
            _ => Conjunct::Plain,
        },
        _ => Conjunct::Plain,
    }
}

/// Whether an expression contains a subquery anywhere.
fn contains_subquery(e: &Expr) -> bool {
    struct V(bool);
    impl Visitor for V {
        fn visit_query(&mut self, _: &ast::Query) {
            self.0 = true;
        }
    }
    let mut v = V(false);
    ast::walk_expr(e, &mut v);
    v.0
}

/// An unclassified function may be a user-defined aggregate, producing one
/// row even when the correlation has no matches.
fn projection_calls_function(e: &Expr) -> bool {
    struct V(bool);
    impl Visitor for V {
        fn visit_expr(&mut self, e: &Expr) {
            self.0 |= matches!(e, Expr::Function(_));
        }
    }
    let mut v = V(false);
    ast::walk_expr(e, &mut v);
    v.0
}

/// Every column reference in an expression.
fn column_references(e: &Expr) -> Vec<Vec<String>> {
    struct V(Vec<Vec<String>>);
    impl Visitor for V {
        fn visit_expr(&mut self, e: &Expr) {
            if matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                if let Some(p) = ident_parts(e) {
                    self.0.push(p);
                }
            }
        }
    }
    let mut v = V(Vec::new());
    ast::walk_expr(e, &mut v);
    v.0
}

/// What a name inside a correlated subquery refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ref {
    /// A column of the subquery's table (its name there).
    Inner(String),
    /// A column of the outer query's FROM relation (its name there).
    Outer(String),
    /// Both could be meant (SQL would pick the inner one): refused.
    Ambiguous,
    /// Neither, or not a plain column (a struct field, a lambda parameter).
    Unknown,
}

/// Resolves names inside `FROM inner [AS qualifier] WHERE ...` against the inner table first and
/// the outer scope second, refusing any name both could mean.
struct Correlation<'s> {
    qualifier: String,
    columns: Vec<String>,
    outer: &'s Scope,
}

impl Correlation<'_> {
    fn resolve(&self, parts: &[String]) -> Ref {
        let inner = |name: &str| -> Vec<String> {
            self.columns
                .iter()
                .filter(|c| c.eq_ignore_ascii_case(name))
                .cloned()
                .collect()
        };
        match parts {
            [name] => {
                let hits = inner(name);
                let outer = self
                    .outer
                    .entries
                    .iter()
                    .any(|(_, n, _)| n.eq_ignore_ascii_case(name));
                match (hits.as_slice(), outer) {
                    ([one], false) => Ref::Inner(one.clone()),
                    ([], true) => self.outer.resolve(parts).map_or(Ref::Ambiguous, Ref::Outer),
                    ([], false) => Ref::Unknown,
                    _ => Ref::Ambiguous,
                }
            }
            [q, name] => {
                let q = q.to_ascii_lowercase();
                let outer = self.outer.entries.iter().any(|(eq, _, _)| *eq == q);
                match (q == self.qualifier, outer) {
                    (true, true) => Ref::Ambiguous,
                    (true, false) => match inner(name).as_slice() {
                        [one] => Ref::Inner(one.clone()),
                        _ => Ref::Unknown,
                    },
                    (false, true) => self.outer.resolve(parts).map_or(Ref::Unknown, Ref::Outer),
                    (false, false) => Ref::Unknown,
                }
            }
            _ => Ref::Unknown,
        }
    }

    fn of(&self, e: &Expr) -> Ref {
        match ident_parts(e) {
            Some(p) => self.resolve(&p),
            None => Ref::Unknown,
        }
    }
}

impl Planner<'_> {
    /// Describes a top-level `[NOT] EXISTS` or `IN` subquery conjunct as a semi or anti
    /// [`JoinStep`] of `current` with the subquery's table, or says why it cannot.
    ///
    /// Supported: one table or CTE with known columns, optionally aliased, no joins, `WITH`,
    /// `LIMIT`, grouping, aggregates, windows or nested subqueries; a `WHERE` whose conjuncts are
    /// `inner = outer` column equalities (the equi keys, at least one, counting the `IN` probe),
    /// conditions over inner columns only, conditions over outer columns only, and anything else
    /// as an unmodeled residual. Every column name must resolve unambiguously.
    ///
    /// Sound because in a `WHERE` only TRUE keeps a row: `EXISTS` is TRUE exactly when some
    /// inner row makes the whole subquery condition TRUE, which is the semi join's match, and
    /// keeps each outer row once; `NOT EXISTS` is TRUE exactly when there is no such row (the
    /// anti join). `x IN (SELECT c ...)` is TRUE exactly when some row has `c = x` TRUE; it is
    /// UNKNOWN or FALSE otherwise, both of which drop the row, as a semi join on `x = c` does.
    fn semi_join(
        &mut self,
        kind: JoinKind,
        shape: &SubqueryShape<'_>,
        scope: &Scope,
        current: &str,
        out: &str,
        ctes: &Ctes,
    ) -> Result<String, String> {
        let what = match (kind, shape) {
            (JoinKind::Anti, _) => "NOT EXISTS",
            (_, SubqueryShape::Exists(_)) => "EXISTS",
            _ => "IN (subquery)",
        };
        let fail =
            |why: &str| -> Result<String, String> { Err(format!("{what} is not modeled: {why}")) };
        let q = match shape {
            SubqueryShape::Exists(q) | SubqueryShape::In { query: q, .. } => *q,
        };
        if q.with.is_some() || !q.pipes.is_empty() || q.limit.is_some() {
            return fail("the subquery has WITH, LIMIT or pipe syntax");
        }
        let SetExpr::Select(sel) = &q.body else {
            return fail("the subquery is not a single SELECT");
        };
        if sel.select_as.is_some()
            || sel.group_by.is_some()
            || sel.having.is_some()
            || sel.qualify.is_some()
            || !sel.window.is_empty()
        {
            return fail("the subquery groups or filters after grouping");
        }
        if scope.open_qualifier.is_some() {
            return fail("the outer columns are unknown, so a correlation could be ambiguous");
        }
        let Some(left_columns) = self.columns_of.get(current).cloned() else {
            return fail("the outer columns are unknown");
        };
        let ([from], true) = (
            sel.from.as_slice(),
            sel.from.first().is_some_and(|f| f.joins.is_empty()),
        ) else {
            return fail("the subquery reads more than one table");
        };
        let TableFactor::Table {
            name,
            alias,
            system_time: None,
            sample: None,
        } = &from.relation
        else {
            return fail("the subquery reads a derived table, UNNEST, a table function, a sample or time travel");
        };
        let parts = name.parts();
        let qualifier = alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| parts.last().cloned().unwrap_or_default())
            .to_ascii_lowercase();
        let cte = match parts.as_slice() {
            [single] => ctes.get(&single.to_ascii_lowercase()).cloned(),
            _ => None,
        };
        let (inner, columns) = match cte {
            Some(rel) => {
                let cols = self.columns_of.get(&rel).cloned();
                (rel, cols)
            }
            None => {
                let table = name.table_name();
                if crate::lineage::is_template_token(&table.name) {
                    return fail("the subquery reads a masked table reference");
                }
                let key = self
                    .catalog
                    .resolve(&table)
                    .unwrap_or_else(|| table.dotted());
                let cols = self.catalog.columns(&key);
                (key, cols)
            }
        };
        let Some(columns) = columns else {
            return fail("the subquery's table has unknown columns");
        };
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                if projection_calls_function(expr) {
                    return fail("the subquery select list contains a function call (possible aggregates or windows)");
                }
                if contains_subquery(expr) {
                    return fail("the subquery has a nested subquery");
                }
            }
        }
        if sel.where_clause.as_ref().is_some_and(contains_subquery) {
            return fail("the subquery has a nested subquery");
        }
        let names = Correlation {
            qualifier,
            columns,
            outer: scope,
        };
        let mut checked: Vec<&Expr> = sel.where_clause.iter().collect();

        // (outer column, inner column)
        let mut keys: Vec<(String, String)> = Vec::new();
        if let SubqueryShape::In { probe, .. } = shape {
            let [SelectItem::Expr { expr: item, .. }] = sel.projection.as_slice() else {
                return fail("the subquery does not select exactly one expression");
            };
            let Some(outer) = ident_parts(probe).and_then(|p| scope.resolve(&p)) else {
                return fail("the value tested is not a column of the outer query");
            };
            let Ref::Inner(inner_col) = names.of(item) else {
                return fail("the subquery does not select one of its own columns");
            };
            keys.push((outer, inner_col));
            checked.push(item);
        }
        for e in &checked {
            for p in column_references(e) {
                match names.resolve(&p) {
                    Ref::Inner(_) | Ref::Outer(_) => {}
                    Ref::Ambiguous => {
                        return fail("a column name could mean the subquery's table or the outer query (qualify it)");
                    }
                    Ref::Unknown => return fail("a column reference does not resolve"),
                }
            }
        }

        let (mut left_conds, mut right_conds, mut residual) = (Vec::new(), Vec::new(), Vec::new());
        for c in sel.where_clause.iter().flat_map(Expr::split_conjuncts) {
            if let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            {
                match (names.of(left), names.of(right)) {
                    (Ref::Inner(i), Ref::Outer(o)) | (Ref::Outer(o), Ref::Inner(i)) => {
                        keys.push((o, i));
                        continue;
                    }
                    _ => {}
                }
            }
            let side = |inner_side: bool| {
                to_predicate(c, &|e| match names.of(e) {
                    Ref::Inner(i) if inner_side => Some(i),
                    Ref::Outer(o) if !inner_side => Some(o),
                    _ => None,
                })
            };
            if let Some(p) = side(true) {
                right_conds.push(p);
            } else if let Some(p) = side(false) {
                left_conds.push(p);
            } else {
                residual.push(expr_to_sql(c));
            }
        }

        // A key whose two declared types do not compare by value identity is no equi key.
        let mut usable = Vec::new();
        for (o, i) in keys {
            let outer_ty = self.declared_type(current, &o);
            let inner_ty = self
                .declared_type(&inner, &i)
                .or_else(|| self.catalog.column_type(&inner, &i).map(|t| base_type(&t)));
            match key_types_compare_by_identity(outer_ty.as_deref(), inner_ty.as_deref()) {
                Ok(()) => usable.push((o, i)),
                Err(why) => {
                    residual.push(format!("{o} = {i}"));
                    self.notes.push(format!(
                        "{what}: the correlation `{o} = {i}` is kept as a residual: {why}"
                    ));
                }
            }
        }
        let keys = usable;
        if keys.is_empty() {
            return fail("no usable equality between a subquery column and an outer column");
        }

        let next = self.temp(
            out,
            if kind == JoinKind::Anti {
                "anti"
            } else {
                "semi"
            },
        );
        let mut step = JoinStep::new(next.clone(), kind, current, inner);
        for c in &left_columns {
            step = step.left_column(c.clone(), c.clone());
        }
        for (o, i) in keys {
            step = step.on(o, i);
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
        self.copy_origin(current, &next);
        self.copy_columns(current, &next);
        Ok(next)
    }
}

/// Whether `outer = inner` matches only identical values when both declared types are known.
/// Without both types a coercion could silently collapse distinct values.
fn key_types_compare_by_identity(outer: Option<&str>, inner: Option<&str>) -> Result<(), String> {
    let (Some(o), Some(i)) = (outer, inner) else {
        return Err("missing declared correlation type".into());
    };
    if [o, i].iter().any(|t| matches!(*t, "" | "UNKNOWN")) {
        return Err("missing declared correlation type".into());
    }
    if o == i {
        return Ok(());
    }
    let (po, ki) = (Domain::from_base_type(o), Domain::from_base_type(i));
    let rank = |d: Domain| match d {
        Domain::Int64 => Some(0),
        Domain::Numeric => Some(1),
        Domain::BigNumeric => Some(2),
        Domain::Float64 => Some(3),
        _ => None,
    };
    let effective = match (rank(po), rank(ki)) {
        (Some(a), Some(b)) => {
            if a >= b {
                po
            } else {
                ki
            }
        }
        _ => Domain::Unknown,
    };
    match comparison::compare(ki, po, effective, comparison::Relation::SqlEquality)
        .reflects_identity
    {
        Guarantee::Established(_) => Ok(()),
        Guarantee::Violated(r) | Guarantee::Unknown(r) => Err(format!("{o} against {i}: {r}")),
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
