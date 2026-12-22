//! A base whose query cannot be followed (a union, a grouping, a deduplication) keeps that query,
//! and the columns it lacks are joined to it on a key it already holds.
//!
//! Consumers are rewritten over an imagined base: the table that key belongs to, with the lookups
//! the consumers join to it. That the real base holds each row of that table exactly once is
//! assumed, said in a note, and left to each rewrite's check.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::sqlutil::replace_columns;
use kumosql_sql::ast::*;

use super::canonical::Equal;
use super::per_table::Gains;
use super::plan::{grain_node, relation_query, Base, Facts};
use super::trace::{
    column, column_of, joins_behind, plain_text, source_table, Node, Origin, Rel, Step,
};
use super::{models_reached, rewrite, Engine, Serving};

/// Lookups joined to one base, at most.
const MAX_LOOKUPS: usize = 24;

/// What an extended base is.
pub(super) struct Kept {
    /// The column of the base that holds the key, and the table whose rows it identifies.
    pub anchor: String,
    pub table: String,
    /// The joins of the lookups, as `a.x = b.y`.
    pub joins: Vec<String>,
    /// The base's own query with the columns joined to it.
    pub query: Query,
}

/// `child.column` is looked up from `parent.column`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Lookup {
    parent: String,
    child: String,
    from: String,
    column: String,
}

impl Engine<'_> {
    /// Serve consumers of an existing base that cannot be followed by joining to its own query
    /// what it lacks. `false` leaves `serving` as it was.
    pub(super) fn keep_base(
        &self,
        serving: &mut Serving,
        members: &[usize],
        shared: &BTreeSet<String>,
        facts: &Facts<'_>,
    ) -> bool {
        let Some(at) = serving.model else {
            return false;
        };
        let model = &self.models[at];
        // a base that drops rows only stands for the rows of a table where nothing else can
        let base = &serving.base;
        let filtered = !base.filters.is_empty() || base.nodes.iter().any(|n| !n.filters.is_empty());
        if filtered && base.blockers.is_empty() && !base.reshapes_rows() {
            return false;
        }
        let consumers: Vec<usize> = serving.fits.keys().copied().collect();
        let Some(found) = self.anchor(&serving.base, &consumers, facts) else {
            return false;
        };
        let ((table, anchor, key), own_grain) = found;
        let (nodes, joins) = self.lookups(&model.key, &table, &consumers, members, facts);
        let columns = kept_columns(&serving.base, &nodes, &anchor, &key);
        let mut rows = Base {
            table: serving.base.table.clone(),
            existing: columns.len(),
            own_nodes: nodes.len(),
            origins: serving.base.origins.clone(),
            anchor: Some(anchor.clone()),
            nodes,
            columns,
            ..Base::default()
        };
        let mut scoped = BTreeMap::new();
        let mut refused = BTreeMap::new();
        for &i in &consumers {
            let mut wider = rows.clone();
            let found = rewrite::rewrite(
                self.models[i].query,
                &mut self.tracer.borrow_mut(),
                &mut wider,
                facts,
                shared,
            );
            let found = found.or_else(|why| {
                wider = rows.clone();
                self.table_by_table(i, &mut wider, Gains::Columns, facts, why)
            });
            match found {
                Ok(mut found) => {
                    if filtered {
                        found.notes.insert(
                            "the base lacks rows of its own tables that it filters out: do not \
                             use the rewrite unless its check finds none"
                                .into(),
                        );
                    }
                    rows = wider;
                    scoped.insert(i, found);
                }
                Err(why) => {
                    refused.insert(i, why);
                }
            }
        }
        if scoped.is_empty() {
            return false;
        }
        let Some(query) = extended(model.query, &serving.base, &rows) else {
            return false;
        };
        for (i, why) in refused {
            serving.fits.insert(i, Err(why));
        }
        serving.coarse.retain(|i| !scoped.contains_key(i));
        serving.scoped = scoped;
        // what is finer than the base's rows stays lacking
        serving.lacking.retain(|c| {
            let held = |(_, e): &(String, Expr)| plain_text(e, &rows.nodes) == c.expression;
            !own_grain && !rows.columns.iter().any(held)
        });
        serving.base = rows;
        serving.kept = Some(Kept {
            anchor,
            table,
            joins,
            query,
        });
        true
    }

    /// The table most consumers have the grain of that the base carries the key of, or else one
    /// they read: `(table, the base's column, the table's column)`, and whether it is their grain.
    fn anchor(
        &self,
        base: &Base,
        consumers: &[usize],
        facts: &Facts<'_>,
    ) -> Option<((String, String, String), bool)> {
        let behind = joins_behind(&base.nodes);
        let equal = Equal::of(behind.iter().map(|j| j.1.as_str()));
        let carried = self.carried_keys(base);
        let mut votes: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for &i in consumers {
            let nodes = &self.models[i].rel.nodes;
            if let Some(table) = nodes.get(grain_node(nodes, facts)).and_then(source_table) {
                votes.entry(table).or_default().0 += 1;
            }
            for table in nodes
                .iter()
                .filter_map(source_table)
                .collect::<BTreeSet<_>>()
            {
                votes.entry(table).or_default().1 += 1;
            }
        }
        votes
            .into_iter()
            .filter(|(table, _)| {
                // a grouped or deduplicated base must be as fine as the table
                let grain = base.grain.as_ref();
                grain.is_none_or(|keys| self.identifies(keys, table, &equal))
            })
            .filter_map(|(table, n)| {
                let (output, column) = carried.get(&table)?;
                Some((n, (table, output.clone(), column.clone())))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
            .map(|((grain, _), found)| (found, grain > 0))
    }

    /// `table` and every table the consumers look up from it by that table's key, as nodes of one
    /// join tree.
    fn lookups(
        &self,
        base: &str,
        table: &str,
        consumers: &[usize],
        members: &[usize],
        facts: &Facts<'_>,
    ) -> (Vec<Node>, Vec<String>) {
        let mut written: BTreeMap<Lookup, usize> = BTreeMap::new();
        for &i in consumers {
            let nodes = &self.models[i].rel.nodes;
            for (at, node) in nodes.iter().enumerate() {
                let Some(step) = &node.step else {
                    continue;
                };
                let [(mine, other)] = step.on.as_slice() else {
                    continue;
                };
                let (Some((a, [x])), Some((b, [y]))) = (column_of(mine), column_of(other)) else {
                    continue;
                };
                if a != at || !step.extra.is_empty() {
                    continue;
                }
                for (child, x, parent, y) in [(a, x, b, y), (b, y, a, x)] {
                    let child = &nodes[child];
                    let column = x.value.to_lowercase();
                    let plain = child.derived.is_none() && child.filters.is_empty();
                    let one = facts.looks_unique(&child.table, &BTreeSet::from([column.clone()]));
                    if plain && one && !child.table.starts_with('(') {
                        let lookup = Lookup {
                            parent: nodes[parent].table.clone(),
                            child: child.table.clone(),
                            from: y.value.to_lowercase(),
                            column,
                        };
                        *written.entry(lookup).or_default() += 1;
                    }
                }
            }
        }
        let mut nodes = vec![self.node(table, members)];
        let mut at: BTreeMap<String, usize> = BTreeMap::from([(table.to_string(), 0)]);
        let mut joins = Vec::new();
        while nodes.len() <= MAX_LOOKUPS {
            let next = written
                .iter()
                .filter(|(l, _)| at.contains_key(&l.parent) && !at.contains_key(&l.child))
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)));
            let Some((lookup, _)) = next else {
                break;
            };
            let mut node = self.node(&lookup.child, members);
            // a lookup built from the base cannot be joined back into it
            let reads = models_reached(self.pipeline, self.reads(&node));
            if reads.contains(base) {
                written.remove(&lookup.clone());
                continue;
            }
            let (child, parent) = (nodes.len(), at[&lookup.parent]);
            node.step = Some(Step {
                kind: JoinKind::Left,
                on: vec![(column(child, &lookup.column), column(parent, &lookup.from))],
                extra: Vec::new(),
            });
            // written as every other join is: the lesser side first
            let mut sides = [
                format!("{}.{}", lookup.parent, lookup.from),
                format!("{}.{}", lookup.child, lookup.column),
            ];
            sides.sort();
            joins.push(sides.join(" = "));
            at.insert(lookup.child.clone(), child);
            nodes.push(node);
        }
        (nodes, joins)
    }
}

/// The base's columns on the looked-up tables: the ones that come from them keep their names and
/// stand for them; the others only hold their names. A column taken from a `UNION` is one of those
/// others, key apart: a branch may leave it `NULL` on the rows kept.
fn kept_columns(base: &Base, nodes: &[Node], anchor: &str, key: &str) -> Vec<(String, Expr)> {
    let at: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.table.as_str(), i))
        .collect();
    let on_nodes = |origin: &Origin| -> Option<Expr> {
        if let Some(table) = &origin.table {
            let name = origin.text.strip_prefix(&format!("{table}."))?;
            return Some(column(*at.get(table.as_str())?, name));
        }
        let mut e = kumosql_sql::parse_expr(&origin.text).ok()?;
        replace_columns::<()>(&mut e, &mut |c| {
            let Expr::CompoundIdentifier(parts) = c else {
                return Err(());
            };
            let (name, table) = parts.split_last().ok_or(())?;
            let table: Vec<&str> = table.iter().map(|p| p.value.as_str()).collect();
            let node = at.get(table.join(".").as_str()).ok_or(())?;
            Ok(column(*node, &name.value))
        })
        .ok()?;
        Some(e)
    };
    base.columns[..base.existing]
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            if name == anchor {
                return (name.clone(), column(0, key));
            }
            let united = super::trace::nodes_of(&base.columns[i].1)
                .iter()
                .any(|&n| base.nodes[n].table.starts_with('('));
            let one = base.origins.get(i).and_then(Option::as_ref);
            let found = one
                .filter(|o| o.len() == 1 && !united)
                .and_then(|o| on_nodes(o.first()?));
            let held = || Expr::Identifier(Ident::new(format!("~kept {name}")));
            (name.clone(), found.unwrap_or_else(held))
        })
        .collect()
}

/// The base's own query with the columns `rows` gained joined to it.
fn extended(own: &Query, base: &Base, rows: &Base) -> Option<Query> {
    let added = &rows.columns[rows.existing..];
    if added.is_empty() {
        return Some(own.clone());
    }
    // node 0 stands for the base itself; only the lookups some column is read through are joined
    let mut used: BTreeSet<usize> = added
        .iter()
        .flat_map(|(_, e)| super::trace::nodes_of(e))
        .collect();
    used.insert(0);
    for i in (1..rows.nodes.len()).rev() {
        if used.contains(&i) {
            if let Some((parent, _)) = rows.nodes[i]
                .step
                .as_ref()
                .and_then(|s| column_of(&s.on.first()?.1))
            {
                used.insert(parent);
            }
        }
    }
    let number: BTreeMap<usize, usize> =
        used.iter().enumerate().map(|(n, &i)| (i, n + 1)).collect();
    let moved = |e: &Expr| super::trace::renumber(e, &|n| number[&n]);
    let mut itself = rows.nodes[0].clone();
    itself.table = base.table.clone();
    itself.read = base.table.clone();
    itself.filters.clear();
    itself.qualify.clear();
    itself.mirror = None;
    let mut nodes = vec![itself];
    for &i in &used {
        let mut node = rows.nodes[i].clone();
        match node.step.as_mut() {
            Some(step) => {
                for (mine, other) in &mut step.on {
                    (*mine, *other) = (moved(mine), moved(other));
                }
            }
            None => {
                let key = rows
                    .columns
                    .iter()
                    .find(|(n, _)| Some(n) == rows.anchor.as_ref())?;
                node.step = Some(Step {
                    kind: JoinKind::Left,
                    on: vec![(moved(&key.1), column(0, &key.0))],
                    extra: Vec::new(),
                });
            }
        }
        nodes.push(node);
    }
    let columns = added.iter().map(|(n, e)| (n.clone(), moved(e))).collect();
    let mut query = relation_query(&Rel {
        nodes,
        columns,
        ..Rel::default()
    })?;
    let SetExpr::Select(select) = &mut query.body else {
        return None;
    };
    let from = select.from.first_mut()?;
    let TableFactor::Table { alias, .. } = &from.relation else {
        return None;
    };
    let alias = alias.clone()?;
    from.relation = TableFactor::Derived {
        subquery: Box::new(own.clone()),
        alias: Some(alias.clone()),
        sample: None,
    };
    select.projection.insert(
        0,
        SelectItem::QualifiedWildcard {
            qualifier: Expr::Identifier(alias),
            options: WildcardOptions::default(),
        },
    );
    Some(query)
}
