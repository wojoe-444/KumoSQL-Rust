//! The rewrite that keeps a model's own query.
//!
//! [`super::plan::thin`] rebuilds a model from its flattened reading, which a `DISTINCT`, a rollup
//! of a rollup, a `QUALIFY` or a ranked lookup does not survive. This edits the query as written
//! instead: in each `SELECT` that writes joins of the base, the tables the base covers become one
//! read of it, and every other join, clause and outer scope stays. Which tables are covered is
//! decided by the same [`fit`] the flattened route uses, on those tables alone.
//!
//! A subquery inside an expression stays too; only the columns of covered tables it reads from the
//! `SELECT` around it are renamed.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use kumosql_pipeline::sqlutil::{
    and_all, children_mut, has_aggregate, has_subquery, has_window, is_aggregate_call, is_column,
    replace_columns, split_and_opt, visit_columns,
};
use kumosql_sql::ast::*;
use kumosql_sql::printer::query_to_sql;

use super::per_table::{Gains, BY_TABLE};
use super::plan::{column_name, fit, matched_rows, thin, Base, Facts, Fit, CORE};
use super::trace::{
    column, column_of, equality, nodes_of, plain_text, renumber, unresolved, Env, Naming, Node,
    Rel, Source, Step, Tracer,
};
use super::{Engine, Serving};

/// Marks a column of the base while the rest of an expression is still the model's own.
const MARK: &str = "~core";

/// A model's own query over a base.
pub(super) struct Rewrite {
    pub query: Query,
    /// What it takes for granted.
    pub notes: BTreeSet<String>,
    /// Base columns it reads.
    pub reads: BTreeSet<String>,
    /// Base nodes it relies on.
    pub places: BTreeSet<usize>,
}

/// Rewrite `query` over `base`, adding to `base` the columns it lacks and the cluster's `shared`
/// expressions it computes. `Err` says why no `SELECT` of the query could be read from the base.
pub(super) fn rewrite(
    query: &Query,
    tracer: &mut Tracer<'_>,
    base: &mut Base,
    facts: &Facts<'_>,
    shared: &BTreeSet<String>,
) -> Result<Rewrite, BTreeSet<String>> {
    if query.is_pipe() {
        return Err(BTreeSet::from(["uses pipe syntax".to_string()]));
    }
    if !base.blockers.is_empty() {
        return Err(BTreeSet::from([
            "the base cannot be followed whole".to_string()
        ]));
    }
    let mut walk = Walk {
        tracer,
        base,
        facts,
        shared,
        rewritten: 0,
        refused: BTreeSet::new(),
        notes: BTreeSet::new(),
        reads: BTreeSet::new(),
        places: BTreeSet::new(),
        wanted: BTreeSet::new(),
    };
    let mut out = query.clone();
    walk.query(&mut out, &Env::new(), false);
    if walk.rewritten == 0 {
        if walk.refused.is_empty() {
            walk.refused
                .insert("writes none of the base's joins in one SELECT".into());
        }
        return Err(walk.refused);
    }
    // a `SELECT` the base does not fit still reads its own tables
    let partly: Vec<String> = walk
        .refused
        .iter()
        .map(|why| format!("one SELECT keeps its own joins: {why}"))
        .collect();
    walk.notes.extend(partly);
    if kumosql_sql::parse_query(&query_to_sql(&out)).is_err() {
        return Err(BTreeSet::from([
            "the rewrite could not be written back as SQL".to_string(),
        ]));
    }
    Ok(Rewrite {
        query: out,
        notes: walk.notes,
        reads: walk.reads,
        places: walk.places,
    })
}

/// Whether a model says `DISTINCT` of its own rows, which [`thin`] would write as a `GROUP BY`.
fn says_distinct(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(s) => s.distinct,
        SetExpr::Query(q) => says_distinct(&q.body),
        SetExpr::SetOperation { left, right, .. } => says_distinct(left) || says_distinct(right),
        SetExpr::From(_) => false,
    }
}

/// One item of a `FROM` clause, read on its own.
struct Factor {
    /// Lower-case name its columns are qualified with; empty when it has none.
    alias: String,
    /// Its own reading, node numbers from 0.
    rel: Rel,
    /// How it joins the items before it (`Cross` for the first and for comma items).
    kind: JoinKind,
    relation: TableFactor,
    /// The conditions of its `ON`, or those its `USING` stands for.
    on: Vec<Expr>,
    using: bool,
    /// The base can stand for it.
    coverable: bool,
    unnest: bool,
}

/// The items of one `FROM` clause, to resolve names against.
struct Names {
    factors: Vec<Factor>,
    /// `USING` columns: the item an unqualified name reads.
    using: BTreeMap<String, usize>,
}

/// What a column reference names.
struct Named {
    factor: usize,
    column: String,
    /// Field names after the column.
    rest: Vec<Ident>,
    qualified: bool,
}

pub(super) fn parts_of(e: &Expr) -> Vec<Ident> {
    let mut tail: Vec<Ident> = Vec::new();
    let mut at = e.unnested();
    while let Expr::FieldAccess { expr, field } = at {
        tail.insert(0, field.clone());
        at = expr.unnested();
    }
    let mut parts = match at {
        Expr::Identifier(i) => vec![i.clone()],
        Expr::CompoundIdentifier(p) => p.clone(),
        _ => Vec::new(),
    };
    parts.extend(tail);
    parts
}

fn compound(mut head: Vec<Ident>, tail: &[Ident]) -> Expr {
    head.extend(tail.iter().cloned());
    match head.len() {
        1 => Expr::Identifier(head.remove(0)),
        _ => Expr::CompoundIdentifier(head),
    }
}

impl Names {
    fn resolve(&self, parts: &[Ident]) -> Option<Named> {
        let first = parts.first()?.value.to_lowercase();
        if parts.len() > 1 {
            if let Some(factor) = self.factors.iter().position(|f| f.alias == first) {
                return Some(Named {
                    factor,
                    column: parts[1].value.to_lowercase(),
                    rest: parts[2..].to_vec(),
                    qualified: true,
                });
            }
        }
        let holds = |f: &Factor| f.rel.columns.iter().any(|(c, _)| *c == first);
        let open = |f: &Factor| {
            f.rel
                .open
                .iter()
                .any(|o| !o.known && !o.except.contains(&first))
        };
        let pick = |wanted: &dyn Fn(&Factor) -> bool| -> Option<usize> {
            let mut all = (0..self.factors.len()).filter(|&i| wanted(&self.factors[i]));
            match (all.next(), all.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        };
        let listed = self.factors.iter().any(holds);
        let factor = match self.using.get(&first) {
            Some(&factor) => factor,
            None if listed => pick(&holds)?,
            None => pick(&open)?,
        };
        Some(Named {
            factor,
            column: first,
            rest: parts[1..].to_vec(),
            qualified: false,
        })
    }

    /// The items `e` reads; `None` when a name could not be told.
    fn read_by(&self, e: &Expr) -> Option<BTreeSet<usize>> {
        let mut out = BTreeSet::new();
        let mut unknown = false;
        visit_columns(e, &mut |c| match self.resolve(&parts_of(c)) {
            Some(named) => {
                out.insert(named.factor);
            }
            None => unknown = true,
        });
        (!unknown).then_some(out)
    }
}

/// The covered items as one relation over their tables.
struct Covered {
    rel: Rel,
    /// Each covered item's first node.
    offsets: BTreeMap<usize, usize>,
}

struct Walk<'a, 'p, 'f> {
    tracer: &'a mut Tracer<'p>,
    base: &'a mut Base,
    facts: &'a Facts<'f>,
    shared: &'a BTreeSet<String>,
    /// `SELECT`s read from the base.
    rewritten: usize,
    refused: BTreeSet<String>,
    notes: BTreeSet<String>,
    reads: BTreeSet<String>,
    places: BTreeSet<usize>,
    /// `(item, column)` the current `SELECT` reads: `fit` must see them, or it would take a copy
    /// of a table that lacks one of them for the table.
    wanted: BTreeSet<(usize, String)>,
}

/// Table names a query body and its order read, lower-case, single-part ones only.
fn names_read(q: &Query, out: &mut BTreeSet<String>) {
    let mut copy = q.clone();
    copy.visit_tables_mut(&mut |factor, _| {
        if let TableFactor::Table { name, .. } = factor {
            if let [only] = name.parts().as_slice() {
                out.insert(only.to_lowercase());
            }
        }
    });
}

/// The CTEs of `q` that nothing after them reads.
fn unread(q: &Query) -> BTreeSet<String> {
    let Some(with) = &q.with else {
        return BTreeSet::new();
    };
    let mut body = q.clone();
    body.with = None;
    let mut read = BTreeSet::new();
    names_read(&body, &mut read);
    let mut out = BTreeSet::new();
    for cte in with.ctes.iter().rev() {
        let name = cte.name.value.to_lowercase();
        if read.contains(&name) {
            names_read(&cte.query, &mut read);
        } else {
            out.insert(name);
        }
    }
    out
}

/// The query of an expression that is a subquery.
fn subquery_mut(e: &mut Expr) -> Option<&mut Query> {
    match e {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => Some(q),
        Expr::InSubquery { subquery, .. } => Some(subquery),
        _ => None,
    }
}

/// What the subqueries of an expression read and name themselves, lower-case.
#[derive(Default)]
struct Inner {
    /// Table aliases and CTEs, which hide the same names outside.
    names: BTreeSet<String>,
    /// Columns the subquery's own select lists give.
    columns: BTreeSet<String>,
    tables: Vec<TableFactor>,
    /// Names unnested or read as a table by path, both of which may be outer columns.
    arrays: BTreeSet<String>,
    paths: BTreeSet<String>,
    /// Aliases whose every column is selected.
    stars: BTreeSet<String>,
    /// Some item's columns are not known.
    open: bool,
}

impl Visitor for Inner {
    fn visit_query(&mut self, q: &Query) {
        let ctes = q.with.iter().flat_map(|w| &w.ctes);
        self.names.extend(ctes.map(|c| c.name.value.to_lowercase()));
        self.open |= q.is_pipe();
    }

    fn visit_select(&mut self, s: &Select) {
        for item in &s.projection {
            self.columns
                .extend(item.output_name().map(|n| n.to_lowercase()));
            if let SelectItem::QualifiedWildcard { qualifier, .. } = item {
                let first = parts_of(qualifier).first().map(|p| p.value.to_lowercase());
                self.stars.extend(first);
            }
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        let alias = factor.alias().map(|a| a.value.to_lowercase());
        match factor {
            TableFactor::Table { name, .. } => {
                let parts = name.parts();
                if parts.len() > 1 {
                    self.paths.insert(parts[0].to_lowercase());
                }
                let last = parts.last().map(|p| p.to_lowercase());
                self.names.extend(alias.or(last));
                self.tables.push(factor.clone());
                return;
            }
            TableFactor::Unnest { array, .. } => {
                if let [only] = parts_of(array).as_slice() {
                    self.arrays.insert(only.value.to_lowercase());
                }
                self.open = true;
            }
            TableFactor::Derived { .. } | TableFactor::NestedJoin { .. } => {}
            _ => self.open = true,
        }
        self.names.extend(alias);
    }
}

/// Every `(item, column)` one `SELECT` and its order read, a star reading all its item's columns.
fn columns_read(s: &Select, order: &[OrderByExpr], names: &Names) -> BTreeSet<(usize, String)> {
    let mut written: Vec<&Expr> = Vec::new();
    let mut stars = false;
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr, .. } => written.push(expr),
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. } => stars = true,
        }
    }
    written.extend(s.where_clause.iter());
    written.extend(s.having.iter());
    written.extend(s.qualify.iter());
    if let Some(GroupBy::Items(items)) = &s.group_by {
        written.extend(items.iter().filter_map(|item| match item {
            GroupByItem::Expr(e) => Some(e),
            _ => None,
        }));
    }
    for window in &s.window {
        written.extend(&window.spec.partition_by);
        written.extend(window.spec.order_by.iter().map(|o| &o.expr));
    }
    written.extend(order.iter().map(|o| &o.expr));
    written.extend(names.factors.iter().flat_map(|f| &f.on));
    let mut out = BTreeSet::new();
    for e in written {
        visit_columns(e, &mut |c| {
            if let Some(named) = names.resolve(&parts_of(c)) {
                out.insert((named.factor, named.column.to_lowercase()));
            }
        });
        if has_subquery(e) {
            walk_expr_mut(&mut e.clone(), true, &mut |c| {
                if let Some(named) = names.resolve(&parts_of(c)).filter(|n| n.qualified) {
                    out.insert((named.factor, named.column));
                }
            });
        }
    }
    if stars {
        for (k, factor) in names.factors.iter().enumerate() {
            let listed = factor.rel.columns.iter().map(|(n, _)| (k, n.clone()));
            out.extend(listed);
        }
    }
    out
}

impl Tracer<'_> {
    /// Whether every output column has a name of its own that the check can compare.
    pub fn names_columns(&mut self, query: &Query) -> bool {
        let mut first = &query.body;
        loop {
            match first {
                SetExpr::SetOperation { left, .. } => first = left,
                SetExpr::Query(q) if q.with.is_none() => first = &q.body,
                _ => break,
            }
        }
        let SetExpr::Select(select) = first else {
            return false;
        };
        let anonymous = select
            .projection
            .iter()
            .any(|p| !p.is_star() && p.output_name().is_none());
        let mut alone = Query::from_select((**select).clone());
        alone.with.clone_from(&query.with);
        let rel = self.query(&alone, &Env::new());
        let mut seen = BTreeSet::new();
        !anonymous
            && rel.open.iter().all(|o| o.known)
            && rel
                .columns
                .iter()
                .all(|(name, _)| seen.insert(name.clone()))
    }
}

impl Walk<'_, '_, '_> {
    fn query(&mut self, q: &mut Query, env: &Env, limited: bool) {
        if q.is_pipe() {
            return;
        }
        let limited = limited || q.limit.is_some();
        let before = self.rewritten;
        let unread_before = unread(q);
        let mut local = env.clone();
        if let Some(with) = &mut q.with {
            if with.recursive {
                self.refused.insert("reads a recursive table".into());
                return;
            }
            for cte in &mut with.ctes {
                let original = (*cte.query).clone();
                self.query(&mut cte.query, &local, limited);
                let rel = self.tracer.query(&original, &local);
                local.insert(cte.name.value.to_lowercase(), Rc::new(rel));
            }
        }
        self.body(&mut q.body, &mut q.order_by, &local, limited);
        if self.rewritten > before {
            // a CTE that only named a table the base now stands for is dropped
            let unused = unread(q);
            if let Some(with) = &mut q.with {
                with.ctes.retain(|c| {
                    let name = c.name.value.to_lowercase();
                    !unused.contains(&name) || unread_before.contains(&name)
                });
                if with.ctes.is_empty() {
                    q.with = None;
                }
            }
        }
    }

    fn body(&mut self, body: &mut SetExpr, order: &mut [OrderByExpr], env: &Env, limited: bool) {
        match body {
            SetExpr::Select(s) => self.select(s, order, env, limited),
            SetExpr::Query(inner) => self.query(inner, env, limited),
            SetExpr::SetOperation { left, right, .. } => {
                self.body(left, &mut [], env, limited);
                self.body(right, &mut [], env, limited);
            }
            SetExpr::From(_) => {}
        }
    }

    /// Read one `FROM` item, rewriting inside it first.
    fn factor(
        &mut self,
        relation: &mut TableFactor,
        kind: JoinKind,
        env: &Env,
        limited: bool,
    ) -> Factor {
        let written = relation.clone();
        let (mut rel, mut alias) = self.tracer.factor(&written, env);
        let outer = kind == JoinKind::Left;
        if outer && !rel.clone().fits_outer_join() {
            if let Some(leaf) = self.tracer.model_leaf(&written, env) {
                rel = leaf;
            }
        }
        let before = self.rewritten;
        let coverable = match relation {
            TableFactor::Table {
                name,
                system_time: None,
                sample: None,
                ..
            } => {
                let parts = name.parts();
                let cte = parts.len() == 1 && env.contains_key(&parts[0].to_lowercase());
                !cte || rel.nodes.len() == 1
            }
            TableFactor::Derived {
                subquery,
                sample: None,
                ..
            } => {
                self.query(subquery, env, limited);
                self.rewritten == before && rel.nodes.len() == 1
            }
            _ => false,
        };
        if let TableFactor::Table { name, alias: a, .. } = relation {
            if a.is_none() {
                alias = name
                    .parts()
                    .last()
                    .map(|p| p.to_lowercase())
                    .unwrap_or_default();
            }
        }
        let mut sealed = rel.clone();
        let sealable = if outer {
            sealed.seal(true) && sealed.clone().fits_outer_join()
        } else {
            sealed.seal(false)
        };
        let coverable = coverable
            && sealable
            && !sealed.limited
            && sealed.group.is_none()
            && sealed.blockers.is_empty()
            // a column computed under an outer join is NULL where the base would compute it
            && (!outer || sealed.columns.iter().all(|(_, e)| column_of(e).is_some()))
            && sealed.nodes.iter().all(|n| self.in_base(n, &sealed.nodes));
        Factor {
            alias,
            rel: if coverable { sealed } else { rel },
            kind,
            unnest: matches!(relation, TableFactor::Unnest { .. }),
            relation: relation.clone(),
            on: Vec::new(),
            using: false,
            coverable,
        }
    }

    /// Whether the base reads the table of `node` with the same conditions on it.
    fn in_base(&self, node: &Node, nodes: &[Node]) -> bool {
        let conditions = |n: &Node, nodes: &[Node]| -> BTreeSet<String> {
            n.filters
                .iter()
                .chain(&n.qualify)
                .map(|e| plain_text(e, nodes))
                .collect()
        };
        let wanted = conditions(node, nodes);
        self.base
            .nodes
            .iter()
            .any(|b| b.table == node.table && conditions(b, &self.base.nodes) == wanted)
    }

    /// The items of a `SELECT`'s `FROM`, or why they cannot be read.
    fn factors(&mut self, s: &mut Select, env: &Env, limited: bool) -> Option<Names> {
        let mut names = Names {
            factors: Vec::new(),
            using: BTreeMap::new(),
        };
        let mut odd = None;
        for item in &mut s.from {
            let factor = self.factor(&mut item.relation, JoinKind::Cross, env, limited);
            names.factors.push(factor);
            for join in &mut item.joins {
                let mut factor = self.factor(&mut join.relation, join.kind, env, limited);
                if join.natural {
                    odd = Some("uses a natural join");
                }
                if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
                    odd = Some("uses a full or right join");
                }
                match &join.constraint {
                    JoinConstraint::On(e) => {
                        factor.on = split_and_opt(Some(e)).into_iter().cloned().collect();
                    }
                    JoinConstraint::Using(columns) => {
                        factor.using = true;
                        for name in columns {
                            let lower = name.value.to_lowercase();
                            let left = names.resolve(std::slice::from_ref(name));
                            let right = (!factor.alias.is_empty())
                                .then(|| factor.alias.clone())
                                .zip(left);
                            let Some((alias, left)) = right else {
                                odd = Some("joins USING a column whose table is unknown");
                                continue;
                            };
                            let left_alias = names.factors[left.factor].alias.clone();
                            if left_alias.is_empty() {
                                odd = Some("joins USING a column of a table without a name");
                                continue;
                            }
                            factor.on.push(Expr::binary(
                                Expr::compound(&[&left_alias, &lower]),
                                BinaryOperator::Eq,
                                Expr::compound(&[&alias, &lower]),
                            ));
                            names.using.insert(lower, left.factor);
                        }
                    }
                    JoinConstraint::None => {}
                }
                names.factors.push(factor);
            }
        }
        if names
            .factors
            .iter()
            .any(|f| matches!(f.relation, TableFactor::NestedJoin { .. }))
        {
            odd = Some("reads a parenthesized join");
        }
        match odd {
            Some(why) => {
                if names.factors.iter().any(|f| f.coverable) {
                    self.refused.insert(why.into());
                }
                None
            }
            None => Some(names),
        }
    }

    /// `e`, a column-only reading of the covered items, on their nodes. `None` when a name in it
    /// is not a column of a covered item.
    fn traced(&self, e: &Expr, names: &Names, covered: &Covered) -> Option<Expr> {
        let mut out = e.clone();
        replace_columns::<()>(&mut out, &mut |c| {
            let named = names.resolve(&parts_of(c)).ok_or(())?;
            let offset = *covered.offsets.get(&named.factor).ok_or(())?;
            let rel = &names.factors[named.factor].rel;
            let source = Source::new(String::new(), rel);
            let found = self
                .tracer
                .lookup(&named.column, &source, rel, true)
                .ok_or(())?;
            let found = renumber(&found, &|n| n + offset);
            Ok(match found {
                found if named.rest.is_empty() => found,
                Expr::CompoundIdentifier(mut p) => {
                    p.extend(
                        named
                            .rest
                            .iter()
                            .map(|i| Ident::new(i.value.to_lowercase())),
                    );
                    Expr::CompoundIdentifier(p)
                }
                other => named.rest.iter().fold(other, |e, f| Expr::FieldAccess {
                    expr: Box::new(e),
                    field: f.clone(),
                }),
            })
        })
        .ok()?;
        Some(out)
    }

    /// The covered items `set` as one relation.
    fn relation(
        &mut self,
        set: &[usize],
        names: &Names,
        filters: &[Expr],
    ) -> Result<Covered, BTreeSet<String>> {
        let mut covered = Covered {
            rel: Rel::default(),
            offsets: BTreeMap::new(),
        };
        let unknown =
            || BTreeSet::from(["has a condition on a column whose table is unknown".to_string()]);
        for &k in set {
            let factor = &names.factors[k];
            let offset = covered.rel.nodes.len();
            let rel = factor.rel.renumbered(offset);
            covered.offsets.insert(k, offset);
            covered.rel.filters.extend(rel.filters);
            covered.rel.nodes.extend(rel.nodes);
            let within: Vec<&Expr> = factor
                .on
                .iter()
                .filter(|c| {
                    names
                        .read_by(c)
                        .is_some_and(|r| r.iter().all(|f| covered.offsets.contains_key(f)))
                })
                .collect();
            let outer = factor.kind == JoinKind::Left;
            if offset > 0 {
                covered.rel.nodes[offset].step = Some(Step {
                    kind: if outer {
                        JoinKind::Left
                    } else {
                        JoinKind::Cross
                    },
                    on: Vec::new(),
                    extra: Vec::new(),
                });
            }
            for c in within {
                let c = self.traced(c, names, &covered).ok_or_else(unknown)?;
                if !outer {
                    self.tracer.condition(&mut covered.rel, c);
                    continue;
                }
                let pair = equality(&c).and_then(|(a, b)| {
                    let (na, nb) = (nodes_of(&a), nodes_of(&b));
                    let mine = |n: &BTreeSet<usize>| n.len() == 1 && n.contains(&offset);
                    let earlier =
                        |n: &BTreeSet<usize>| n.len() == 1 && n.iter().all(|x| *x < offset);
                    if mine(&na) && earlier(&nb) {
                        Some((a, b))
                    } else if mine(&nb) && earlier(&na) {
                        Some((b, a))
                    } else {
                        None
                    }
                });
                if let Some(step) = covered.rel.nodes[offset].step.as_mut() {
                    match pair {
                        Some(pair) => step.on.push(pair),
                        None => step.extra.push(c),
                    }
                }
            }
        }
        // what a subquery compares with is no condition the base could repeat
        for c in filters.iter().filter(|c| !has_subquery(c)) {
            let within = names
                .read_by(c)
                .is_some_and(|r| r.iter().all(|f| covered.offsets.contains_key(f)));
            if within {
                let c = self.traced(c, names, &covered).ok_or_else(unknown)?;
                self.tracer.condition(&mut covered.rel, c);
            }
        }
        for (k, column) in &self.wanted {
            let (Some(&offset), factor) = (covered.offsets.get(k), &names.factors[*k]) else {
                continue;
            };
            let source = Source::new(String::new(), &factor.rel);
            if let Some(e) = self.tracer.lookup(column, &source, &factor.rel, true) {
                let e = renumber(&e, &|n| n + offset);
                covered.rel.columns.push((column.clone(), e));
            }
        }
        Ok(covered)
    }

    /// `set` without the items whose own join condition reaches outside it and cannot move.
    fn closed(&self, mut set: Vec<usize>, names: &Names) -> Vec<usize> {
        loop {
            let inside: BTreeSet<usize> = set.iter().copied().collect();
            let stays = |at: usize, k: usize| {
                let factor = &names.factors[k];
                let reaches_out = factor.on.iter().any(|c| {
                    !names
                        .read_by(c)
                        .is_some_and(|r| r.iter().all(|f| inside.contains(f)))
                });
                // the first one read from the base has nothing covered to be outer joined to
                !(factor.kind == JoinKind::Left && (reaches_out || at == 0 && k > 0))
            };
            let kept: Vec<usize> = set
                .iter()
                .enumerate()
                .filter(|&(at, &k)| stays(at, k))
                .map(|(_, &k)| k)
                .collect();
            if kept.len() == set.len() {
                return kept;
            }
            set = kept;
        }
    }

    /// The covered items of a `SELECT`, with where each sits in the base.
    fn cover(&mut self, names: &Names, filters: &[Expr]) -> Option<(Vec<usize>, Covered, Fit)> {
        let needed = self.base.nodes.len().min(2);
        let mut set: Vec<usize> = (0..names.factors.len())
            .filter(|&k| names.factors[k].coverable)
            .collect();
        let mut first_why: Option<BTreeSet<String>> = None;
        let found = loop {
            set = self.closed(set, names);
            let size: usize = set.iter().map(|&k| names.factors[k].rel.nodes.len()).sum();
            if size < needed {
                break None;
            }
            let placed = self
                .relation(&set, names, filters)
                .and_then(|c| fit(&c.rel, self.base, self.facts).map(|f| (c, f)));
            match placed {
                Ok((covered, f)) if f.residual.is_empty() => break Some((covered, f)),
                Ok((covered, f)) => {
                    let outside: BTreeSet<usize> = covered
                        .offsets
                        .iter()
                        .filter(|(&k, &offset)| {
                            let end = offset + names.factors[k].rel.nodes.len();
                            (offset..end).any(|n| f.residual.contains(&n))
                        })
                        .map(|(&k, _)| k)
                        .collect();
                    set.retain(|k| !outside.contains(k));
                }
                Err(why) => {
                    first_why.get_or_insert(why);
                    // leave out the latest item whose absence lets the rest fit
                    let without = set.iter().rev().copied().find(|&gone| {
                        let rest = set.iter().copied().filter(|&k| k != gone).collect();
                        let rest = self.closed(rest, names);
                        self.relation(&rest, names, filters)
                            .ok()
                            .and_then(|c| fit(&c.rel, self.base, self.facts).ok())
                            .is_some_and(|f| f.residual.is_empty())
                    });
                    match without {
                        Some(gone) => set.retain(|&k| k != gone),
                        None => {
                            set.pop();
                        }
                    }
                }
            }
        };
        match found {
            Some((covered, f)) => Some((set, covered, f)),
            None => {
                self.refused.extend(first_why.into_iter().flatten());
                None
            }
        }
    }

    fn select(&mut self, s: &mut Select, order: &mut [OrderByExpr], env: &Env, limited: bool) {
        if s.from.is_empty() {
            return;
        }
        let Some(names) = self.factors(s, env, limited) else {
            return;
        };
        let filters: Vec<Expr> = split_and_opt(s.where_clause.as_ref())
            .into_iter()
            .cloned()
            .collect();
        // nothing here comes from the base, so there is nothing to explain either
        if !names.factors.iter().any(|f| f.coverable) {
            return;
        }
        self.wanted = columns_read(s, order, &names);
        let Some((set, covered, placed)) = self.cover(&names, &filters) else {
            return;
        };
        let mut scope = Scope::new(s, &covered, &placed, env);
        if s.select_as.is_some() {
            self.refused.insert("selects structs".into());
            return;
        }
        let mut written = (s.clone(), order.to_vec());
        match self.write(&mut written.0, &mut written.1, &names, &set, &mut scope) {
            Ok(()) => {
                *s = written.0;
                order.clone_from_slice(&written.1);
                self.rewritten += 1;
                self.places
                    .extend((0..self.base.nodes.len()).filter(|&n| placed.places(n)));
                self.notes.extend(placed.notes.iter().cloned());
                self.notes.append(&mut scope.notes);
                if limited {
                    self.notes.insert(
                        "it limits its rows: unless its ORDER BY tells every row apart, the check may compare different rows"
                            .into(),
                    );
                }
                self.reads.append(&mut scope.reads);
            }
            Err(why) => {
                self.refused.insert(why);
            }
        }
    }

    /// Put the base in place of the covered items of one `SELECT`.
    fn write(
        &mut self,
        s: &mut Select,
        order: &mut [OrderByExpr],
        names: &Names,
        set: &[usize],
        scope: &mut Scope<'_>,
    ) -> Result<(), String> {
        if names.factors.iter().flat_map(|f| &f.on).any(has_subquery) {
            return Err("joins on a subquery".into());
        }
        let alias = if names.factors.iter().any(|f| f.alias == CORE) {
            "shared_core"
        } else {
            CORE
        };

        // conditions of the joins between covered items: the base's joins say most of them
        let inside = |refs: &Option<BTreeSet<usize>>| {
            refs.as_ref()
                .is_some_and(|r| r.iter().all(|f| set.contains(f)))
        };
        let said = |walk: &Self, c: &Expr| {
            walk.traced(c, names, scope.covered)
                .and_then(|c| equality(&c))
                .is_some_and(|(a, b)| {
                    let (a, b) = (scope.fit.map(&a), scope.fit.map(&b));
                    let steps = walk.base.nodes.iter().filter_map(|n| n.step.as_ref());
                    steps
                        .flat_map(|step| &step.on)
                        .any(|(x, y)| (*x == a && *y == b) || (*x == b && *y == a))
                })
        };
        let mut moved: Vec<Expr> = Vec::new();
        let mut residual: Vec<(usize, Vec<Expr>)> = Vec::new();
        let mut kept_on: Vec<Expr> = Vec::new();
        for (k, factor) in names.factors.iter().enumerate() {
            if !set.contains(&k) {
                residual.push((k, factor.on.clone()));
            }
        }
        for &k in set {
            let factor = &names.factors[k];
            if factor.kind == JoinKind::Left {
                continue; // `fit` found the base joins it the same way
            }
            for c in &factor.on {
                let refs = names.read_by(c);
                if inside(&refs) {
                    if !said(self, c) {
                        kept_on.push(c.clone());
                    }
                } else {
                    moved.push(c.clone());
                }
            }
        }
        let filters: Vec<Expr> = split_and_opt(s.where_clause.as_ref())
            .into_iter()
            .filter(|c| !(inside(&names.read_by(c)) && said(self, c)))
            .cloned()
            .collect();
        // a condition moved off a covered join goes to the last lookup it reads, if inner
        let mut left_over: Vec<Expr> = Vec::new();
        for c in moved {
            let refs = names
                .read_by(&c)
                .ok_or("joins on a column whose table is unknown")?;
            let last = refs.iter().rev().find(|f| !set.contains(f));
            let slot = last.and_then(|last| {
                residual
                    .iter_mut()
                    .find(|(k, _)| k == last && names.factors[*k].kind != JoinKind::Left)
            });
            match slot {
                Some((_, on)) => on.push(c),
                None => left_over.push(c),
            }
        }

        // the select list first: later clauses may name what it gives
        let projection = self.projection(&s.projection, names, scope, alias)?;
        s.projection = projection;

        let mut joins: Vec<Join> = Vec::new();
        for (k, on) in residual {
            let factor = &names.factors[k];
            let mut relation = factor.relation.clone();
            if let TableFactor::Unnest { array, .. } = &mut relation {
                self.expr(array, names, scope, alias, Clause::Row)?;
            }
            let mut written = Vec::new();
            for mut c in on {
                self.expr(&mut c, names, scope, alias, Clause::Row)?;
                written.push(c);
            }
            let on = and_all(written);
            let kind = match (&on, factor.kind) {
                (None, _) => JoinKind::Cross,
                (Some(_), JoinKind::Cross) => JoinKind::Inner,
                (Some(_), kind) => kind,
            };
            joins.push(Join {
                kind,
                natural: false,
                relation,
                constraint: on.map_or(JoinConstraint::None, JoinConstraint::On),
            });
        }
        let base = ObjectName(vec![Ident::quoted(self.base.table.clone())]);
        s.from = vec![TableWithJoins {
            relation: TableFactor::table(base, Some(Ident::new(alias))),
            joins,
        }];

        let mut conditions: Vec<Expr> = Vec::new();
        for mut c in filters.into_iter().chain(kept_on).chain(left_over) {
            self.expr(&mut c, names, scope, alias, Clause::Row)?;
            conditions.push(c);
        }
        // filters the covered items put on their own tables
        let own: Vec<Expr> = set
            .iter()
            .flat_map(|&k| {
                let offset = scope.covered.offsets[&k];
                let filters = &names.factors[k].rel.filters;
                filters.iter().map(move |f| renumber(f, &|n| n + offset))
            })
            .collect();
        for f in own {
            let mut f = scope.fit.map(&f);
            self.over_base(&mut f, scope, alias)?;
            conditions.push(f);
        }
        let mut lacking = Vec::new();
        let matched = matched_rows(
            self.base,
            scope.fit,
            self.facts,
            &mut scope.notes,
            &mut lacking,
        );
        let matched = if lacking.is_empty() {
            matched
        } else {
            for e in lacking {
                let name = self.base.add_column(&column_name(&e), &e);
                scope.reads.insert(name);
            }
            matched_rows(
                self.base,
                scope.fit,
                self.facts,
                &mut scope.notes,
                &mut Vec::new(),
            )
        };
        for mut m in matched {
            rename(&mut m, CORE, alias, &mut scope.reads);
            conditions.push(m);
        }
        if let Some(anchor) = &self.base.anchor {
            if !scope.fit.places(0) {
                return Err("does not read the table whose rows the base holds".into());
            }
            scope.reads.insert(anchor.clone());
            conditions.push(Expr::IsNull {
                expr: Box::new(Expr::compound(&[alias, anchor])),
                negated: true,
            });
        }
        let mut seen = BTreeSet::new();
        conditions.retain(|c| seen.insert(kumosql_sql::expr_to_sql(c)));
        s.where_clause = and_all(conditions);

        match &mut s.group_by {
            Some(GroupBy::Items(items)) => {
                for item in items {
                    self.group_item(item, names, scope, alias)?;
                }
            }
            Some(GroupBy::All) | None => {}
        }
        if let Some(having) = &mut s.having {
            self.expr(having, names, scope, alias, Clause::After)?;
        }
        if let Some(qualify) = &mut s.qualify {
            self.expr(qualify, names, scope, alias, Clause::After)?;
        }
        for window in &mut s.window {
            for p in &mut window.spec.partition_by {
                self.expr(p, names, scope, alias, Clause::Row)?;
            }
            for o in &mut window.spec.order_by {
                self.expr(&mut o.expr, names, scope, alias, Clause::Row)?;
            }
        }
        for o in order {
            self.expr(&mut o.expr, names, scope, alias, Clause::Order)?;
        }
        if s.qualify.is_some()
            && s.where_clause.is_none()
            && s.group_by.is_none()
            && s.having.is_none()
        {
            s.where_clause = Some(Expr::Literal(Literal::Bool(true)));
        }
        Ok(())
    }

    /// The select list over the base, every column keeping its name.
    fn projection(
        &mut self,
        items: &[SelectItem],
        names: &Names,
        scope: &mut Scope<'_>,
        alias: &str,
    ) -> Result<Vec<SelectItem>, String> {
        let mut out: Vec<SelectItem> = Vec::new();
        for item in items {
            match item {
                SelectItem::Expr {
                    expr,
                    alias: written,
                } => {
                    let name = item.output_name();
                    let mut new = expr.clone();
                    scope.hint = name.as_ref().map(|n| n.to_lowercase());
                    self.expr(&mut new, names, scope, alias, Clause::Row)?;
                    scope.hint = None;
                    let mut kept = written.clone();
                    if kept.is_none() && name.is_some() && new.implicit_name() != name {
                        kept = name.clone().map(Ident::new);
                    }
                    if let Some(name) = name {
                        scope
                            .outputs
                            .insert(name.to_lowercase(), (out.len(), new.clone()));
                    }
                    out.push(SelectItem::Expr {
                        expr: new,
                        alias: kept,
                    });
                }
                SelectItem::Wildcard(options) => {
                    if !names.using.is_empty() {
                        return Err("selects every column of a USING join".into());
                    }
                    for k in 0..names.factors.len() {
                        self.star(k, options, names, scope, alias, &mut out)?;
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let factor = match qualifier.unnested() {
                        Expr::Identifier(i) => names
                            .factors
                            .iter()
                            .position(|f| f.alias == i.value.to_lowercase()),
                        _ => None,
                    };
                    let factor = factor.ok_or("expands a struct")?;
                    self.star(factor, options, names, scope, alias, &mut out)?;
                }
            }
        }
        Ok(out)
    }

    /// The columns of one `FROM` item, for a star.
    fn star(
        &mut self,
        k: usize,
        options: &WildcardOptions,
        names: &Names,
        scope: &mut Scope<'_>,
        alias: &str,
        out: &mut Vec<SelectItem>,
    ) -> Result<(), String> {
        let factor = &names.factors[k];
        if !options.replace.is_empty() {
            return Err("replaces columns of a star".into());
        }
        let except: BTreeSet<String> = options
            .except
            .iter()
            .map(|i| i.value.to_lowercase())
            .collect();
        let Some(&offset) = scope.covered.offsets.get(&k) else {
            if factor.alias.is_empty() || factor.unnest {
                return Err("selects every column of a table without a name".into());
            }
            let held: Vec<Ident> = options
                .except
                .iter()
                .filter(|i| {
                    let name = i.value.to_lowercase();
                    factor.rel.columns.iter().any(|(c, _)| *c == name)
                        || factor.rel.open.iter().any(|o| !o.known)
                })
                .cloned()
                .collect();
            out.push(SelectItem::QualifiedWildcard {
                qualifier: Expr::Identifier(Ident::new(factor.alias.clone())),
                options: WildcardOptions {
                    except: held,
                    replace: Vec::new(),
                },
            });
            return Ok(());
        };
        if factor.rel.open.iter().any(|o| !o.known) {
            return Err("selects every column of a table whose columns are unknown".into());
        }
        for (name, e) in &factor.rel.columns {
            if except.contains(name) {
                continue;
            }
            let mut e = scope.fit.map(&renumber(e, &|n| n + offset));
            scope.hint = Some(name.clone());
            self.over_base(&mut e, scope, alias)?;
            scope.hint = None;
            let same = e.implicit_name().is_some_and(|n| n == *name);
            scope.outputs.insert(name.clone(), (out.len(), e.clone()));
            out.push(SelectItem::Expr {
                expr: e,
                alias: (!same).then(|| Ident::new(name.clone())),
            });
        }
        Ok(())
    }

    fn group_item(
        &mut self,
        item: &mut GroupByItem,
        names: &Names,
        scope: &mut Scope<'_>,
        alias: &str,
    ) -> Result<(), String> {
        match item {
            GroupByItem::Expr(e) => self.expr(e, names, scope, alias, Clause::Group),
            GroupByItem::Rollup(all) | GroupByItem::Cube(all) => {
                for e in all {
                    self.expr(e, names, scope, alias, Clause::Group)?;
                }
                Ok(())
            }
            GroupByItem::GroupingSets(all) => {
                for item in all {
                    self.group_item(item, names, scope, alias)?;
                }
                Ok(())
            }
            GroupByItem::Empty => Ok(()),
        }
    }

    /// Rewrite one of the model's expressions in place.
    fn expr(
        &mut self,
        e: &mut Expr,
        names: &Names,
        scope: &mut Scope<'_>,
        alias: &str,
        clause: Clause,
    ) -> Result<(), String> {
        // a name the select list gives stands for its column
        if matches!(clause, Clause::Group | Clause::Order) {
            if let Expr::Identifier(i) = e {
                let name = i.value.to_lowercase();
                if let Some((at, item)) = scope.outputs.get(&name) {
                    if !has_aggregate(item) || clause == Clause::Order {
                        if self.shadowed(&name, item, alias) {
                            *e = Expr::Literal(Literal::Int((at + 1).to_string()));
                        }
                        return Ok(());
                    }
                }
            }
        }
        self.share(e, names, scope, false);
        let mut failed: Option<String> = None;
        let mut fix = |walk: &mut Self, c: &Expr| -> Expr {
            let parts = parts_of(c);
            if parts.first().is_some_and(|p| p.value == MARK) {
                return c.clone();
            }
            let named = names.resolve(&parts);
            if clause == Clause::After && parts.len() == 1 && named.is_none() {
                let name = parts[0].value.to_lowercase();
                if let Some((_, item)) = scope.outputs.get(&name) {
                    return if walk.shadowed(&name, item, alias) {
                        Expr::Nested(Box::new(item.clone()))
                    } else {
                        c.clone()
                    };
                }
            }
            let Some(named) = named else {
                failed = Some("has a column whose table is unknown".into());
                return c.clone();
            };
            let factor = &names.factors[named.factor];
            if scope.covered.offsets.contains_key(&named.factor) {
                let found = walk
                    .traced(c, names, scope.covered)
                    .map(|t| scope.fit.map(&t));
                return match found {
                    Some(mut t) => {
                        if let Err(why) = walk.over_base(&mut t, scope, MARK) {
                            failed = Some(why);
                        }
                        t
                    }
                    None => {
                        failed = Some("has a column whose table is unknown".into());
                        c.clone()
                    }
                };
            }
            if named.qualified {
                c.clone()
            } else if factor.alias.is_empty() || factor.unnest {
                if walk.base_has(&named.column) {
                    failed = Some("has a name the base would make ambiguous".into());
                }
                c.clone()
            } else {
                let mut tail = vec![Ident::new(named.column.clone())];
                tail.extend(named.rest.iter().cloned());
                compound(vec![Ident::new(factor.alias.clone())], &tail)
            }
        };
        let _ = replace_columns::<()>(e, &mut |c| Ok(fix(self, c)));
        if let Some(why) = failed {
            return Err(why);
        }
        rename(e, MARK, alias, &mut scope.reads);
        if has_subquery(e) {
            let mut done = Ok(());
            walk_expr_mut(e, false, &mut |c| {
                if let (true, Some(q)) = (done.is_ok(), subquery_mut(c)) {
                    done = self.subquery(q, names, scope, alias);
                }
            });
            done?;
        }
        Ok(())
    }

    /// Point what a subquery reads of the covered items at the base; the rest stays as written.
    fn subquery(
        &mut self,
        q: &mut Query,
        names: &Names,
        scope: &mut Scope<'_>,
        alias: &str,
    ) -> Result<(), String> {
        let mut inner = Inner::default();
        walk_query(q, &mut inner);
        for table in &inner.tables {
            let (rel, _) = self.tracer.factor(table, scope.env);
            inner
                .columns
                .extend(rel.columns.into_iter().map(|(n, _)| n));
            inner.open |= rel.open.iter().any(|o| !o.known);
        }
        if inner.names.contains(alias) {
            return Err("has a subquery that names a table like the base".into());
        }
        let covered = scope.covered;
        let outer = |name: &str| {
            let k = names.factors.iter().position(|f| f.alias == name)?;
            (covered.offsets.contains_key(&k) && !inner.names.contains(name)).then_some(k)
        };
        if inner.stars.iter().any(|name| outer(name).is_some()) {
            return Err("selects every column of an outer table in a subquery".into());
        }
        if inner.paths.iter().any(|name| outer(name).is_some()) {
            return Err("reads a repeated column as a table in a subquery".into());
        }
        let mut failed: Option<String> = None;
        walk_query_exprs_mut(q, &mut |c| {
            if failed.is_some() || !matches!(c, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                return;
            }
            let parts = parts_of(c);
            let first = parts[0].value.to_lowercase();
            let of_outer = parts.len() > 1 && outer(&first).is_some();
            if !of_outer {
                // a bare name is the subquery's own when one of its tables has it
                if inner.names.contains(&first) || inner.columns.contains(&first) {
                    return;
                }
                if outer(&first).is_some() {
                    failed = Some("reads an outer table as a value in a subquery".into());
                    return;
                }
            }
            let Some(named) = names.resolve(&parts) else {
                return;
            };
            let factor = &names.factors[named.factor];
            let listed = factor.rel.columns.iter().any(|(n, _)| *n == named.column);
            let own = inner.open && !inner.arrays.contains(&first);
            if !of_outer && (named.qualified || !listed && own) {
                return;
            }
            let read = if covered.offsets.contains_key(&named.factor) {
                self.traced(c, names, covered).and_then(|t| {
                    let mut t = scope.fit.map(&t);
                    self.over_base(&mut t, scope, MARK).ok().map(|()| t)
                })
            } else if self.base_has(&named.column) {
                None
            } else {
                return;
            };
            match read {
                Some(mut t) if of_outer => {
                    rename(&mut t, MARK, alias, &mut scope.reads);
                    *c = t;
                }
                // the base gives it the same name, so it reads the same wherever it comes from
                Some(t) if parts_of(&t).get(1).is_some_and(|n| n.value == first) => {
                    scope.reads.insert(first);
                }
                _ if own && !of_outer => {
                    scope.notes.insert(format!(
                        "`{first}` in a subquery is taken for a column of the subquery's own tables"
                    ));
                }
                _ => {
                    failed = Some("has a subquery that reads an outer column by a bare name".into())
                }
            }
        });
        failed.map_or(Ok(()), Err)
    }

    fn base_has(&self, name: &str) -> bool {
        self.base
            .columns
            .iter()
            .any(|(c, _)| c.eq_ignore_ascii_case(name))
    }

    /// Whether the base gives `name` another meaning than the select list's `item`.
    fn shadowed(&self, name: &str, item: &Expr, alias: &str) -> bool {
        self.base_has(name) && *item != Expr::compound(&[alias, name])
    }

    /// Replace whole expressions by the base column that holds them.
    fn share(&mut self, e: &mut Expr, names: &Names, scope: &mut Scope<'_>, aggregated: bool) {
        let column = is_column(e) || matches!(e, Expr::FieldAccess { .. });
        let grouped = scope.grouped && !aggregated && !scope.keys.contains(e.unnested());
        if !column && !grouped && !has_aggregate(e) && !has_window(e) && !has_subquery(e) {
            if let Some(local) = self.traced(e, names, scope.covered) {
                if !nodes_of(&local).is_empty() && !unresolved(&local) {
                    let mapped = scope.fit.map(&local);
                    let held = self.held(&mapped, scope).or_else(|| {
                        let text = Naming::of(&scope.covered.rel.nodes).text(&local);
                        self.shared.contains(&text).then(|| {
                            let hint = scope.hint.clone().unwrap_or_else(|| "derived".into());
                            self.base.add_column(&hint, &mapped)
                        })
                    });
                    if let Some(name) = held {
                        *e = Expr::compound(&[MARK, &name]);
                        return;
                    }
                }
            }
        }
        let aggregated = aggregated
            || matches!(e, Expr::Function(f) if f.over.is_none() && is_aggregate_call(f));
        let hint = scope.hint.take();
        for child in children_mut(e) {
            self.share(child, names, scope, aggregated);
        }
        scope.hint = hint;
    }

    /// The base column whose definition is `e`.
    fn held(&self, e: &Expr, scope: &Scope<'_>) -> Option<String> {
        let naming = scope.fit.naming(self.base);
        let text = naming.text(e);
        self.base
            .columns
            .iter()
            .find(|(_, c)| {
                !has_window(c)
                    && !unresolved(c)
                    && !nodes_of(c).is_empty()
                    && naming.text(c) == text
            })
            .map(|(name, _)| name.clone())
    }

    /// `e`, on base nodes, as columns of the base read as `alias`.
    fn over_base(
        &mut self,
        e: &mut Expr,
        scope: &mut Scope<'_>,
        alias: &str,
    ) -> Result<(), String> {
        if unresolved(e) {
            return Err("has a column whose table is unknown".into());
        }
        if nodes_of(e).is_empty() {
            return Ok(());
        }
        let read =
            |name: &str, rest: &[Ident]| compound(vec![Ident::new(alias), Ident::new(name)], rest);
        if let Some(name) = self.held(e, scope) {
            *e = read(&name, &[]);
        } else if let Some((node, path)) = column_of(e) {
            let first = path[0].value.to_lowercase();
            let open = self
                .base
                .open
                .iter()
                .any(|o| o.node == node && !o.known && !o.except.contains(&first));
            *e = if open {
                read(&first, &path[1..])
            } else {
                let rest = path[1..].to_vec();
                let name = self.base.add_column(&first, &column(node, &first));
                read(&name, &rest)
            };
        } else {
            let hint = scope.hint.clone().unwrap_or_else(|| column_name(e));
            let name = self.base.add_column(&hint, e);
            *e = read(&name, &[]);
        }
        if alias != MARK {
            let parts = parts_of(e);
            if let Some(name) = parts.get(1) {
                scope.reads.insert(name.value.clone());
            }
        }
        Ok(())
    }
}

/// Give the base read as `from` the name `to`, noting the columns read.
fn rename(e: &mut Expr, from: &str, to: &str, reads: &mut BTreeSet<String>) {
    let _ = replace_columns::<()>(e, &mut |c| {
        let mut parts = parts_of(c);
        if parts.len() > 1 && parts[0].value == from {
            reads.insert(parts[1].value.clone());
            parts[0] = Ident::new(to);
            Ok(Expr::CompoundIdentifier(parts))
        } else {
            Ok(c.clone())
        }
    });
}

/// Which clause an expression is written in.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Clause {
    /// A select item or a row condition: table columns only.
    Row,
    /// `GROUP BY`: a select-list name first.
    Group,
    /// `HAVING` or `QUALIFY`: a table column first.
    After,
    /// `ORDER BY`: a select-list name first.
    Order,
}

/// What rewriting one `SELECT` keeps at hand.
struct Scope<'c> {
    covered: &'c Covered,
    fit: &'c Fit,
    /// The CTEs its subqueries can read.
    env: &'c Env,
    /// The `SELECT` groups its rows.
    grouped: bool,
    /// What it groups by, as written.
    keys: std::collections::HashSet<Expr>,
    /// Select-list names, lower-case, to their place and rewritten expression.
    outputs: BTreeMap<String, (usize, Expr)>,
    /// The name of the column being written, for a new base column.
    hint: Option<String>,
    notes: BTreeSet<String>,
    reads: BTreeSet<String>,
}

impl<'c> Scope<'c> {
    fn new(s: &Select, covered: &'c Covered, fit: &'c Fit, env: &'c Env) -> Scope<'c> {
        let items: Vec<(Option<String>, &Expr)> = s
            .projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::Expr { expr, .. } => Some((p.output_name(), expr)),
                _ => None,
            })
            .collect();
        let aggregated = s.having.is_some() || items.iter().any(|(_, e)| has_aggregate(e));
        let mut keys = std::collections::HashSet::new();
        match &s.group_by {
            Some(GroupBy::Items(all)) => {
                let mut stack: Vec<&GroupByItem> = all.iter().collect();
                let mut exprs: Vec<&Expr> = Vec::new();
                while let Some(item) = stack.pop() {
                    match item {
                        GroupByItem::Expr(e) => exprs.push(e),
                        GroupByItem::Rollup(all) | GroupByItem::Cube(all) => exprs.extend(all),
                        GroupByItem::GroupingSets(all) => stack.extend(all),
                        GroupByItem::Empty => {}
                    }
                }
                for e in exprs {
                    let e = e.unnested();
                    keys.insert(e.clone());
                    let named = match e {
                        Expr::Literal(Literal::Int(n)) => n
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| items.get(n.wrapping_sub(1))),
                        Expr::Identifier(i) => items.iter().find(|(n, _)| {
                            n.as_ref().is_some_and(|n| n.eq_ignore_ascii_case(&i.value))
                        }),
                        _ => None,
                    };
                    if let Some((_, item)) = named {
                        keys.insert(item.unnested().clone());
                    }
                }
            }
            Some(GroupBy::All) => {
                let kept = items.iter().filter(|(_, e)| !has_aggregate(e));
                keys.extend(kept.map(|(_, e)| e.unnested().clone()));
            }
            None => {}
        }
        Scope {
            covered,
            fit,
            env,
            grouped: s.group_by.is_some() || aggregated,
            keys,
            outputs: BTreeMap::new(),
            hint: None,
            notes: BTreeSet::new(),
            reads: BTreeSet::new(),
        }
    }
}

impl Engine<'_> {
    /// Whether consumer `i` can read `base` with its own query kept, noting the joins it needs.
    pub(super) fn keeps_query(
        &self,
        i: usize,
        base: &Base,
        facts: &Facts<'_>,
        places: &mut BTreeSet<usize>,
    ) -> bool {
        let mut base = base.clone();
        if base.table.is_empty() {
            base.table = "core".into(); // a new core is named once it is chosen
        }
        let found = rewrite(
            self.models[i].query,
            &mut self.tracer.borrow_mut(),
            &mut base,
            facts,
            &BTreeSet::new(),
        );
        let Ok(found) = found else {
            return false;
        };
        places.extend(found.places);
        true
    }

    /// Read consumer `i`'s tables from the base one at a time, `why` saying what else was tried.
    pub(super) fn table_by_table(
        &self,
        i: usize,
        base: &mut Base,
        gains: Gains,
        facts: &Facts<'_>,
        mut why: BTreeSet<String>,
    ) -> Result<Rewrite, BTreeSet<String>> {
        match self.by_table(i, base, gains, facts) {
            Ok(mut found) => {
                let because: Vec<String> = why.into_iter().collect();
                found.notes.insert(format!(
                    "{BY_TABLE} and keeps its own joins: no whole SELECT of it could be moved ({})",
                    because.join("; ")
                ));
                Ok(found)
            }
            Err(also) => {
                why.insert(also);
                Err(why)
            }
        }
    }

    /// Keep the own query of every consumer the flattened reading cannot be rebuilt for, giving
    /// the base the columns it reads.
    pub(super) fn keep_queries(
        &self,
        serving: &mut Serving,
        shared: &BTreeSet<String>,
        facts: &Facts<'_>,
    ) {
        let base = &serving.base;
        let rebuilt = |i: usize, fitted: &Result<Fit, BTreeSet<String>>| {
            fitted.as_ref().is_ok_and(|f| {
                if says_distinct(&self.models[i].query.body) {
                    return false;
                }
                thin(&self.models[i].rel, base, f, facts).is_ok_and(|t| t.missing.is_empty())
            })
        };
        let left: Vec<usize> = serving
            .fits
            .iter()
            .filter(|(&i, fitted)| !rebuilt(i, fitted))
            .map(|(&i, _)| i)
            .collect();
        let followed = serving.base.blockers.is_empty() && !serving.base.reshapes_rows();
        let gains = if followed {
            Gains::Columns
        } else {
            Gains::Nothing
        };
        for i in left {
            let mut wider = serving.base.clone();
            let found = rewrite(
                self.models[i].query,
                &mut self.tracer.borrow_mut(),
                &mut wider,
                facts,
                shared,
            );
            let found = found.or_else(|why| {
                wider = serving.base.clone();
                self.table_by_table(i, &mut wider, gains, facts, why)
            });
            match found {
                Ok(found) => {
                    serving.base = wider;
                    serving.scoped.insert(i, found);
                }
                Err(why) => {
                    if let Some(Err(known)) = serving.fits.get_mut(&i) {
                        known.extend(why);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
