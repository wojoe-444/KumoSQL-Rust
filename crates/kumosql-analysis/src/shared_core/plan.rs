//! Reads one model over a base: which of its tables the base already joins, what it keeps, and
//! the thin query that is left.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::sqlutil::{has_aggregate, has_window, is_column, node_count, visit_columns};
use kumosql_sql::ast::*;
use kumosql_sql::printer::query_to_sql;

use super::trace::{
    below_aggregate, case_branches, column_of, nodes_of, path_text, plain_text, renumber,
    unresolved, Key, Naming, Node, Open, Origin, Rel, Step, WHOLE_ROW,
};
use crate::stand_in_discovery::{last_part, singular};

/// The name a rewrite gives the base.
pub(super) const CORE: &str = "core";

/// A base as rows of joined tables with named columns.
#[derive(Debug, Clone, Default)]
pub(super) struct Base {
    /// The key it is read by.
    pub table: String,
    pub nodes: Vec<Node>,
    pub filters: Vec<Expr>,
    /// Name and definition; the first `existing` are there already.
    pub columns: Vec<(String, Expr)>,
    pub existing: usize,
    pub open: Vec<Open>,
    /// The nodes it had before core joins were added.
    pub own_nodes: usize,
    /// Why it cannot be followed whole.
    pub blockers: BTreeSet<String>,
    /// Its `GROUP BY`, when it has one.
    pub group: Option<Vec<Expr>>,
    /// Its `QUALIFY ROW_NUMBER() = 1`, when it keeps one row per key.
    pub qualify: Vec<Expr>,
    /// The expressions that identify its rows; `None` when it is one row per joined row.
    pub grain: Option<BTreeSet<Key>>,
    /// For an existing model, where each of its `existing` columns comes from on source tables.
    pub origins: Vec<Option<BTreeSet<Origin>>>,
    /// The column holding the key of the first node, when rows without it are not that table's:
    /// a rewrite requires it and the first node. See `kept.rs`.
    pub anchor: Option<String>,
}

impl Base {
    /// It is not one row per row of its joined tables, so no model can be rewritten over it here.
    pub fn reshapes_rows(&self) -> bool {
        self.group.is_some() || !self.qualify.is_empty()
    }
}

/// An equality join between two nodes.
#[derive(Debug, Clone)]
struct Edge {
    mine: usize,
    other: usize,
    /// `(mine, other)` texts by table name.
    key: BTreeSet<(String, String)>,
    pairs: Vec<(Expr, Expr)>,
}

fn edges(nodes: &[Node]) -> Vec<Edge> {
    let mut out: Vec<Edge> = Vec::new();
    for (mine, node) in nodes.iter().enumerate() {
        for (a, b) in node.step.iter().flat_map(|s| &s.on) {
            let Some(other) = nodes_of(b).into_iter().next() else {
                continue;
            };
            let key = (plain_text(a, nodes), plain_text(b, nodes));
            let pair = (a.clone(), b.clone());
            match out.iter_mut().find(|e| e.mine == mine && e.other == other) {
                Some(e) => {
                    e.key.insert(key);
                    e.pairs.push(pair);
                }
                None => out.push(Edge {
                    mine,
                    other,
                    key: BTreeSet::from([key]),
                    pairs: vec![pair],
                }),
            }
        }
    }
    out
}

fn flipped(key: &BTreeSet<(String, String)>) -> BTreeSet<(String, String)> {
    key.iter().map(|(a, b)| (b.clone(), a.clone())).collect()
}

/// Whether `base` joins nodes `x` and `y` the way `key` (x first) says; the joined-in side.
fn base_edge<'e>(
    base: &'e [Edge],
    x: usize,
    y: usize,
    key: &BTreeSet<(String, String)>,
) -> Option<&'e Edge> {
    base.iter().find(|e| {
        (e.mine == x && e.other == y && e.key == *key)
            || (e.mine == y && e.other == x && flipped(&e.key) == *key)
    })
}

/// How a model's tables sit in a base.
pub(super) struct Fit {
    /// Each node's place in the base; the rest are numbered after the base's nodes.
    to: Vec<usize>,
    /// The model's nodes the base does not hold.
    pub residual: Vec<usize>,
    /// Base nodes the model inner joins and the base outer joins.
    must_match: BTreeSet<usize>,
    /// Equalities the model inner joins on, in base numbers.
    equal: Vec<(Expr, Expr)>,
    /// Conditions its joins leave behind.
    conditions: Vec<Expr>,
    pub notes: BTreeSet<String>,
}

/// Facts about tables the plan asks for.
pub(super) struct Facts<'a> {
    /// The columns are declared to identify a row of the table.
    pub declared_unique: &'a dyn Fn(&str, &BTreeSet<String>) -> bool,
    /// The table is a model of the project (not a source).
    pub in_repo: &'a dyn Fn(&str) -> bool,
}

impl Facts<'_> {
    /// Declared unique, or the join column is named after the table (`carriers.carrier_id`).
    pub fn looks_unique(&self, table: &str, columns: &BTreeSet<String>) -> bool {
        (self.declared_unique)(table, columns)
            || columns.iter().any(|c| c == "id" || is_own_id(table, c))
    }
}

pub(crate) fn is_own_id(table: &str, column: &str) -> bool {
    let strip = |name: &str| -> Vec<String> {
        crate::stand_in_discovery::tokens(name)
            .into_iter()
            .map(|t| singular(&t))
            .filter(|t| {
                !t.chars().all(|c| c.is_ascii_digit())
                    && !["dim", "fact", "fct", "stg", "raw", "src", "d", "f"].contains(&t.as_str())
            })
            .collect()
    };
    let mut words = strip(column);
    let suffix = words.pop().unwrap_or_default();
    ["id", "key", "code", "sk", "uuid"].contains(&suffix.as_str())
        && !words.is_empty()
        && strip(last_part(table)).ends_with(&words)
}

fn side_columns(pairs: &[(Expr, Expr)], mine: bool) -> BTreeSet<String> {
    pairs
        .iter()
        .filter_map(|(a, b)| column_of(if mine { a } else { b }))
        .map(|(_, path)| path_text(path))
        .collect()
}

/// Whether joining `node` (by its own step) can repeat rows, as far as names and keys tell.
pub(super) fn may_repeat(nodes: &[Node], node: usize, facts: &Facts<'_>) -> bool {
    nodes[node].step.as_ref().is_none_or(|s| {
        let columns = side_columns(&s.on, true);
        if let Some(d) = &nodes[node].derived {
            return !d.unique.as_ref().is_some_and(|u| u.is_subset(&columns));
        }
        !facts.looks_unique(&nodes[node].read, &columns)
    })
}

/// The node whose rows a relation keeps: the last one a join can repeat rows by, else the first.
pub(super) fn grain_node(nodes: &[Node], facts: &Facts<'_>) -> usize {
    (1..nodes.len())
        .rev()
        .find(|&n| may_repeat(nodes, n, facts))
        .unwrap_or(0)
}

fn short(table: &str) -> &str {
    last_part(table)
}

/// The columns of node `node` that `rel` reads anywhere.
pub(super) fn node_columns(rel: &Rel, node: usize) -> BTreeSet<String> {
    let steps = rel.nodes.iter().filter_map(|n| n.step.as_ref());
    let exprs = rel
        .columns
        .iter()
        .map(|(_, e)| e)
        .chain(&rel.filters)
        .chain(rel.group.iter().flatten())
        .chain(&rel.having)
        .chain(&rel.qualify)
        .chain(
            rel.nodes
                .iter()
                .flat_map(|n| n.filters.iter().chain(&n.qualify)),
        )
        .chain(steps.flat_map(|s| {
            let on = s.on.iter().flat_map(|(a, b)| [a, b]);
            on.chain(&s.extra)
        }));
    let mut out = BTreeSet::new();
    for e in exprs {
        visit_columns(e, &mut |c| {
            if let Some((n, path)) = column_of(c) {
                if n == node {
                    out.extend(path.first().map(|p| p.value.to_lowercase()));
                }
            }
        });
    }
    out
}

/// Whether two reads differ only by unfiltered copies of one source that carry `columns`.
fn same_rows(a: &Node, b: &Node, columns: &BTreeSet<String>) -> bool {
    fn source(n: &Node) -> &str {
        n.mirror
            .as_ref()
            .map_or(n.read.as_str(), |m| m.root.as_str())
    }
    let mut copies = [a, b]
        .into_iter()
        .filter_map(|n| n.mirror.as_deref())
        .peekable();
    copies.peek().is_some()
        && source(a) == source(b)
        && copies.all(|m| m.unfiltered && columns.iter().all(|c| m.carries(c)))
}

/// Place `rel` in `base`, or say why it does not fit.
pub(super) fn fit(rel: &Rel, base: &Base, facts: &Facts<'_>) -> Result<Fit, BTreeSet<String>> {
    let mut refused: BTreeSet<String> = rel.blockers.clone();
    let mut notes: BTreeSet<String> = BTreeSet::new();
    if rel.limited {
        refused.insert("limits its rows".into());
    }
    if base.reshapes_rows() {
        refused.insert("the base groups or deduplicates its rows".into());
    }
    if rel.open.iter().any(|o| !o.known) {
        refused.insert("selects every column of a table whose columns are unknown".into());
    }
    let ours = edges(&rel.nodes);
    let theirs = edges(&base.nodes);
    let mut to: Vec<Option<usize>> = vec![None; rel.nodes.len()];

    // Start at a table both read once (the base's first table when possible), then follow joins.
    let count = |nodes: &[Node], t: &str| nodes.iter().filter(|n| n.table == t).count();
    let start = base.nodes.iter().enumerate().find_map(|(b, node)| {
        (count(&base.nodes, &node.table) == 1 && count(&rel.nodes, &node.table) == 1)
            .then(|| rel.nodes.iter().position(|n| n.table == node.table))
            .flatten()
            .map(|c| (c, b))
    });
    let Some((c, b)) = start else {
        refused.insert("reads none of the base's tables".into());
        return Err(refused);
    };
    to[c] = Some(b);
    loop {
        let mut grew = false;
        for e in &ours {
            let (x, y, key) = match (to[e.mine], to[e.other]) {
                (Some(_), None) => (e.mine, e.other, e.key.clone()),
                (None, Some(_)) => (e.other, e.mine, flipped(&e.key)),
                _ => continue,
            };
            let at = to[x].expect("placed");
            let found = theirs.iter().find_map(|t| {
                let y_at = if t.mine == at {
                    t.other
                } else if t.other == at {
                    t.mine
                } else {
                    return None;
                };
                (base_edge(std::slice::from_ref(t), at, y_at, &key).is_some()
                    && !to.contains(&Some(y_at)))
                .then_some(y_at)
            });
            if let Some(y_at) = found {
                to[y] = Some(y_at);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    if !to.contains(&Some(0)) {
        refused.insert(format!(
            "does not read {}, which the base has a row for",
            base.nodes
                .first()
                .map(|n| n.table.as_str())
                .unwrap_or_default()
        ));
    }

    let mut out = Fit {
        to: Vec::new(),
        residual: Vec::new(),
        must_match: BTreeSet::new(),
        equal: Vec::new(),
        conditions: Vec::new(),
        notes: BTreeSet::new(),
    };
    for (i, slot) in to.iter().enumerate() {
        out.to.push(match slot {
            Some(b) => *b,
            None => {
                out.residual.push(i);
                base.nodes.len() + i
            }
        });
    }
    let place = out.to.clone();
    let map = |e: &Expr| renumber(e, &|n| place[n]);

    for (i, node) in rel.nodes.iter().enumerate() {
        let Some(at) = to[i] else { continue };
        let theirs_node = &base.nodes[at];
        let conditions = |n: &Node, nodes: &[Node]| -> BTreeSet<String> {
            n.filters
                .iter()
                .chain(&n.qualify)
                .map(|e| plain_text(e, nodes))
                .collect()
        };
        if conditions(node, &rel.nodes) != conditions(theirs_node, &base.nodes) {
            refused.insert(format!(
                "filters or deduplicates {} before joining it, and the base does not do the same",
                short(&node.table)
            ));
        }
        if node.read != theirs_node.read {
            let mirrored = same_rows(node, theirs_node, &node_columns(rel, i));
            if !mirrored && ((facts.in_repo)(&node.read) || (facts.in_repo)(&theirs_node.read)) {
                refused.insert(format!(
                    "reads {} where the base reads {}",
                    node.read, theirs_node.read
                ));
            } else {
                notes.insert(format!(
                    "takes {} and {} to hold the same rows",
                    node.read, theirs_node.read
                ));
            }
        }
        let Some(step) = &node.step else { continue };
        if step.kind == JoinKind::Cross && step.on.is_empty() {
            refused.insert(format!("joins {} without a condition", short(&node.table)));
        }
        for e in ours.iter().filter(|e| e.mine == i) {
            let Some(other) = to[e.other] else {
                // the condition moves to the residual table's join
                if step.kind != JoinKind::Inner {
                    refused.insert(format!(
                        "outer joins {} to a table outside the base",
                        short(&node.table)
                    ));
                }
                continue;
            };
            let found = base_edge(&theirs, at, other, &e.key);
            match (step.kind, found) {
                (JoinKind::Inner, None) => {
                    for (a, b) in &e.pairs {
                        out.conditions
                            .push(Expr::binary(map(a), BinaryOperator::Eq, map(b)));
                    }
                }
                (JoinKind::Inner, Some(t)) => {
                    for (a, b) in &e.pairs {
                        out.equal.push((map(a), map(b)));
                    }
                    if step_kind(&base.nodes, t.mine) == JoinKind::Left {
                        out.must_match.insert(t.mine);
                    }
                }
                (JoinKind::Left, Some(t))
                    if t.mine == at && step_kind(&base.nodes, t.mine) == JoinKind::Left => {}
                _ => {
                    refused.insert(format!(
                        "keeps rows without a match in {}, which the base does not",
                        short(&node.table)
                    ));
                }
            }
        }
        if step.kind == JoinKind::Left {
            let text = |s: Option<&Step>, nodes: &[Node]| -> BTreeSet<String> {
                s.iter()
                    .flat_map(|s| &s.extra)
                    .map(|e| plain_text(e, nodes))
                    .collect()
            };
            if text(Some(step), &rel.nodes) != text(theirs_node.step.as_ref(), &base.nodes) {
                refused.insert(format!(
                    "has a condition of its own inside the outer join of {}",
                    short(&node.table)
                ));
            }
        }
    }

    // What the base joins beyond this model must neither drop nor repeat its rows.
    for (b, node) in base.nodes.iter().enumerate() {
        if place.contains(&b) {
            for t in theirs.iter().filter(|t| t.mine == b) {
                let joined = ours.iter().any(|e| {
                    let (m, o) = (place[e.mine], place[e.other]);
                    (m, o) == (t.mine, t.other) || (o, m) == (t.mine, t.other)
                });
                if place.contains(&t.other) && !joined {
                    refused.insert(format!(
                        "does not join {} the way the base does",
                        short(&node.table)
                    ));
                }
            }
            continue;
        }
        let Some(step) = &node.step else { continue };
        if step.kind != JoinKind::Left {
            refused.insert(format!(
                "the base keeps only rows with a match in {}",
                short(&node.table)
            ));
        } else if may_repeat(&base.nodes, b, facts) {
            refused.insert(format!(
                "the base repeats rows for each match in {}",
                short(&node.table)
            ));
        } else {
            let columns = side_columns(&step.on, true);
            if node.derived.is_none() && !(facts.declared_unique)(&node.read, &columns) {
                notes.insert(format!(
                    "takes {} to be unique on {}",
                    short(&node.table),
                    columns.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }
    let naming = out.naming(base);
    let kept: BTreeSet<String> = rel.filters.iter().map(|f| naming.text(&map(f))).collect();
    for f in &base.filters {
        let text = naming.text(f);
        if !kept.contains(&text) {
            refused.insert(format!("the base already filters on {text}"));
        }
    }
    if !refused.is_empty() {
        return Err(refused);
    }
    out.notes = notes;
    Ok(out)
}

fn step_kind(nodes: &[Node], node: usize) -> JoinKind {
    nodes[node]
        .step
        .as_ref()
        .map_or(JoinKind::Cross, |s| s.kind)
}

impl Fit {
    pub fn map(&self, e: &Expr) -> Expr {
        renumber(e, &|n| self.to[n])
    }

    /// Base columns this model may swap: the base's inner joins and its own.
    pub fn naming(&self, base: &Base) -> Naming {
        let mut naming = Naming::strict(&base.nodes);
        for (a, b) in &self.equal {
            naming.join(a, b);
        }
        naming
    }

    /// Whether one of the model's tables sits at base node `node`.
    pub fn places(&self, node: usize) -> bool {
        self.to.contains(&node)
    }

    pub fn covers(&self, e: &Expr, base: &Base) -> bool {
        nodes_of(e).iter().all(|n| self.to[*n] < base.nodes.len())
    }
}

/// A row-level expression worth sharing, as one model writes it.
pub(super) struct Candidate<'e> {
    pub expr: &'e Expr,
    /// The column is this expression (or an aggregate of it), not something that uses it.
    pub whole: bool,
}

/// The row-level parts of a column: the expression, below its aggregates, and every `CASE` in it.
pub(super) fn row_level_parts(e: &Expr) -> Vec<Candidate<'_>> {
    let mut out = Vec::new();
    let body = below_aggregate(e);
    let mut stack = vec![(body, true)];
    while let Some((e, whole)) = stack.pop() {
        if has_aggregate(e) || has_window(e) {
            if !matches!(e, Expr::Function(f) if f.over.is_some()) {
                stack.extend(e.children().into_iter().map(|c| (c, false)));
            }
            continue;
        }
        if !super::trace::is_trivial(e) && !unresolved(e) {
            out.push(Candidate { expr: e, whole });
        }
        kumosql_pipeline::sqlutil::walk(e, &mut |x| {
            if !std::ptr::eq(x, e)
                && matches!(x, Expr::Case { .. } | Expr::Function(_))
                && case_branches(x) > 0
                && !unresolved(x)
            {
                out.push(Candidate {
                    expr: x,
                    whole: false,
                });
            }
        });
    }
    out
}

/// Finds base columns by definition.
struct Lookup<'b> {
    base: &'b Base,
    naming: Naming,
    by_text: BTreeMap<String, String>,
    largest: usize,
    /// Names of the residual tables, by node number.
    aliases: BTreeMap<usize, String>,
}

impl<'b> Lookup<'b> {
    fn new(base: &'b Base, naming: Naming, aliases: BTreeMap<usize, String>) -> Self {
        let mut by_text = BTreeMap::new();
        let mut largest = 1;
        for (name, e) in &base.columns {
            if has_window(e) || unresolved(e) || nodes_of(e).is_empty() {
                continue;
            }
            largest = largest.max(node_count(e));
            by_text
                .entry(naming.text(e))
                .or_insert_with(|| name.clone());
        }
        Lookup {
            base,
            naming,
            by_text,
            largest: largest * 2 + 8,
            aliases,
        }
    }

    fn in_base(&self, e: &Expr) -> bool {
        nodes_of(e).iter().all(|n| *n < self.base.nodes.len())
    }

    /// `e` over the base's columns; base columns it lacks go to `missing`.
    fn rewrite(&self, e: &Expr, missing: &mut Vec<Expr>) -> Expr {
        let mut out = e.clone();
        self.rewrite_in(&mut out, missing);
        out
    }

    fn rewrite_in(&self, e: &mut Expr, missing: &mut Vec<Expr>) {
        let sized = node_count(e) <= self.largest;
        if sized
            && !has_aggregate(e)
            && !has_window(e)
            && !nodes_of(e).is_empty()
            && self.in_base(e)
        {
            if let Some(name) = self.by_text.get(&self.naming.text(e)) {
                *e = Expr::compound(&[CORE, name]);
                return;
            }
        }
        if let Some((node, path)) = column_of(e) {
            if let Some(alias) = self.aliases.get(&node) {
                let mut parts = vec![Ident::new(alias.clone())];
                parts.extend(path.iter().cloned());
                *e = Expr::CompoundIdentifier(parts);
                return;
            }
            let name = path[0].value.to_lowercase();
            let open = self
                .base
                .open
                .iter()
                .any(|o| o.node == node && !o.known && !o.except.contains(&name));
            if open {
                let mut parts = vec![Ident::new(CORE)];
                parts.extend(path.iter().cloned());
                *e = Expr::CompoundIdentifier(parts);
            } else {
                missing.push(e.clone());
            }
            return;
        }
        for child in e.children_mut() {
            self.rewrite_in(child, missing);
        }
    }
}

/// The thin query of a model over a base, and what the base lacks for it.
pub(super) struct Thin {
    pub query: Query,
    pub missing: Vec<Expr>,
    pub notes: BTreeSet<String>,
}

fn table_factor(node: &Node, alias: &str) -> TableFactor {
    let name = ObjectName(vec![Ident::quoted(node.read.clone())]);
    let ident = Some(Ident::new(alias));
    if let Some(derived) = &node.derived {
        return TableFactor::Derived {
            subquery: Box::new(derived.query.clone()),
            alias: ident,
            sample: None,
        };
    }
    if node.filters.is_empty() && node.qualify.is_empty() {
        return TableFactor::table(name, ident);
    }
    let own = |e: &Expr| {
        let mut e = e.clone();
        let _ = kumosql_pipeline::sqlutil::replace_columns::<()>(&mut e, &mut |c| {
            Ok(match column_of(c) {
                Some((_, path)) => {
                    let mut parts = vec![Ident::new("t")];
                    parts.extend(path.iter().cloned());
                    Expr::CompoundIdentifier(parts)
                }
                None => c.clone(),
            })
        });
        e
    };
    let mut select = Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())]);
    select.from = vec![TableWithJoins {
        relation: TableFactor::table(name, Some(Ident::new("t"))),
        joins: Vec::new(),
    }];
    select.where_clause = Expr::and_all(node.filters.iter().map(own));
    select.qualify = Expr::and_all(node.qualify.iter().map(own));
    if select.qualify.is_some() && select.where_clause.is_none() {
        select.where_clause = Some(Expr::Literal(Literal::Bool(true)));
    }
    TableFactor::Derived {
        subquery: Box::new(Query::from_select(select)),
        alias: ident,
        sample: None,
    }
}

fn aliases_of<'n>(nodes: impl Iterator<Item = (usize, &'n Node)>) -> BTreeMap<usize, String> {
    let mut used: BTreeSet<String> = BTreeSet::from([CORE.to_string()]);
    let mut out = BTreeMap::new();
    for (i, node) in nodes {
        let mut stem: String = short(&node.table)
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        if !stem.starts_with(|c: char| c.is_ascii_alphabetic()) {
            stem.insert(0, 't');
        }
        let mut name = stem.clone();
        let mut n = 2;
        while !used.insert(name.clone()) {
            name = format!("{stem}_{n}");
            n += 1;
        }
        out.insert(i, name);
    }
    out
}

fn eq(a: Expr, b: Expr) -> Expr {
    Expr::binary(a, BinaryOperator::Eq, b)
}

/// Write `rel` over `base`. `Err` is why its residual joins cannot be written.
pub(super) fn thin(
    rel: &Rel,
    base: &Base,
    fit: &Fit,
    facts: &Facts<'_>,
) -> Result<Thin, BTreeSet<String>> {
    let mut missing: Vec<Expr> = Vec::new();
    let mut notes = fit.notes.clone();
    let offset = base.nodes.len();
    let aliases: BTreeMap<usize, String> =
        aliases_of(fit.residual.iter().map(|i| (*i, &rel.nodes[*i])))
            .into_iter()
            .map(|(i, a)| (offset + i, a))
            .collect();
    let lookup = Lookup::new(base, fit.naming(base), aliases.clone());
    let mut write = |e: &Expr| lookup.rewrite(&fit.map(e), &mut missing);

    let mut from = TableWithJoins {
        relation: TableFactor::table(
            ObjectName(vec![Ident::quoted(base.table.clone())]),
            Some(Ident::new(CORE)),
        ),
        joins: Vec::new(),
    };
    let mut filters: Vec<Expr> = Vec::new();
    let mut joined: BTreeSet<usize> = (0..rel.nodes.len())
        .filter(|i| !fit.residual.contains(i))
        .collect();
    for &i in &fit.residual {
        let node = &rel.nodes[i];
        let alias = &aliases[&(offset + i)];
        // conditions that sit on the step of a table the base already holds
        let mut turned: Vec<Expr> = Vec::new();
        for z in rel
            .nodes
            .iter()
            .enumerate()
            .filter(|(z, _)| joined.contains(z) && !fit.residual.contains(z))
            .map(|(_, n)| n)
        {
            for (a, b) in z.step.iter().flat_map(|s| &s.on) {
                if nodes_of(b).contains(&i) {
                    turned.push(eq(write(b), write(a)));
                }
            }
        }
        let (kind, on) = match &node.step {
            Some(step) => {
                if !step.on.iter().all(|(_, b)| nodes_of(b).is_subset(&joined)) {
                    return Err(BTreeSet::from([format!(
                        "joins {} in an order the base cannot keep",
                        short(&node.table)
                    )]));
                }
                let mut on: Vec<Expr> = step
                    .on
                    .iter()
                    .map(|(a, b)| eq(write(a), write(b)))
                    .collect();
                on.extend(step.extra.iter().map(&mut write));
                filters.append(&mut turned);
                (step.kind, on)
            }
            None if turned.is_empty() => {
                return Err(BTreeSet::from([format!(
                    "starts from {}, which the base does not join",
                    short(&node.table)
                )]))
            }
            None => (JoinKind::Inner, turned),
        };
        let on = Expr::and_all(on);
        from.joins.push(Join {
            kind: if on.is_none() { JoinKind::Cross } else { kind },
            natural: false,
            relation: table_factor(node, alias),
            constraint: on.map_or(JoinConstraint::None, JoinConstraint::On),
        });
        joined.insert(i);
    }

    let projection: Vec<SelectItem> = rel
        .columns
        .iter()
        .map(|(name, e)| {
            let e = write(e);
            let same = matches!(&e, Expr::CompoundIdentifier(p) if p.last().is_some_and(|l| l.value == *name));
            SelectItem::Expr {
                expr: e,
                alias: (!same).then(|| Ident::new(name.clone())),
            }
        })
        .collect();
    let applied: BTreeSet<String> = {
        let naming = fit.naming(base);
        base.filters.iter().map(|f| naming.text(f)).collect()
    };
    let naming = fit.naming(base);
    for f in &rel.filters {
        if !applied.contains(&naming.text(&fit.map(f))) {
            filters.push(write(f));
        }
    }
    let mut group: Vec<GroupByItem> = Vec::new();
    for g in rel.group.iter().flatten() {
        if nodes_of(g).is_empty() {
            continue;
        }
        let item = GroupByItem::Expr(write(g));
        if !group.contains(&item) {
            group.push(item);
        }
    }
    let having: Vec<Expr> = rel.having.iter().map(&mut write).collect();
    let qualify: Vec<Expr> = rel.qualify.iter().map(&mut write).collect();
    for c in &fit.conditions {
        filters.push(lookup.rewrite(c, &mut missing));
    }

    filters.extend(matched_rows(base, fit, facts, &mut notes, &mut missing));

    let mut select = Select::new(projection);
    select.from = vec![from];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    filters.retain(|f| seen.insert(kumosql_sql::expr_to_sql(f)));
    select.where_clause = Expr::and_all(filters);
    select.group_by = (!group.is_empty()).then_some(GroupBy::Items(group));
    select.having = Expr::and_all(having);
    select.qualify = Expr::and_all(qualify);
    if select.qualify.is_some() && select.where_clause.is_none() {
        select.where_clause = Some(Expr::Literal(Literal::Bool(true)));
    }
    Ok(Thin {
        query: Query::from_select(select),
        missing,
        notes,
    })
}

/// An inner join over the base's outer join keeps the rows that matched. Read with the base's
/// own equalities only, or the other side of the join would stand in for the matched column.
pub(super) fn matched_rows(
    base: &Base,
    fit: &Fit,
    facts: &Facts<'_>,
    notes: &mut BTreeSet<String>,
    missing: &mut Vec<Expr>,
) -> Vec<Expr> {
    let mut filters = Vec::new();
    let strict = Lookup::new(base, Naming::strict(&base.nodes), BTreeMap::new());
    for &node in &fit.must_match {
        let Some(step) = &base.nodes[node].step else {
            continue;
        };
        let Some((key, _)) = step.on.first() else {
            continue;
        };
        let present = |e: &Expr| {
            let mut lacks = Vec::new();
            let found = strict.rewrite(e, &mut lacks);
            lacks.is_empty().then_some(found)
        };
        // a base that gains columns by joins can always be given the key itself
        let guessable = base.anchor.is_none();
        let own_id = base.columns.iter().find(|(_, e)| {
            guessable
                && matches!(column_of(e), Some((n, [c])) if n == node
                && facts.looks_unique(&base.nodes[node].read, &BTreeSet::from([c.value.clone()])))
        });
        let expr = match (step.on.iter().find_map(|(a, _)| present(a)), own_id) {
            (Some(e), _) => e,
            (None, Some((name, _))) => {
                notes.insert(format!(
                    "takes {name} to be set on every row of {}",
                    short(&base.nodes[node].table)
                ));
                Expr::compound(&[CORE, name])
            }
            (None, None) => strict.rewrite(key, missing),
        };
        filters.push(Expr::IsNull {
            expr: Box::new(expr),
            negated: true,
        });
    }
    filters
}

impl Base {
    /// Add a column for `definition`, named `name` when that is free. Returns its name.
    pub fn add_column(&mut self, name: &str, definition: &Expr) -> String {
        let naming = Naming::strict(&self.nodes);
        let text = naming.text(definition);
        if let Some((name, _)) = self
            .columns
            .iter()
            .find(|(_, e)| !has_window(e) && naming.text(e) == text)
        {
            return name.clone();
        }
        let taken = |n: &str| self.columns.iter().any(|(c, _)| c == n);
        let mut chosen = name.to_string();
        if taken(&chosen) && is_column(definition) {
            if let Some((node, _)) = column_of(definition) {
                let table = singular(&short(&self.nodes[node].table).to_lowercase());
                // the joined side's copy of a key says whether a row matched
                chosen = if name.starts_with(&format!("{table}_")) {
                    format!("matched_{name}")
                } else {
                    format!("{table}_{name}")
                };
            }
        }
        // on a base that keeps its own query a bare `id` would not say whose it is
        if let (true, "id", Some((node, _))) = (
            self.anchor.is_some(),
            chosen.as_str(),
            column_of(definition),
        ) {
            let table = singular(&short(&self.nodes[node].table).to_lowercase());
            chosen = format!("{table}_id");
        }
        let stem = chosen.clone();
        let mut n = 2;
        while taken(&chosen) {
            chosen = format!("{stem}_{n}");
            n += 1;
        }
        self.columns.push((chosen.clone(), definition.clone()));
        chosen
    }

    /// The base as one query, or `None` when it could not be followed whole.
    pub fn query(&self) -> Option<Query> {
        relation_query(&Rel {
            nodes: self.nodes.clone(),
            filters: self.filters.clone(),
            columns: self.columns.clone(),
            open: self.open.clone(),
            blockers: self.blockers.clone(),
            group: self.group.clone(),
            qualify: self.qualify.clone(),
            ..Rel::default()
        })
    }
}

/// A relation as one query on the tables it reads, or `None` when it could not be followed whole.
pub(super) fn relation_query(rel: &Rel) -> Option<Query> {
    if !rel.blockers.is_empty() || rel.limited || rel.nodes.is_empty() || rel.columns.is_empty() {
        return None;
    }
    let aliases = aliases_of(rel.nodes.iter().enumerate());
    let write = |e: &Expr| {
        let mut e = e.clone();
        let _ = kumosql_pipeline::sqlutil::replace_columns::<()>(&mut e, &mut |c| {
            Ok(match column_of(c) {
                Some((node, path)) if path_text(path) == WHOLE_ROW => {
                    Expr::Identifier(Ident::new(aliases[&node].clone()))
                }
                Some((node, path)) => {
                    let mut parts = vec![Ident::new(aliases[&node].clone())];
                    parts.extend(path.iter().cloned());
                    Expr::CompoundIdentifier(parts)
                }
                None => c.clone(),
            })
        });
        e
    };
    let mut projection: Vec<SelectItem> = Vec::new();
    for o in rel.open.iter().filter(|o| !o.known) {
        projection.push(SelectItem::QualifiedWildcard {
            qualifier: Expr::Identifier(Ident::new(aliases[&o.node].clone())),
            options: WildcardOptions {
                except: o.except.iter().map(|c| Ident::new(c.clone())).collect(),
                replace: Vec::new(),
            },
        });
    }
    for (name, e) in &rel.columns {
        let same = matches!(column_of(e), Some((_, path)) if path_text(path) == *name);
        projection.push(SelectItem::Expr {
            expr: write(e),
            alias: (!same).then(|| Ident::new(name.clone())),
        });
    }
    let mut from = TableWithJoins {
        relation: table_factor(&rel.nodes[0], &aliases[&0]),
        joins: Vec::new(),
    };
    for (i, node) in rel.nodes.iter().enumerate().skip(1) {
        let step = node.step.as_ref()?;
        let mut on: Vec<Expr> = step
            .on
            .iter()
            .map(|(a, b)| eq(write(a), write(b)))
            .collect();
        on.extend(step.extra.iter().map(write));
        let on = Expr::and_all(on);
        from.joins.push(Join {
            kind: if on.is_none() {
                JoinKind::Cross
            } else {
                step.kind
            },
            natural: false,
            relation: table_factor(node, &aliases[&i]),
            constraint: on.map_or(JoinConstraint::None, JoinConstraint::On),
        });
    }
    let mut select = Select::new(projection);
    select.from = vec![from];
    select.where_clause = Expr::and_all(rel.filters.iter().map(write));
    let keys = rel
        .group
        .iter()
        .flatten()
        .filter(|g| !nodes_of(g).is_empty());
    let keys: Vec<GroupByItem> = keys.map(|g| GroupByItem::Expr(write(g))).collect();
    select.group_by = (!keys.is_empty()).then_some(GroupBy::Items(keys));
    select.having = Expr::and_all(rel.having.iter().map(write));
    select.qualify = Expr::and_all(rel.qualify.iter().map(write));
    if select.qualify.is_some() && select.where_clause.is_none() {
        select.where_clause = Some(Expr::Literal(Literal::Bool(true)));
    }
    Some(Query::from_select(select))
}

/// Counts the rows a model's old query and its rewrite do not share, duplicates included.
/// `core` is the base's own query, read in place of the stored table so that both sides see the
/// same source rows. Rows are compared column by column, or whole when `columns` cannot be named.
pub(super) fn check_sql(
    old: &Query,
    rewrite: &Query,
    core: Option<&Query>,
    table: &str,
    columns: Option<&[(String, Expr)]>,
) -> Option<String> {
    // a whole row goes by a name no column is likely to have
    let (o, n) = match columns {
        Some(_) => ("o", "n"),
        None => ("kumo_old_row", "kumo_new_row"),
    };
    let row = |alias: &str| -> Option<String> {
        let Some(columns) = columns else {
            return Some(format!("TO_JSON_STRING({alias})"));
        };
        let fields: Option<Vec<String>> = columns
            .iter()
            .map(|(c, _)| {
                let c = crate::stand_in_discovery::quote_column(c)?;
                Some(format!("{alias}.{c} AS {c}"))
            })
            .collect();
        Some(format!("TO_JSON_STRING(STRUCT({}))", fields?.join(", ")))
    };
    let mut rewrite = rewrite.clone();
    let mut with = String::new();
    if let Some(core) = core {
        rewrite.visit_tables_mut(&mut |factor, _| {
            if let TableFactor::Table { name, .. } = factor {
                if name.parts().join(".") == table {
                    *name = ObjectName::new(["kumo_core"]);
                }
            }
        });
        with = format!("kumo_core AS (\n{}\n), ", query_to_sql(core));
    }
    let sql = format!(
        "WITH {with}kumo_old AS (\n{}\n), kumo_new AS (\n{}\n)\nSELECT COUNT(*) AS violations FROM (SELECT row_json FROM (SELECT {} AS row_json, 1 AS side FROM kumo_old AS {o} UNION ALL SELECT {} AS row_json, -1 AS side FROM kumo_new AS {n}) AS sides GROUP BY row_json HAVING SUM(side) != 0) AS differences",
        query_to_sql(old),
        query_to_sql(&rewrite),
        row(o)?,
        row(n)?,
    );
    kumosql_sql::validate_generated_readonly_query(&sql).ok()?;
    Some(sql)
}

/// The columns of `e` a reader would need by name.
pub(super) fn column_name(e: &Expr) -> String {
    let mut name = String::new();
    visit_columns(e, &mut |c| {
        if let Some((_, path)) = column_of(c) {
            name = path
                .last()
                .map(|p| p.value.to_lowercase())
                .unwrap_or_default();
        }
    });
    name
}
