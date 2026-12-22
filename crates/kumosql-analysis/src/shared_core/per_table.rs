//! The rewrite of last resort: a model whose joins cannot move to the base as they are written
//! still reads its tables from it, one at a time.
//!
//! Each table reference becomes a subquery that gives the same table back from the base: the
//! columns the model reads, under their own names, one row per key. Every join, clause and scope
//! of the model stays as written, so it does not matter which syntax they use. What can differ is
//! the rows: a base that inner joins a table lacks its unmatched rows. A table whose missing rows
//! the model may need is left alone unless nothing else can be read, and then a note says so.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::sqlutil::{is_date_part, visit_columns};
use kumosql_sql::ast::*;

use super::plan::{grain_node, Base, Facts};
use super::rewrite::{parts_of, Rewrite};
use super::trace::{
    column, column_of, nodes_of, plain_text, renumber, unresolved, Env, Naming, Node, Rel, Source,
    WHOLE_ROW,
};
use super::Engine;
use crate::stand_in_discovery::singular;

/// Starts the note on every such rewrite.
pub(super) const BY_TABLE: &str = "reads its tables from the base one at a time";

/// A table reference: its name as written and the name its columns go by, lower-case.
type Read = (String, String);

/// What the base may gain.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Gains {
    Columns,
    /// Its query cannot be written here, so only what it holds can be read.
    Nothing,
}

/// One item of a `FROM` clause.
struct Item {
    kind: JoinKind,
    /// The tables behind it, by the name joins compare.
    tables: BTreeSet<String>,
    read: Option<Read>,
}

/// How a whole query names and reads its tables.
#[derive(Default)]
struct Uses {
    /// Alias to the columns read through it.
    qualified: BTreeMap<String, BTreeSet<String>>,
    /// Alias to the tables or subqueries it stands for.
    aliases: BTreeMap<String, BTreeSet<String>>,
    /// Column names without a table.
    bare: BTreeSet<String>,
    /// Names the query gives to its own columns.
    given: BTreeSet<String>,
    /// Aliases read as a whole row.
    rows: BTreeSet<String>,
    /// Every table is read whole.
    everything: bool,
    selects: Vec<Select>,
}

fn read_of(factor: &TableFactor) -> Option<Read> {
    let TableFactor::Table {
        name,
        alias,
        system_time: None,
        sample: None,
    } = factor
    else {
        return None;
    };
    let parts = name.parts();
    let called = alias.as_ref().map(|a| a.value.clone());
    let called = called.or_else(|| parts.last().cloned())?;
    Some((parts.join(".").to_lowercase(), called.to_lowercase()))
}

impl Visitor for Uses {
    fn visit_query(&mut self, q: &Query) {
        self.everything |= q.is_pipe();
    }

    fn visit_select(&mut self, s: &Select) {
        for item in &s.projection {
            match item {
                SelectItem::Expr { alias, .. } => {
                    self.given
                        .extend(alias.iter().map(|a| a.value.to_lowercase()));
                }
                SelectItem::QualifiedWildcard { qualifier, .. } => {
                    let parts = parts_of(qualifier);
                    match parts.as_slice() {
                        [only] => {
                            self.rows.insert(only.value.to_lowercase());
                        }
                        [table, column, ..] => {
                            self.qualified
                                .entry(table.value.to_lowercase())
                                .or_default()
                                .insert(column.value.to_lowercase());
                        }
                        [] => self.everything = true,
                    }
                }
                SelectItem::Wildcard(_) => {
                    let joined = s.from.iter().flat_map(|t| {
                        std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation))
                    });
                    for factor in joined {
                        match (read_of(factor), factor) {
                            (Some((_, alias)), _) => {
                                self.rows.insert(alias);
                            }
                            (None, TableFactor::NestedJoin { .. }) => self.everything = true,
                            _ => {}
                        }
                    }
                }
            }
        }
        for join in s.from.iter().flat_map(|t| &t.joins) {
            self.everything |= join.natural;
            if let JoinConstraint::Using(columns) = &join.constraint {
                self.bare
                    .extend(columns.iter().map(|c| c.value.to_lowercase()));
            }
        }
        self.selects.push(s.clone());
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        let stands_for = match read_of(factor) {
            Some((table, alias)) => Some((alias, table)),
            None => factor
                .alias()
                .map(|a| (a.value.to_lowercase(), format!("({factor:?})"))),
        };
        if let Some((alias, what)) = stands_for {
            self.aliases.entry(alias).or_default().insert(what);
        }
    }

    fn visit_expr(&mut self, e: &Expr) {
        match e {
            Expr::Identifier(i) if !is_date_part(e) => {
                self.bare.insert(i.value.to_lowercase());
            }
            Expr::CompoundIdentifier(parts) => {
                let mut parts = parts.iter().map(|p| p.value.to_lowercase());
                if let (Some(first), Some(second)) = (parts.next(), parts.next()) {
                    self.qualified.entry(first).or_default().insert(second);
                }
            }
            _ => {}
        }
    }
}

impl Uses {
    fn of(query: &Query) -> Uses {
        let mut uses = Uses::default();
        walk_query(query, &mut uses);
        // `o.items` is a column of `o`, in an expression or in a `FROM`; what is not an alias is
        // a column whose field is read
        let named: BTreeSet<String> = uses.aliases.keys().cloned().collect();
        let paths: Vec<String> = uses.aliases.values().flatten().cloned().collect();
        for path in paths {
            if let Some((first, rest)) = path.split_once('.') {
                if named.contains(first) {
                    let column = rest.split('.').next().unwrap_or(rest).to_string();
                    let first = first.to_string();
                    uses.qualified.entry(first).or_default().insert(column);
                }
            }
        }
        let fields = uses.qualified.keys().filter(|q| !named.contains(*q));
        uses.bare.extend(fields.cloned().collect::<Vec<_>>());
        let rows: Vec<String> = uses.bare.intersection(&named).cloned().collect();
        uses.rows.extend(rows);
        uses.bare.retain(|name| !named.contains(name));
        uses
    }

    /// The names without a table in the one `SELECT` that reads `read` and nothing else.
    fn alone(&self, read: &Read) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for s in &self.selects {
            let [only] = s.from.as_slice() else { continue };
            if !only.joins.is_empty() || read_of(&only.relation).as_ref() != Some(read) {
                continue;
            }
            let mut inner = Uses::default();
            walk_select(s, &mut inner);
            if inner.selects.len() == 1 {
                out.extend(inner.bare);
            }
        }
        out
    }
}

/// The tables that must have a match for the base to hold a row of node `at`.
fn required(nodes: &[Node], at: usize) -> BTreeSet<usize> {
    let parents = |n: usize| -> BTreeSet<usize> {
        let step = nodes[n].step.iter();
        let read = step.flat_map(|s| s.on.iter().map(|(_, b)| b).chain(&s.extra));
        read.flat_map(nodes_of).filter(|p| *p != n).collect()
    };
    let mut held = BTreeSet::from([at]);
    loop {
        let mut more = held.clone();
        for (n, node) in nodes.iter().enumerate() {
            let up = parents(n);
            if held.contains(&n) {
                more.extend(&up);
                if n > 0 && up.is_empty() {
                    more.insert(0);
                }
            } else if let Some(step) = &node.step {
                if step.kind != JoinKind::Left && (up.is_empty() || !up.is_disjoint(&held)) {
                    more.insert(n);
                }
            }
        }
        if more == held {
            break;
        }
        held = more;
    }
    held.remove(&at);
    held
}

/// The tables item `k` of a `FROM` only counts together with.
fn matched(items: &[Item], k: usize) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (j, item) in items.iter().enumerate() {
        let together = match j.cmp(&k) {
            std::cmp::Ordering::Less => !matches!(items[k].kind, JoinKind::Right | JoinKind::Full),
            std::cmp::Ordering::Equal => false,
            std::cmp::Ordering::Greater => {
                matches!(
                    item.kind,
                    JoinKind::Inner | JoinKind::Cross | JoinKind::Right
                )
            }
        };
        if together {
            out.extend(item.tables.iter().cloned());
        }
    }
    out
}

/// A table reference the base can stand for.
struct Found {
    node: usize,
    rel: Rel,
    /// `None` when they cannot be told: the row is read whole.
    columns: Option<BTreeSet<String>>,
    /// Tables without whose match the base lacks rows this model may read.
    lost: BTreeSet<String>,
}

fn quoted(name: &str) -> String {
    format!("`{name}`")
}

impl Engine<'_> {
    /// Read the tables of consumer `i` from `base` one at a time, or say why none can be.
    pub(super) fn by_table(
        &self,
        i: usize,
        base: &mut Base,
        gains: Gains,
        facts: &Facts<'_>,
    ) -> Result<Rewrite, String> {
        let model = &self.models[i];
        let uses = Uses::of(model.query);
        let mut reads: BTreeMap<Read, TableFactor> = BTreeMap::new();
        let mut out = model.query.clone();
        out.visit_tables_mut(&mut |factor, is_cte| {
            if let Some(read) = read_of(factor).filter(|_| !is_cte) {
                let path = read.0.split_once('.');
                if path.is_none_or(|(first, _)| !uses.aliases.contains_key(first)) {
                    reads.entry(read).or_insert_with(|| factor.clone());
                }
            }
        });

        let froms = self.froms(model.query, &uses);
        let mut found: BTreeMap<Read, Found> = BTreeMap::new();
        for (read, factor) in &reads {
            let Some((node, rel)) = self.held_table(factor, base, facts) else {
                continue;
            };
            let Ok(columns) = self.columns_of_read(read, &rel, &model.rel, &uses) else {
                continue;
            };
            let needs: BTreeSet<String> = required(&base.nodes, node)
                .into_iter()
                .map(|n| base.nodes[n].table.clone())
                .collect();
            let mut lost = BTreeSet::new();
            let mut placed = false;
            for items in &froms {
                for k in (0..items.len()).filter(|&k| items[k].read.as_ref() == Some(read)) {
                    placed = true;
                    lost.extend(needs.difference(&matched(items, k)).cloned());
                }
            }
            if !placed {
                lost = needs;
            }
            let read_as = Found {
                node,
                rel,
                columns,
                lost,
            };
            found.insert(read.clone(), read_as);
        }
        // rows the model may need are only given up when nothing can be read without that
        let least = found.values().map(|f| f.lost.len()).min();
        found.retain(|_, f| Some(f.lost.len()) == least);
        // and so are whole rows, which a base would hold as one column
        if found.values().any(|f| f.columns.is_some()) {
            found.retain(|_, f| f.columns.is_some());
        }

        let mut notes = BTreeSet::new();
        let mut held = BTreeSet::new();
        let mut written: BTreeMap<Read, Query> = BTreeMap::new();
        for (read, table) in &found {
            let mut wider = base.clone();
            let mut said = BTreeSet::new();
            let mut names = BTreeSet::new();
            let query = self.table_from(&mut wider, table, gains, facts, &mut said, &mut names);
            if let Some(query) = query {
                *base = wider;
                notes.append(&mut said);
                held.append(&mut names);
                written.insert(read.clone(), query);
            }
        }
        if written.is_empty() {
            return Err("none of its tables can be read from the base".into());
        }
        out.visit_tables_mut(&mut |factor, is_cte| {
            let read = read_of(factor).filter(|_| !is_cte);
            let query = read.as_ref().and_then(|r| written.get(r));
            if let (Some((_, alias)), Some(query)) = (&read, query) {
                let named = factor.alias().cloned();
                *factor = TableFactor::Derived {
                    subquery: Box::new(query.clone()),
                    alias: Some(named.unwrap_or_else(|| Ident::new(alias.clone()))),
                    sample: None,
                };
            }
        });
        if kumosql_sql::parse_query(&kumosql_sql::query_to_sql(&out)).is_err() {
            return Err("the rewrite could not be written back as SQL".into());
        }
        Ok(Rewrite {
            query: out,
            notes,
            reads: held,
            places: BTreeSet::new(),
        })
    }

    /// The base node that holds the table `factor` reads, and that read on its own.
    fn held_table(
        &self,
        factor: &TableFactor,
        base: &Base,
        facts: &Facts<'_>,
    ) -> Option<(usize, Rel)> {
        let mut tracer = self.tracer.borrow_mut();
        let whole = tracer.factor(factor, &Env::new()).0;
        let leaf = tracer.model_leaf(factor, &Env::new());
        [Some(whole), leaf]
            .into_iter()
            .flatten()
            .find_map(|mut rel| {
                let plain = rel.seal(false)
                    && rel.nodes.len() == 1
                    && rel.filters.is_empty()
                    && rel.group.is_none()
                    && !rel.limited
                    && rel.blockers.is_empty();
                if !plain || rel.nodes[0].derived.is_some() {
                    return None;
                }
                let conditions = |n: &Node, nodes: &[Node]| -> BTreeSet<String> {
                    let all = n.filters.iter().chain(&n.qualify);
                    all.map(|e| plain_text(e, nodes)).collect()
                };
                let mine = &rel.nodes[0];
                let wanted = conditions(mine, &rel.nodes);
                let node = base.nodes.iter().position(|b| {
                    let models = (facts.in_repo)(&b.read) || (facts.in_repo)(&mine.read);
                    b.table == mine.table
                        && conditions(b, &base.nodes) == wanted
                        && (b.read == mine.read || !models || copies(b, mine))
                })?;
                Some((node, rel))
            })
    }

    /// The columns the query reads of one table; `Ok(None)` when they cannot be told, and `Err`
    /// when it reads something that is no column of it.
    fn columns_of_read(
        &self,
        read: &Read,
        rel: &Rel,
        model: &Rel,
        uses: &Uses,
    ) -> Result<Option<BTreeSet<String>>, ()> {
        let (_, alias) = read;
        let whole = uses.everything || uses.rows.contains(alias);
        let named = uses.qualified.get(alias).cloned().unwrap_or_default();
        let shared = uses.aliases.get(alias).is_some_and(|a| a.len() > 1);
        if rel.open.iter().all(|o| o.known) {
            let all: BTreeSet<String> = rel.columns.iter().map(|(n, _)| n.clone()).collect();
            if whole {
                return Ok(Some(all));
            }
            // a pseudo-column is not in the base
            if !shared && !named.is_subset(&all) {
                return Err(());
            }
            let wanted: BTreeSet<String> = named.union(&uses.bare).cloned().collect();
            return Ok(Some(all.intersection(&wanted).cloned().collect()));
        }
        let pseudo = [
            "_partitiontime",
            "_partitiondate",
            "_table_suffix",
            "_file_name",
        ];
        if named
            .iter()
            .chain(&uses.bare)
            .any(|n| pseudo.contains(&n.as_str()))
        {
            return Err(()); // no row holds it
        }
        if whole {
            return Ok(None);
        }
        // which table a bare name belongs to is only known where the model could be followed
        let traced = |table: &dyn Fn(&str) -> bool| -> BTreeSet<String> {
            let nodes = model.nodes.iter().enumerate();
            nodes
                .filter(|(_, n)| table(&n.table))
                .flat_map(|(at, _)| super::plan::node_columns(model, at))
                .collect()
        };
        let table = &rel.nodes[0].table;
        let own = traced(&|t| t == table);
        let others = traced(&|t| t != table);
        let mut out = named;
        if shared && !out.is_subset(&own) {
            return Ok(None);
        }
        let alone = uses.alone(read);
        for name in &uses.bare {
            let listed = rel.columns.iter().any(|(n, _)| n == name);
            if own.contains(name) || alone.contains(name) || listed {
                out.insert(name.clone());
            } else if !others.contains(name)
                && !uses.given.contains(name)
                && !uses
                    .selects
                    .iter()
                    .any(|s| self.owned_elsewhere(name, read, s, uses))
            {
                return Ok(None);
            }
        }
        Ok(Some(out))
    }

    /// Whether `name` is written in a `SELECT` that reads one other table and nothing else.
    fn owned_elsewhere(&self, name: &str, read: &Read, s: &Select, uses: &Uses) -> bool {
        let [only] = s.from.as_slice() else {
            return false;
        };
        read_of(&only.relation)
            .filter(|other| other != read && only.joins.is_empty())
            .is_some_and(|other| uses.alone(&other).contains(name))
    }

    /// Every `FROM` of the query, with the tables behind each item.
    fn froms(&self, query: &Query, uses: &Uses) -> Vec<Vec<Item>> {
        struct Ctes(BTreeMap<String, Query>);
        impl Visitor for Ctes {
            fn leave_cte(&mut self, _: &With, cte: &Cte) {
                let name = cte.name.value.to_lowercase();
                self.0.insert(name, (*cte.query).clone());
            }
        }
        let mut ctes = Ctes(BTreeMap::new());
        walk_query(query, &mut ctes);
        let tables = |factor: &TableFactor| -> BTreeSet<String> {
            struct Tables(Vec<TableFactor>);
            impl Visitor for Tables {
                fn visit_table_factor(&mut self, factor: &TableFactor) {
                    if matches!(factor, TableFactor::Table { .. }) {
                        self.0.push(factor.clone());
                    }
                }
            }
            let mut out = BTreeSet::new();
            let mut seen = BTreeSet::new();
            let mut left = Tables(Vec::new());
            walk_table_factor(factor, &mut left);
            while let Some(next) = left.0.pop() {
                let TableFactor::Table { name, .. } = &next else {
                    continue;
                };
                let name = name.parts().join(".").to_lowercase();
                if let Some(cte) = ctes.0.get(&name) {
                    if seen.insert(name) {
                        walk_query(cte, &mut left);
                    }
                    continue;
                }
                let rel = self.tracer.borrow_mut().factor(&next, &Env::new()).0;
                out.extend(rel.nodes.into_iter().map(|n| n.table));
            }
            out
        };
        let item = |factor: &TableFactor, kind| Item {
            kind,
            tables: tables(factor),
            read: read_of(factor),
        };
        let from = |s: &Select| -> Vec<Item> {
            let mut items = Vec::new();
            for t in &s.from {
                items.push(item(&t.relation, JoinKind::Cross));
                items.extend(t.joins.iter().map(|j| item(&j.relation, j.kind)));
            }
            items
        };
        uses.selects.iter().map(from).collect()
    }

    /// One table as the base holds it: its columns by name, one row per row of the table.
    fn table_from(
        &self,
        base: &mut Base,
        found: &Found,
        gains: Gains,
        facts: &Facts<'_>,
        notes: &mut BTreeSet<String>,
        reads: &mut BTreeSet<String>,
    ) -> Option<Query> {
        let Found {
            node,
            rel,
            columns,
            lost,
        } = found;
        let at = *node;
        let short = crate::stand_in_discovery::last_part(&base.nodes[at].table).to_string();
        let mut read = |base: &mut Base, name: &str, e: &Expr| -> Option<String> {
            if unresolved(e) {
                return None;
            }
            if nodes_of(e).is_empty() {
                return Some(kumosql_sql::expr_to_sql(e));
            }
            let naming = Naming::strict(&base.nodes);
            let text = naming.text(e);
            let held = base.columns.iter().find(|(_, c)| {
                !kumosql_pipeline::sqlutil::has_window(c)
                    && !nodes_of(c).is_empty()
                    && naming.text(c) == text
            });
            let held = held.map(|(n, _)| n.clone());
            let open = column_of(e).is_some_and(|(n, path)| {
                let column = path[0].value.to_lowercase();
                path.len() == 1
                    && base
                        .open
                        .iter()
                        .any(|o| o.node == n && !o.known && !o.except.contains(&column))
            });
            let name = match held {
                Some(held) => held,
                None if open => name.to_string(),
                None if gains == Gains::Columns => base.add_column(name, e),
                None => return None,
            };
            let sql = format!("core.{}", quoted(&name));
            reads.insert(name);
            Some(sql)
        };
        let tracer = self.tracer.borrow();
        let source = Source::new(String::new(), rel);
        let on_base = |name: &str| {
            let e = tracer.lookup(name, &source, rel, true)?;
            Some(renumber(&e, &|_| at))
        };

        // in the table's own order, which `SELECT *` and a whole row show
        let whole = columns.is_none();
        let columns = &columns.clone().unwrap_or_default();
        let listed = rel.columns.iter().map(|(n, _)| n);
        let ordered: Vec<&String> = listed
            .filter(|n| columns.contains(*n))
            .chain(
                columns
                    .iter()
                    .filter(|c| !rel.columns.iter().any(|(n, _)| n == *c)),
            )
            .collect();
        let mut projection = Vec::new();
        for name in ordered {
            let sql = read(base, name, &on_base(name)?)?;
            projection.push(format!("{sql} AS {}", quoted(name)));
        }
        if whole {
            let row = singular(&short.to_lowercase()) + "_row";
            let sql = read(base, &row, &column(at, WHOLE_ROW))?;
            projection.push(format!("{sql}.*"));
            notes.insert(format!(
                "the base holds rows of {short} whole, as {row}, because its columns are not \
                 known: with a schema only those read would be added"
            ));
        }

        // rows of the base that hold no row of this table
        let mut present = Vec::new();
        if let Some(step) = &base.nodes[at].step.clone() {
            let (key, _) = step.on.first()?;
            let name = super::plan::column_name(key);
            present.push(read(base, &name, key)?);
        }
        if let Some(anchor) = base.anchor.clone() {
            let (_, e) = base.columns.iter().find(|(n, _)| *n == anchor)?.clone();
            present.push(read(base, &anchor, &e)?);
        }

        let one_each = if base.anchor.is_some() {
            at == 0
        } else {
            !base.reshapes_rows()
                && base.blockers.is_empty()
                && grain_node(&base.nodes, facts) == at
        };
        let mut tail = String::new();
        let mut distinct = "";
        if !one_each {
            match self.key_of(base, at, rel, columns, facts) {
                Some(key) => {
                    let mut keys = Vec::new();
                    for name in &key {
                        keys.push(read(base, name, &column(at, name))?);
                    }
                    let keys = keys.join(", ");
                    tail = format!(
                        " QUALIFY ROW_NUMBER() OVER (PARTITION BY {keys} ORDER BY {keys}) = 1"
                    );
                    let set: BTreeSet<String> = key.iter().cloned().collect();
                    if !(facts.declared_unique)(&base.nodes[at].read, &set) {
                        notes.insert(format!("takes {short} to be unique on {}", key.join(", ")));
                    }
                }
                None if projection.is_empty() => return None,
                None => {
                    distinct = "DISTINCT ";
                    notes.insert(format!(
                        "takes no two rows of {short} to agree on every column it reads"
                    ));
                }
            }
        }
        if projection.is_empty() {
            projection.push("1 AS `present`".into());
        }
        let mine = &rel.nodes[0].read;
        if *mine != base.nodes[at].read {
            notes.insert(format!(
                "takes {mine} and {} to hold the same rows",
                base.nodes[at].read
            ));
        }
        if !lost.is_empty() {
            let without: Vec<&str> = lost
                .iter()
                .map(|t| crate::stand_in_discovery::last_part(t))
                .collect();
            notes.insert(format!(
                "the base lacks rows of {short} without a match in {}, which this model may need: \
                 do not use the rewrite unless its check finds none",
                without.join(", ")
            ));
        }
        for f in &base.filters {
            notes.insert(format!(
                "the base only holds rows where {}",
                Naming::strict(&base.nodes).text(f)
            ));
        }
        let mut seen = BTreeSet::new();
        present.retain(|p| seen.insert(p.clone()));
        let filter = if present.is_empty() {
            (!tail.is_empty()).then(|| " WHERE TRUE".to_string())
        } else {
            let all: Vec<String> = present.iter().map(|p| format!("{p} IS NOT NULL")).collect();
            Some(format!(" WHERE {}", all.join(" AND ")))
        };
        let sql = format!(
            "SELECT {distinct}{} FROM {} AS core{}{tail}",
            projection.join(", "),
            quoted(&base.table),
            filter.unwrap_or_default(),
        );
        kumosql_sql::parse_query(&sql).ok()
    }

    /// Columns that identify a row of the table at node `at`, declared or by their name.
    fn key_of(
        &self,
        base: &Base,
        at: usize,
        rel: &Rel,
        columns: &BTreeSet<String>,
        facts: &Facts<'_>,
    ) -> Option<Vec<String>> {
        let node = &base.nodes[at];
        let declared = self.unique_keys(&node.read).into_iter().flatten();
        if let Some(key) = declared.filter(|k| !k.is_empty()).min_by_key(|k| k.len()) {
            return Some(key.iter().map(|c| c.to_lowercase()).collect());
        }
        let mut names: BTreeSet<String> = columns.clone();
        names.extend(rel.columns.iter().map(|(n, _)| n.clone()));
        let steps = base.nodes.iter().filter_map(|n| n.step.as_ref());
        let on = steps.flat_map(|s| s.on.iter().flat_map(|(a, b)| [a, b]));
        for e in on.chain(base.columns.iter().map(|(_, e)| e)) {
            visit_columns(e, &mut |c| {
                if let Some((n, [only])) = column_of(c) {
                    if n == at {
                        names.insert(only.value.to_lowercase());
                    }
                }
            });
        }
        let unique = |c: &String| facts.looks_unique(&node.table, &BTreeSet::from([c.clone()]));
        names.into_iter().find(unique).map(|c| vec![c])
    }
}

/// Whether two reads are unfiltered copies of one source.
fn copies(a: &Node, b: &Node) -> bool {
    let root = |n: &Node| n.mirror.as_ref().map_or(n.read.clone(), |m| m.root.clone());
    let whole = |n: &Node| n.mirror.as_ref().is_none_or(|m| m.unfiltered);
    root(a) == root(b) && whole(a) && whole(b)
}
