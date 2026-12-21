//! What the rows of a report are, which a column's definition does not say: the base table the
//! report reads from, the joins and their conditions, and whether rows are reshaped on the way.

use std::collections::BTreeSet;
use std::rc::Rc;

use kumosql_pipeline::sqlutil::{column_parts, has_aggregate, split_and};
use kumosql_pipeline::Pipeline;
use kumosql_sql::ast::*;

const MAX_DEPTH: usize = 32;

/// Two column meanings a join equates, in sorted order.
pub(super) type Pair = (String, String);

pub(super) fn pair(a: String, b: String) -> Pair {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// One join of the report's input.
#[derive(Debug, Clone)]
pub(super) struct ReportJoin {
    /// Every base table the joined relation reads.
    pub reads: BTreeSet<String>,
    /// The columns the condition equates, `None` when it is not a plain equality join over an
    /// unfiltered table.
    pub pairs: Option<BTreeSet<Pair>>,
}

/// The `ORDER BY` and `LIMIT` of the report's final query.
#[derive(Debug, Clone, Default)]
pub(super) struct Ending {
    /// `(output name, descending)`; `None` when an entry is not an output column.
    pub order_by: Option<Vec<(String, bool)>>,
    pub limit: Option<String>,
    pub limit_unread: bool,
}

/// The input of one branch of the report.
#[derive(Debug, Clone, Default)]
pub(super) struct BranchShape {
    /// The base table the rows come from (lower case).
    pub driving: Option<String>,
    pub joins: Vec<ReportJoin>,
    /// Why the rows are not plain rows of the base table (with its joins).
    pub problems: Vec<String>,
    /// The relations from the report to the base table.
    pub trace: Vec<String>,
    /// The report does not group or aggregate.
    pub row_level: bool,
    /// `SELECT DISTINCT` on the final `SELECT`.
    pub distinct: bool,
    /// The branches are combined by a `UNION` that drops duplicates.
    pub union_distinct: bool,
    pub ending: Ending,
}

struct Env<'a> {
    name: String,
    query: &'a Query,
    parent: Option<Rc<Env<'a>>>,
}

type Scope<'a> = Option<Rc<Env<'a>>>;

#[derive(Clone)]
enum Relation<'a> {
    /// A table the project does not compute.
    Base(String),
    Query {
        query: &'a Query,
        scope: Scope<'a>,
        label: String,
    },
    Unknown(String),
}

fn lookup<'a>(scope: &Scope<'a>, name: &str) -> Option<(&'a Query, Scope<'a>)> {
    let mut current = scope.clone();
    while let Some(env) = current {
        if env.name == name {
            return Some((env.query, env.parent.clone()));
        }
        current = env.parent.clone();
    }
    None
}

fn with_ctes<'a>(query: &'a Query, scope: &Scope<'a>) -> Scope<'a> {
    let mut scope = scope.clone();
    for cte in query.with.iter().flat_map(|w| &w.ctes) {
        scope = Some(Rc::new(Env {
            name: cte.name.value.to_ascii_lowercase(),
            query: &cte.query,
            parent: scope,
        }));
    }
    scope
}

/// The `SELECT`s of a chain of set operations, in written order.
fn leaves<'a>(body: &'a SetExpr, out: &mut Vec<&'a SetExpr>, distinct: &mut bool) {
    match body {
        SetExpr::SetOperation {
            quantifier,
            left,
            right,
            ..
        } => {
            if !matches!(quantifier, SetQuantifier::All) {
                *distinct = true;
            }
            leaves(left, out, distinct);
            leaves(right, out, distinct);
        }
        other => out.push(other),
    }
}

struct Walker<'a> {
    pipeline: &'a Pipeline,
    branch: usize,
    shape: BranchShape,
}

/// The number of branches of the report's final `UNION` (1 when there is none).
pub(super) fn branch_count(pipeline: &Pipeline, model: &str) -> usize {
    let Some(query) = pipeline.model_query(model) else {
        return 1;
    };
    let mut out = Vec::new();
    leaves(&query.body, &mut out, &mut false);
    out.len()
}

/// The input of branch `branch` (from 0) of `model`.
pub(super) fn read(pipeline: &Pipeline, model: &str, branch: usize) -> BranchShape {
    let mut walker = Walker {
        pipeline,
        branch,
        shape: BranchShape::default(),
    };
    walker.shape.trace.push(model.to_string());
    match pipeline.model_query(model) {
        Some(query) => {
            walker.ending(query);
            walker.chain(query, &None, 0, None);
            walker.repeated_tables();
        }
        None => walker.problem("the report's SQL was not read"),
    }
    walker.shape
}

impl<'a> Walker<'a> {
    fn problem(&mut self, text: &str) {
        let text = text.to_string();
        if !self.shape.problems.contains(&text) {
            self.shape.problems.push(text);
        }
    }

    /// Columns are read by their base table, so a table read by two inputs makes them
    /// ambiguous: a column of the joined one may carry that side's filters.
    fn repeated_tables(&mut self) {
        let mut seen: BTreeSet<String> = self.shape.driving.iter().cloned().collect();
        let mut repeated = false;
        for join in &self.shape.joins {
            for table in &join.reads {
                repeated |= !seen.insert(table.clone());
            }
        }
        if repeated {
            self.problem("a table is read more than once, so its columns cannot be told apart");
        }
    }

    /// Every base table `relation` reads in a `FROM` or a join.
    fn reads(
        &mut self,
        relation: &Relation<'a>,
        depth: usize,
        out: &mut BTreeSet<String>,
    ) {
        match relation {
            Relation::Base(table) => {
                out.insert(table.clone());
            }
            Relation::Query { query, scope, .. } if depth < MAX_DEPTH => {
                let scope = with_ctes(query, scope);
                let mut bodies = Vec::new();
                leaves(&query.body, &mut bodies, &mut false);
                for body in bodies {
                    match body {
                        SetExpr::Select(select) => {
                            for from in &select.from {
                                let factors = std::iter::once(&from.relation)
                                    .chain(from.joins.iter().map(|j| &j.relation));
                                for factor in factors {
                                    let (next, _) = self.relation(factor, &scope);
                                    self.reads(&next, depth + 1, out);
                                }
                            }
                        }
                        SetExpr::Query(query) => {
                            let next = Relation::Query {
                                query,
                                scope: scope.clone(),
                                label: String::new(),
                            };
                            self.reads(&next, depth + 1, out);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn ending(&mut self, query: &'a Query) {
        let outputs: Vec<String> = {
            let mut body = &query.body;
            while let SetExpr::SetOperation { left, .. } = body {
                body = left;
            }
            match body {
                SetExpr::Select(s) => s
                    .projection
                    .iter()
                    .filter_map(SelectItem::output_name)
                    .collect(),
                _ => Vec::new(),
            }
        };
        if !query.order_by.is_empty() {
            let entries = query
                .order_by
                .iter()
                .map(|o| {
                    let name = match o.expr.unnested() {
                        Expr::Literal(Literal::Int(n)) => n
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| outputs.get(n.checked_sub(1)?).cloned()),
                        e => column_parts(e).and_then(|parts| {
                            let last = parts.last()?;
                            outputs
                                .iter()
                                .find(|o| o.eq_ignore_ascii_case(last))
                                .cloned()
                        }),
                    };
                    (o.nulls_first.is_none() && o.collate.is_none())
                        .then_some(name)
                        .flatten()
                        .map(|n| (n, o.asc == Some(false)))
                })
                .collect::<Option<Vec<_>>>();
            self.shape.ending.order_by = entries;
            if self.shape.ending.order_by.is_none() {
                self.shape.ending.order_by = Some(Vec::new());
                self.shape.ending.limit_unread = true;
            }
        }
        if let Some(limit) = &query.limit {
            match (limit.count.unnested(), &limit.offset) {
                (Expr::Literal(Literal::Int(n)), None) => {
                    self.shape.ending.limit = Some(n.clone())
                }
                _ => self.shape.ending.limit_unread = true,
            }
        }
    }

    /// The `SELECT` that writes the rows of `query`, with the names in scope there.
    fn select(
        &mut self,
        query: &'a Query,
        scope: &Scope<'a>,
        top: bool,
        aggregated: bool,
    ) -> Option<(&'a Select, Scope<'a>)> {
        let scope = with_ctes(query, scope);
        if !query.pipes.is_empty() {
            self.problem("a pipe query is not read");
            return None;
        }
        if !top && (query.limit.is_some()) {
            self.problem("a LIMIT below the final SELECT picks some of the rows");
        }
        let mut body = &query.body;
        if matches!(body, SetExpr::SetOperation { .. }) {
            let mut branches = Vec::new();
            let mut distinct = false;
            leaves(body, &mut branches, &mut distinct);
            if distinct {
                if top {
                    self.shape.union_distinct = true;
                } else {
                    self.problem("a UNION that drops duplicates reshapes the rows");
                }
            }
            if aggregated {
                self.problem("an aggregate reads the rows of a UNION");
            }
            body = branches.get(self.branch).or_else(|| branches.first())?;
        }
        match body {
            SetExpr::Select(s) => Some((s, scope)),
            SetExpr::Query(q) => self.select(q, &scope, top, aggregated),
            _ => {
                self.problem("part of the query is not a SELECT");
                None
            }
        }
    }

    fn relation(&mut self, factor: &'a TableFactor, scope: &Scope<'a>) -> (Relation<'a>, String) {
        if matches!(
            factor,
            TableFactor::Table {
                sample: Some(_),
                ..
            } | TableFactor::Table {
                system_time: Some(_),
                ..
            } | TableFactor::Derived {
                sample: Some(_),
                ..
            }
        ) {
            self.problem("a table is sampled or read as of another time");
        }
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let parts = name.parts();
                let last = parts.last().cloned().unwrap_or_default();
                let alias = alias
                    .as_ref()
                    .map_or(last.clone(), |a| a.value.clone())
                    .to_ascii_lowercase();
                if parts.len() == 1 {
                    if let Some((query, scope)) = lookup(scope, &last.to_ascii_lowercase()) {
                        return (
                            Relation::Query {
                                query,
                                scope,
                                label: last,
                            },
                            alias,
                        );
                    }
                }
                let dotted = parts.join(".");
                let key = self.pipeline.resolve(&dotted);
                let computed = key.as_ref().and_then(|k| {
                    let model = self.pipeline.models.get(k)?;
                    model
                        .is_query()
                        .then(|| self.pipeline.model_query(k))
                        .flatten()
                        .map(|q| (k.clone(), q))
                });
                match computed {
                    Some((label, query)) => (
                        Relation::Query {
                            query,
                            scope: None,
                            label,
                        },
                        alias,
                    ),
                    None => (
                        Relation::Base(key.unwrap_or(dotted).to_ascii_lowercase()),
                        alias,
                    ),
                }
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.to_ascii_lowercase())
                    .unwrap_or_default();
                (
                    Relation::Query {
                        query: subquery,
                        scope: scope.clone(),
                        label: "subquery".into(),
                    },
                    alias,
                )
            }
            _ => (
                Relation::Unknown("an UNNEST or table function".into()),
                String::new(),
            ),
        }
    }

    /// Follows the first `FROM` item down to the base table. `aggregated` is the depth of the
    /// first `SELECT` that aggregates.
    fn chain(
        &mut self,
        query: &'a Query,
        scope: &Scope<'a>,
        depth: usize,
        aggregated: Option<usize>,
    ) {
        if depth > MAX_DEPTH {
            self.problem("the query is nested too deeply");
            return;
        }
        let top = depth == 0;
        let Some((select, scope)) = self.select(query, scope, top, aggregated.is_some()) else {
            return;
        };
        let aggregates = select.group_by.is_some()
            || select.projection.iter().any(|item| {
                matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(expr))
            });
        if top {
            self.shape.row_level = !aggregates;
            self.shape.distinct = select.distinct;
        }
        if aggregated.is_some() {
            if aggregates || select.distinct {
                self.problem(
                    "rows are already aggregated or deduplicated before the report aggregates them",
                );
            }
        } else if select.distinct && !top {
            self.problem("a SELECT DISTINCT below the final SELECT drops rows");
        }
        if select.qualify.is_some() {
            self.problem("a QUALIFY keeps some of the rows");
        }
        let aggregated = aggregated.or(aggregates.then_some(depth));
        let [from] = select.from.as_slice() else {
            self.problem(if select.from.is_empty() {
                "the query reads no table"
            } else {
                "a comma join pairs rows"
            });
            return;
        };
        let (first, first_alias) = self.relation(&from.relation, &scope);
        let mut inputs: Vec<(String, Relation<'a>)> = vec![(first_alias, first.clone())];
        for join in &from.joins {
            if aggregated.is_some_and(|a| a > depth) {
                self.problem("a join is applied to rows that are already aggregated");
            }
            self.join(join, &scope, &mut inputs);
        }
        match first {
            Relation::Base(table) => {
                self.shape.trace.push(table.clone());
                self.shape.driving = Some(table);
            }
            Relation::Query {
                query,
                scope,
                label,
            } => {
                self.shape.trace.push(label);
                self.chain(query, &scope, depth + 1, aggregated);
            }
            Relation::Unknown(why) => self.problem(&format!("{why} is not read")),
        }
    }

    fn join(
        &mut self,
        join: &'a Join,
        scope: &Scope<'a>,
        inputs: &mut Vec<(String, Relation<'a>)>,
    ) {
        let (relation, alias) = self.relation(&join.relation, scope);
        let name = match &relation {
            Relation::Base(t) => t.clone(),
            Relation::Query { label, .. } => label.to_ascii_lowercase(),
            Relation::Unknown(why) => why.clone(),
        };
        // An inner join's dropped rows are part of the column's row filters.
        if !matches!(join.kind, JoinKind::Inner | JoinKind::Left) {
            self.problem("a RIGHT, FULL or CROSS join changes which rows the report reads");
        }
        let mut reads = BTreeSet::new();
        self.reads(&relation, 0, &mut reads);
        let whole = self.unfiltered(&relation, 0);
        let pairs = (!join.natural && whole.is_some())
            .then(|| self.equalities(&join.constraint, inputs, &alias, &relation))
            .flatten();
        self.shape.trace.push(format!("join {name}"));
        self.shape.joins.push(ReportJoin {
            reads,
            pairs,
        });
        inputs.push((alias, relation));
    }

    /// The table `relation` has every row of, once.
    fn unfiltered(&mut self, relation: &Relation<'a>, depth: usize) -> Option<String> {
        match relation {
            Relation::Base(table) => Some(table.clone()),
            Relation::Query { query, scope, .. } if depth < MAX_DEPTH => {
                if query.limit.is_some() || matches!(query.body, SetExpr::SetOperation { .. }) {
                    return None;
                }
                let (select, scope) = self.select(query, scope, false, false)?;
                if select.distinct
                    || select.where_clause.is_some()
                    || select.group_by.is_some()
                    || select.having.is_some()
                    || select.qualify.is_some()
                    || select.projection.iter().any(|item| {
                        matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(expr))
                    })
                {
                    return None;
                }
                let [from] = select.from.as_slice() else {
                    return None;
                };
                if !from.joins.is_empty() {
                    return None;
                }
                let (next, _) = self.relation(&from.relation, &scope);
                self.unfiltered(&next, depth + 1)
            }
            _ => None,
        }
    }

    /// The base column (`col:<table>.<column>`) `column` of `relation` passes on unchanged.
    fn base_column(
        &mut self,
        relation: &Relation<'a>,
        column: &str,
        depth: usize,
    ) -> Option<String> {
        match relation {
            Relation::Base(table) => {
                Some(format!("col:{table}.{}", column.to_ascii_lowercase()))
            }
            Relation::Query { query, scope, .. }
                if depth < MAX_DEPTH && !matches!(query.body, SetExpr::SetOperation { .. }) =>
            {
                let (select, scope) = self.select(query, scope, false, false)?;
                let [from] = select.from.as_slice() else {
                    return None;
                };
                let mut inputs = vec![self.relation(&from.relation, &scope)];
                for join in &from.joins {
                    inputs.push(self.relation(&join.relation, &scope));
                }
                for item in &select.projection {
                    match item {
                        SelectItem::Expr { expr, .. }
                            if item
                                .output_name()
                                .is_some_and(|n| n.eq_ignore_ascii_case(column)) =>
                        {
                            let parts = column_parts(expr.unnested())?;
                            let (source, name) = match parts.as_slice() {
                                [name] => match inputs.as_slice() {
                                    [(only, _)] => (only.clone(), name.to_string()),
                                    _ => return None,
                                },
                                [alias, name] => (inputs
                                    .iter()
                                    .find(|(_, a)| a.eq_ignore_ascii_case(alias))
                                    .map(|(r, _)| r.clone())?, name.to_string()),
                                _ => return None,
                            };
                            return self.base_column(&source, &name, depth + 1);
                        }
                        _ => {}
                    }
                }
                let starred = select.projection.iter().any(|item| {
                    matches!(item, SelectItem::Wildcard(options)
                        if !options.except.iter().any(|c| c.value.eq_ignore_ascii_case(column))
                            && !options.replace.iter().any(|r| {
                                r.alias
                                    .as_ref()
                                    .is_some_and(|a| a.value.eq_ignore_ascii_case(column))
                            }))
                });
                match (starred, inputs.as_slice()) {
                    (true, [(only, _)]) => self.base_column(&only.clone(), column, depth + 1),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The column pairs of a join condition that is only equalities between the joined relation
    /// and an earlier one.
    fn equalities(
        &mut self,
        constraint: &'a JoinConstraint,
        inputs: &[(String, Relation<'a>)],
        alias: &str,
        joined: &Relation<'a>,
    ) -> Option<BTreeSet<Pair>> {
        let mut out = BTreeSet::new();
        match constraint {
            JoinConstraint::Using(columns) => {
                let [(_, first)] = inputs else {
                    return None;
                };
                for c in columns {
                    let a = self.base_column(first, &c.value, 0)?;
                    let b = self.base_column(joined, &c.value, 0)?;
                    out.insert(pair(a, b));
                }
            }
            JoinConstraint::On(on) => {
                for conjunct in split_and(on) {
                    let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } = conjunct.unnested()
                    else {
                        return None;
                    };
                    let mut sides = Vec::new();
                    for side in [left, right] {
                        let parts = column_parts(side.unnested())?;
                        let [qualifier, column] = parts.as_slice() else {
                            return None;
                        };
                        if qualifier.eq_ignore_ascii_case(alias) {
                            sides.push((true, self.base_column(joined, column, 0)?));
                        } else {
                            let (_, relation) = inputs
                                .iter()
                                .find(|(a, _)| a.eq_ignore_ascii_case(qualifier))?;
                            sides.push((false, self.base_column(relation, column, 0)?));
                        }
                    }
                    if sides[0].0 == sides[1].0 {
                        return None;
                    }
                    let b = sides.pop()?.1;
                    let a = sides.pop()?.1;
                    out.insert(pair(a, b));
                }
            }
            JoinConstraint::None => return None,
        }
        (!out.is_empty()).then_some(out)
    }
}
