//! Relations: what a `FROM` clause or a query produces, as abstract rows.
//!
//! An [`ARow`] stands for the rows that come from one combination of row groups (one group of
//! each table joined). Its values say where each column comes from; `rows` says where the rows
//! themselves come from and which conditions decided they are there.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use crate::model::{Nodes, Val};

/// A column of a relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelCol {
    /// The output name (empty for an anonymous column).
    pub name: String,
    /// Lower-cased range variables that qualify it (`t` in `t.a`).
    pub quals: Vec<String>,
    /// A pseudo-column: resolvable by name, not part of `*`.
    pub hidden: bool,
}

impl RelCol {
    pub fn new(name: &str, quals: &[String]) -> RelCol {
        RelCol {
            name: name.to_string(),
            quals: quals.to_vec(),
            hidden: false,
        }
    }

    pub fn is(&self, name: &str) -> bool {
        !self.name.is_empty() && self.name.eq_ignore_ascii_case(name)
    }
}

/// A source whose columns are not listed: any name reads a field of `ARow::opens[k]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenSrc {
    pub quals: Vec<String>,
    /// What it is, for messages (`proj.ds.t`, `UNNEST(...)`).
    pub label: String,
    /// The table whose schema would settle names, when it is a table.
    pub table: Option<String>,
}

/// A range variable (`FROM t AS x`): the columns it names, or the value it is (value tables).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Range {
    pub name: String,
    pub cols: Vec<usize>,
    pub open: Option<usize>,
    /// The range variable is the value of this column (`UNNEST(arr) AS e`, value tables).
    pub value: Option<usize>,
}

/// The column part of a relation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Schema {
    pub cols: Vec<RelCol>,
    pub open: Vec<OpenSrc>,
    pub ranges: Vec<Range>,
    /// Columns joined with `USING`: (name, index of the coalesced column). Unqualified
    /// references to the name read that column instead of being ambiguous.
    pub using: Vec<(String, usize)>,
}

impl Schema {
    pub fn visible(&self) -> impl Iterator<Item = (usize, &RelCol)> {
        self.cols.iter().enumerate().filter(|(_, c)| !c.hidden)
    }

    pub fn names(&self) -> Vec<String> {
        self.cols
            .iter()
            .filter(|c| !c.hidden)
            .map(|c| c.name.clone())
            .collect()
    }

    pub fn range(&self, name: &str) -> Option<&Range> {
        self.ranges
            .iter()
            .rev()
            .find(|r| r.name.eq_ignore_ascii_case(name))
    }
}

/// Rows from one combination of row groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ARow {
    pub vals: Vec<Val>,
    pub opens: Vec<Val>,
    pub rows: Val,
    /// Identity of the combination, stable across re-evaluation (loops, fixpoints).
    pub sig: u64,
}

impl ARow {
    pub fn add_cond(&mut self, nodes: &Nodes) {
        self.rows.i.extend(nodes.iter().cloned());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Relation {
    pub schema: Rc<Schema>,
    pub rows: Vec<ARow>,
}

impl Relation {
    pub fn new(schema: Schema, rows: Vec<ARow>) -> Relation {
        Relation {
            schema: Rc::new(schema),
            rows,
        }
    }

    /// A relation with these named columns and no qualifiers.
    pub fn named(names: &[String], rows: Vec<ARow>) -> Relation {
        Relation::new(
            Schema {
                cols: names.iter().map(|n| RelCol::new(n, &[])).collect(),
                ..Schema::default()
            },
            rows,
        )
    }

    /// The same rows under range variable `alias` (or none), as a `FROM` item sees them.
    pub fn aliased(&self, alias: Option<&str>) -> Relation {
        let quals: Vec<String> = alias.map(|a| a.to_lowercase()).into_iter().collect();
        let mut schema = Schema {
            cols: self
                .schema
                .cols
                .iter()
                .map(|c| RelCol {
                    name: c.name.clone(),
                    quals: quals.clone(),
                    hidden: c.hidden,
                })
                .collect(),
            open: self
                .schema
                .open
                .iter()
                .map(|o| OpenSrc {
                    quals: quals.clone(),
                    label: o.label.clone(),
                    table: o.table.clone(),
                })
                .collect(),
            ranges: Vec::new(),
            using: Vec::new(),
        };
        if let Some(a) = alias {
            schema.ranges.push(Range {
                name: a.to_lowercase(),
                cols: (0..schema.cols.len()).collect(),
                open: if schema.open.is_empty() {
                    None
                } else {
                    Some(0)
                },
                value: None,
            });
        }
        Relation {
            schema: Rc::new(schema),
            rows: self.rows.clone(),
        }
    }

    /// Merge rows with the same signature (their values joined).
    pub fn dedupe(&mut self) {
        let mut out: Vec<ARow> = Vec::new();
        for r in self.rows.drain(..) {
            match out.iter_mut().find(|o| o.sig == r.sig) {
                Some(o) => {
                    for (a, b) in o.vals.iter_mut().zip(&r.vals) {
                        a.absorb(b);
                    }
                    for (a, b) in o.opens.iter_mut().zip(&r.opens) {
                        a.absorb(b);
                    }
                    o.rows.absorb(&r.rows);
                }
                None => out.push(r),
            }
        }
        self.rows = out;
    }
}

pub(crate) fn sig_of<T: Hash>(parts: T) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}
