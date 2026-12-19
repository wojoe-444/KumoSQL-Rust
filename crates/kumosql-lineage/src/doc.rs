//! The lineage document: for every column of every table or view a script writes, the
//! original sources and conditions, the chain of writes (hops), and the control path each
//! source comes through.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::interp::{Interp, StatementInfo, R};
use crate::model::{Node, Origin, PathStep, StatementRef, Val};
use crate::state::{State, TableKind, TableObj};

/// One source of a column with the control paths it comes through (each path is the set of
/// branches and loops of the writes along one chain; an empty path is unconditional).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Source {
    pub origin: Origin,
    pub paths: Vec<Vec<PathStep>>,
}

/// One write along the way: a statement storing values into a column.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Hop {
    pub table: String,
    pub column: String,
    pub statement: StatementRef,
    pub part: String,
    pub path: Vec<PathStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnLineage {
    pub column: String,
    /// Where the values come from.
    pub sources: Vec<Source>,
    /// What decides which values or rows the column holds (filters, join keys, branch
    /// conditions, `WHERE` of `UPDATE`/`DELETE`, `MERGE` match conditions).
    pub conditions: Vec<Source>,
    /// The writes the values flow through, in script order.
    pub hops: Vec<Hop>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableLineage {
    pub table: String,
    /// `table`, `temp_table`, `external_table`, `snapshot_table`, `view`.
    pub kind: String,
    /// `exists`: the table is there when the script ends; `maybe_dropped`: on some paths it
    /// is dropped; `dropped`: it is dropped on every path (its lineage is what it held when
    /// dropped, and tables built from it keep theirs).
    pub state: String,
    pub columns: Vec<ColumnLineage>,
}

/// The complete lineage of a script (or a sequence of scripts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageDocument {
    pub tables: Vec<TableLineage>,
    /// Every statement interpreted, with what it did.
    pub statements: Vec<StatementInfo>,
}

impl LineageDocument {
    pub fn table(&self, name: &str) -> Option<&TableLineage> {
        let n = name.to_lowercase();
        self.tables.iter().find(|t| t.table == n)
    }

    pub fn column(&self, table: &str, column: &str) -> Option<&ColumnLineage> {
        self.table(table)?
            .columns
            .iter()
            .find(|c| c.column.eq_ignore_ascii_case(column))
    }

    /// A form independent of statement positions, job names and source names: for comparing
    /// what different surfaces (or rewritten scripts) give. Temporary tables are left out:
    /// they belong to one session.
    pub fn canonical(&self) -> CanonicalLineage {
        let mut out = BTreeMap::new();
        for t in &self.tables {
            if t.kind == "temp_table" || t.state == "dropped" {
                continue;
            }
            for c in &t.columns {
                let src = c
                    .sources
                    .iter()
                    .map(|s| (s.origin.to_string(), labels(&s.paths)))
                    .collect();
                let cond = c.conditions.iter().map(|s| s.origin.to_string()).collect();
                out.insert(
                    format!("{}.{}", t.table, c.column.to_lowercase()),
                    CanonicalColumn {
                        sources: src,
                        conditions: cond,
                    },
                );
            }
        }
        CanonicalLineage { columns: out }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

fn labels(paths: &[Vec<PathStep>]) -> BTreeSet<Vec<String>> {
    paths
        .iter()
        .map(|p| {
            let mut l: Vec<String> = p
                .iter()
                .filter(|s| s.kind != "call" && s.kind != "execute_immediate")
                .map(PathStep::label)
                .collect();
            l.sort();
            l.dedup();
            l
        })
        .collect()
}

/// See [`LineageDocument::canonical`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalLineage {
    pub columns: BTreeMap<String, CanonicalColumn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalColumn {
    pub sources: BTreeMap<String, BTreeSet<Vec<String>>>,
    pub conditions: BTreeSet<String>,
}

impl Interp {
    pub(crate) fn document(&self, fin: &State) -> R<LineageDocument> {
        let mut tables = Vec::new();
        let mut keys: BTreeSet<String> = self.touched.clone();
        keys.extend(self.dropped.keys().cloned());
        for key in keys {
            let slot = match fin.slots.get(&key) {
                Some(s) => s.clone(),
                None => self.external_slot(&key)?,
            };
            if slot.exists() {
                let state = if slot.absent {
                    "maybe_dropped"
                } else {
                    "exists"
                };
                if let Some(t) = &slot.table {
                    tables.push(TableLineage {
                        table: key.clone(),
                        kind: kind_name(t),
                        state: state.to_string(),
                        columns: self.table_columns(&key, t),
                    });
                }
                if !slot.views.is_empty() {
                    let rel = self.read_slot(
                        &key,
                        &crate::state::Slot {
                            table: None,
                            views: slot.views.clone(),
                            absent: false,
                        },
                        false,
                        fin,
                    )?;
                    let names = rel.schema.names();
                    let vis: Vec<usize> = rel.schema.visible().map(|(k, _)| k).collect();
                    let mut columns = Vec::new();
                    for (n, &k) in names.iter().zip(&vis) {
                        let mut v = Val::default();
                        for r in &rel.rows {
                            let mut x = r.vals[k].clone();
                            x.add_i(&r.rows.i);
                            v.absorb_lineage(&x);
                        }
                        columns.push(self.column_lineage(n, &v));
                    }
                    if slot.table.is_none() {
                        tables.push(TableLineage {
                            table: key.clone(),
                            kind: "view".to_string(),
                            state: state.to_string(),
                            columns,
                        });
                    }
                }
            } else if let Some(t) = self.dropped.get(&key) {
                tables.push(TableLineage {
                    table: key.clone(),
                    kind: kind_name(t),
                    state: "dropped".to_string(),
                    columns: self.table_columns(&key, t),
                });
            }
        }
        Ok(LineageDocument {
            tables,
            statements: self.statements.clone(),
        })
    }

    fn table_columns(&self, key: &str, t: &TableObj) -> Vec<ColumnLineage> {
        let names: Vec<String> = match &t.columns {
            Some(c) => c.iter().map(|m| m.name.clone()).collect(),
            None => {
                // a table whose columns no record lists: the columns the script wrote; every
                // other column is the table's own
                let mut n: Vec<String> = Vec::new();
                for g in &t.groups {
                    for k in g.cols.keys() {
                        if !n.contains(k) {
                            n.push(k.clone());
                        }
                    }
                }
                n
            }
        };
        let _ = key;
        names
            .iter()
            .map(|n| {
                let mut v = Val::default();
                for g in &t.groups {
                    if let Some(mut x) = g.col(n) {
                        x.add_i(&g.rows.i);
                        v.absorb_lineage(&x);
                    }
                }
                self.column_lineage(n, &v)
            })
            .collect()
    }

    pub(crate) fn column_lineage(&self, name: &str, v: &Val) -> ColumnLineage {
        let writes = self.writes.borrow();
        let mut sources: BTreeMap<Origin, BTreeSet<Vec<PathStep>>> = BTreeMap::new();
        let mut conditions: BTreeMap<Origin, BTreeSet<Vec<PathStep>>> = BTreeMap::new();
        let mut hops: BTreeSet<usize> = BTreeSet::new();
        type Item = (Node, bool, Vec<PathStep>);
        let mut seen: HashSet<Item> = HashSet::new();
        let mut queue: VecDeque<Item> = VecDeque::new();
        for n in &v.d {
            queue.push_back((n.clone(), true, Vec::new()));
        }
        for n in &v.i {
            queue.push_back((n.clone(), false, Vec::new()));
        }
        while let Some(item) = queue.pop_front() {
            if !seen.insert(item.clone()) {
                continue;
            }
            let (node, direct, path) = item;
            match node {
                Node::Origin(o) => {
                    let target = if direct {
                        &mut sources
                    } else {
                        &mut conditions
                    };
                    target.entry(o).or_default().insert(path);
                }
                Node::Write { id, path: fpath } => {
                    let w = &writes[id];
                    if direct {
                        hops.insert(id);
                    }
                    let mut p = path.clone();
                    for s in &w.path {
                        if !p.contains(s) {
                            p.push(s.clone());
                        }
                    }
                    p.sort();
                    let mut val = w.val.clone();
                    for f in &fpath {
                        val = val.field(f);
                    }
                    for n in &val.d {
                        queue.push_back((n.clone(), direct, p.clone()));
                    }
                    for n in &val.i {
                        queue.push_back((n.clone(), false, p.clone()));
                    }
                }
            }
        }
        let to_list = |m: BTreeMap<Origin, BTreeSet<Vec<PathStep>>>| -> Vec<Source> {
            m.into_iter()
                .map(|(origin, paths)| Source {
                    origin,
                    paths: paths.into_iter().collect(),
                })
                .collect()
        };
        let mut hop_list: Vec<Hop> = hops
            .into_iter()
            .map(|id| {
                let w = &writes[id];
                Hop {
                    table: w.table.clone(),
                    column: w.column.to_lowercase(),
                    statement: w.statement.clone(),
                    part: w.part.clone(),
                    path: w.path.clone(),
                }
            })
            .collect();
        hop_list.dedup();
        ColumnLineage {
            column: name.to_string(),
            sources: to_list(sources),
            conditions: to_list(conditions),
            hops: hop_list,
        }
    }
}

fn kind_name(t: &TableObj) -> String {
    match t.kind {
        TableKind::Table => "table",
        TableKind::Temp => "temp_table",
        TableKind::External => "external_table",
        TableKind::Snapshot => "snapshot_table",
    }
    .to_string()
}
