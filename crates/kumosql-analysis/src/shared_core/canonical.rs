//! Existing canonical tables as the base: which models are one, whether their grain serves a
//! consumer, and what they lack for it. All of it reads lineage, so none of it writes a rewrite.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::sqlutil::{has_window, node_count, visit_columns};
use kumosql_pipeline::ModelKind;
use kumosql_sql::ast::Expr;

use super::plan::{grain_node, is_own_id, row_level_parts, Base, Facts};
use super::trace::{
    below_aggregate, column_of, joins_behind, keys_of, nodes_of, origin_text, source_table,
    traceable, unresolved, Key, Rel,
};
use super::{ColumnToAdd, Engine, JoinShape, Serving, MAX_BASES};
use crate::stand_in_discovery::{last_part, singular, tokens};

/// Words of a dataset or table name that mark a table meant to be shared.
const CANONICAL_WORDS: [&str; 10] = [
    "core",
    "base",
    "dim",
    "dims",
    "fact",
    "facts",
    "fct",
    "int",
    "intermediate",
    "enriched",
];
/// Words that mark a table made to be looked at.
const REPORT_WORDS: [&str; 7] = [
    "rpt",
    "report",
    "reports",
    "reporting",
    "dashboard",
    "adhoc",
    "export",
];
const MAX_LACKING: usize = 200;

/// Columns the joins make equal, as `table.column`.
#[derive(Debug, Default)]
pub(super) struct Equal(BTreeMap<String, String>);

impl Equal {
    /// From join conditions such as `a.x = b.y AND a.z = b.z`.
    pub fn of<'j>(joins: impl IntoIterator<Item = &'j str>) -> Equal {
        let mut out = Equal::default();
        for join in joins {
            for part in join.split(" AND ") {
                if let Some((a, b)) = part.split_once(" = ") {
                    out.join(a, b);
                }
            }
        }
        out
    }

    pub fn root(&self, at: &str) -> String {
        let mut at = at;
        while let Some(next) = self.0.get(at) {
            at = next;
        }
        at.to_string()
    }

    /// Every column equal to `at`, itself included.
    fn class(&self, at: &str) -> BTreeSet<String> {
        let root = self.root(at);
        let mut out: BTreeSet<String> = self
            .0
            .keys()
            .filter(|k| self.root(k) == root)
            .cloned()
            .collect();
        out.insert(root);
        out
    }

    fn join(&mut self, a: &str, b: &str) {
        let is_column = |t: &str| !t.contains(['(', ' ']);
        if !is_column(a) || !is_column(b) {
            return;
        }
        // a table read in two roles must not make its two columns one
        let table = |t: &str| t.rsplit_once('.').map(|x| x.0.to_string());
        let right = self.class(b);
        let two_roles = self
            .class(a)
            .iter()
            .any(|l| right.iter().any(|r| l != r && table(l) == table(r)));
        let (a, b) = (self.root(a), self.root(b));
        if a != b && !two_roles {
            let (keep, drop) = if a < b { (a, b) } else { (b, a) };
            self.0.insert(drop, keep);
        }
    }
}

fn keys_text(keys: &BTreeSet<Key>) -> String {
    let texts: Vec<&str> = keys.iter().map(|k| k.text.as_str()).collect();
    texts.join(", ")
}

/// Why a base cannot serve a consumer at a finer grain.
pub(super) fn coarser(table: &str, keys: &BTreeSet<Key>) -> String {
    if keys.is_empty() {
        format!("{table} holds a single row")
    } else {
        format!(
            "{table} keeps one row per {}, coarser than this model needs",
            keys_text(keys)
        )
    }
}

/// Why no rewrite is written over a base that groups or deduplicates.
pub(super) fn reshaped(base: &Base) -> String {
    let what = if base.group.is_some() {
        "groups its rows"
    } else {
        "keeps one row per key (QUALIFY)"
    };
    match &base.grain {
        Some(keys) if !keys.is_empty() => {
            format!("{} {what}: one per {}", base.table, keys_text(keys))
        }
        _ => format!("{} {what}", base.table),
    }
}

/// The names of a model's dataset and table, in words.
fn name_words(key: &str) -> Vec<String> {
    key.rsplit('.').take(2).flat_map(tokens).collect()
}

fn named_canonical(key: &str) -> bool {
    name_words(key)
        .iter()
        .any(|w| CANONICAL_WORDS.contains(&w.as_str()))
}

impl Engine<'_> {
    fn read_by_a_model(&self, i: usize) -> bool {
        let readers = self.readers.get_or_init(|| {
            let built = |key: &str| {
                self.pipeline.models.get(key).is_some_and(|m| {
                    matches!(
                        m.kind,
                        ModelKind::Table
                            | ModelKind::View
                            | ModelKind::Incremental
                            | ModelKind::MaterializedView
                            | ModelKind::Sql
                    )
                })
            };
            let upstream = self.pipeline.upstream().iter();
            upstream
                .filter(|(key, _)| built(key))
                .flat_map(|(key, parents)| parents.iter().filter(move |p| *p != key).cloned())
                .collect()
        });
        readers.contains(&self.models[i].key)
    }

    /// A model that only repeats the core to be looked at: nothing reads it, or it says it is a
    /// report, and its name does not say it is shared.
    pub(super) fn ad_hoc(&self, i: usize) -> bool {
        let key = &self.models[i].key;
        let report = name_words(key)
            .iter()
            .any(|w| REPORT_WORDS.contains(&w.as_str()));
        !named_canonical(key) && (report || !self.read_by_a_model(i))
    }

    /// Per source table, the output column of an existing base that carries its key, with the
    /// column of the table it holds: `(output column, source column)`.
    pub(super) fn carried_keys(&self, base: &Base) -> BTreeMap<String, (String, String)> {
        let behind = joins_behind(&base.nodes);
        let equal = Equal::of(behind.iter().map(|j| j.1.as_str()));
        let mut out = BTreeMap::new();
        for ((name, _), origins) in base.columns.iter().zip(&base.origins) {
            let Some(origins) = origins.as_ref().filter(|o| o.len() == 1) else {
                continue;
            };
            for member in origins.iter().flat_map(|o| equal.class(&o.text)) {
                let Some((table, column)) = member.rsplit_once('.') else {
                    continue;
                };
                let declared = self.pipeline.source_unique_keys.get(table);
                let unique = declared.is_some_and(|sets| {
                    sets.iter()
                        .any(|s| matches!(s.as_slice(), [c] if c.eq_ignore_ascii_case(column)))
                });
                if unique || column == "id" || is_own_id(table, column) {
                    out.entry(table.to_string())
                        .or_insert_with(|| (name.clone(), column.to_string()));
                }
            }
        }
        out
    }

    /// How the tables behind the columns to add can be joined to the base.
    pub(super) fn join_hints(&self, serving: &Serving) -> Vec<String> {
        let carried = self.carried_keys(&serving.base);
        let needed: BTreeSet<&str> = serving
            .lacking
            .iter()
            .filter_map(|c| Some(c.expression.rsplit_once('.')?.0))
            .collect();
        needed
            .into_iter()
            .filter_map(|table| {
                let (output, column) = carried.get(table)?;
                Some(format!(
                    "{table} can be joined on its {column}, which {} holds as {output}",
                    serving.base.table
                ))
            })
            .collect()
    }

    /// Whether rows identified by `keys` include one per row of `table`.
    pub(super) fn identifies(&self, keys: &BTreeSet<Key>, table: &str, equal: &Equal) -> bool {
        let held: BTreeSet<String> = keys.iter().map(|k| equal.root(&k.text)).collect();
        let is_held = |column: &str| held.contains(&equal.root(&format!("{table}.{column}")));
        let declared = self.pipeline.source_unique_keys.get(table);
        if declared.is_some_and(|sets| {
            sets.iter()
                .any(|set| !set.is_empty() && set.iter().all(|c| is_held(&c.to_lowercase())))
        }) {
            return true;
        }
        keys.iter().any(|key| {
            equal.class(&key.text).iter().any(|member| {
                member
                    .rsplit_once('.')
                    .is_some_and(|(t, c)| t == table && (c == "id" || is_own_id(table, c)))
            })
        })
    }

    /// Whether a base with one row per `keys` is as fine as what `rel` needs: its group keys, or
    /// a row of its tables when it does not group.
    pub(super) fn serves(
        &self,
        keys: &BTreeSet<Key>,
        rel: &Rel,
        equal: &Equal,
        facts: &Facts<'_>,
    ) -> bool {
        let node = rel.nodes.get(grain_node(&rel.nodes, facts));
        let needed = match &rel.group {
            Some(group) => Some(keys_of(group, &rel.nodes)),
            None => node.and_then(|n| n.lineage.as_ref()?.grain.clone()),
        };
        let Some(needed) = needed else {
            let table = node.and_then(source_table);
            return table.is_some_and(|t| self.identifies(keys, &t, equal));
        };
        let held: BTreeSet<String> = keys.iter().map(|k| equal.root(&k.text)).collect();
        needed.iter().all(|key| {
            held.contains(&equal.root(&key.text))
                || (!key.columns.is_empty()
                    && key.columns.iter().all(|(table, column)| {
                        held.contains(&equal.root(&format!("{table}.{column}")))
                            || self.identifies(keys, table, equal)
                    }))
        })
    }

    /// The canonical table among the `candidates`: unfiltered, read by other models or named as
    /// shared, at a grain that serves some consumer without a cycle.
    pub(super) fn canonical_base(
        &self,
        candidates: &[(f64, usize)],
        shapes: &[JoinShape],
        members: &[usize],
        facts: &Facts<'_>,
    ) -> Option<Serving> {
        let unfiltered = |i: usize| {
            let rel = &self.models[i].rel;
            rel.filters.is_empty()
                && rel.having.is_empty()
                && rel.nodes.first().is_none_or(|n| n.filters.is_empty())
        };
        let mut found: Vec<(f64, bool, bool, usize)> = candidates
            .iter()
            .filter(|&&(_, i)| self.can_be_base(i) && unfiltered(i) && !self.ad_hoc(i))
            .map(|&(held, i)| {
                let named = named_canonical(&self.models[i].key);
                (held, self.read_by_a_model(i), named, i)
            })
            .collect();
        found.sort_by(|a, b| {
            (b.0.total_cmp(&a.0))
                .then_with(|| (b.1, b.2).cmp(&(a.1, a.2)))
                .then_with(|| a.3.cmp(&b.3))
        });
        found.truncate(MAX_BASES);
        let mut best: Option<([i64; 5], Serving)> = None;
        for (held, read, named, i) in found {
            let Some(base) = self.existing_base(i, facts) else {
                continue;
            };
            let serving = self.serve(base, Some(i), shapes, members, facts);
            let served = serving.fits.len() - serving.coarse.len();
            if served == 0 {
                continue;
            }
            let rank = [
                (held * 1000.0) as i64,
                served as i64,
                i64::from(read),
                i64::from(named),
                (serving.value * 1000.0) as i64,
            ];
            if best.as_ref().is_none_or(|(r, _)| rank > *r) {
                best = Some((rank, serving));
            }
        }
        best.map(|(_, serving)| serving)
    }

    /// The columns and expressions the consumers of an existing base need that it has no equal
    /// column for, comparing what each comes from.
    pub(super) fn lacking(&self, serving: &Serving) -> Vec<ColumnToAdd> {
        let Some(at) = serving.model else {
            return Vec::new();
        };
        let base = &self.models[at].rel;
        let carried = &serving.base.origins;
        let behind = joins_behind(&base.nodes);
        let equal = Equal::of(behind.iter().map(|j| j.1.as_str()));
        let mut held: BTreeSet<String> = BTreeSet::new();
        for ((_, e), origins) in base.columns.iter().zip(carried) {
            if !has_window(e) && !unresolved(e) {
                held.insert(equal.root(&origin_text(e, &base.nodes)));
            }
            // a union column whose branches disagree equals none of them
            if let Some(origins) = origins.as_ref().filter(|o| o.len() == 1) {
                held.extend(origins.iter().map(|o| equal.root(&o.text)));
            }
        }
        // a star over columns that are not known may hold any of them
        let open: BTreeSet<String> = base
            .open
            .iter()
            .filter(|o| !o.known)
            .filter_map(|o| source_table(&base.nodes[o.node]))
            .collect();

        struct Need {
            text: String,
            names: BTreeMap<String, usize>,
            table: Option<String>,
            size: usize,
            who: BTreeSet<usize>,
        }
        let mut needs: BTreeMap<String, Need> = BTreeMap::new();
        let readers = serving.fits.keys().filter(|i| !serving.coarse.contains(i));
        for &i in readers {
            let rel = &self.models[i].rel;
            let mut add = |name: Option<&str>, e: &Expr| {
                if unresolved(e) || nodes_of(e).is_empty() || !traceable(e, &rel.nodes) {
                    return;
                }
                let text = origin_text(e, &rel.nodes);
                let key = equal.root(&text);
                let column = column_of(e).and_then(|_| {
                    let (table, column) = text.rsplit_once('.')?;
                    Some((table.to_string(), column.to_string()))
                });
                if held.contains(&key) || column.as_ref().is_some_and(|(t, _)| open.contains(t)) {
                    return;
                }
                let need = needs.entry(key).or_insert_with(|| Need {
                    text,
                    names: BTreeMap::new(),
                    table: column.as_ref().map(|(table, _)| table.clone()),
                    size: node_count(e),
                    who: BTreeSet::new(),
                });
                let name = column.map(|(_, c)| c).or_else(|| name.map(str::to_string));
                if let Some(name) = name {
                    *need.names.entry(name).or_default() += 1;
                }
                need.who.insert(i);
            };
            let columns = rel.columns.iter().map(|(n, e)| (Some(n.as_str()), e));
            let filters = rel.filters.iter().chain(rel.group.iter().flatten());
            for (name, e) in columns.chain(filters.map(|e| (None, e))) {
                if !unresolved(e) && held.contains(&equal.root(&origin_text(e, &rel.nodes))) {
                    continue;
                }
                let body = below_aggregate(e);
                if column_of(body).is_some() {
                    add(name, body);
                    continue;
                }
                let parts = row_level_parts(e);
                if parts.is_empty() {
                    visit_columns(e, &mut |c| add(None, c));
                }
                for part in parts {
                    add(name.filter(|_| part.whole), part.expr);
                }
            }
        }

        let mut needs: Vec<Need> = needs.into_values().collect();
        needs.sort_by(|a, b| {
            (b.who.len().cmp(&a.who.len()))
                .then_with(|| a.size.cmp(&b.size))
                .then_with(|| a.text.cmp(&b.text))
        });
        needs.truncate(MAX_LACKING);
        let mut taken: BTreeSet<String> = base.columns.iter().map(|(n, _)| n.clone()).collect();
        needs
            .into_iter()
            .map(|need| {
                let mut stem = need
                    .names
                    .iter()
                    .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                    .map(|(n, _)| n.clone())
                    .unwrap_or_else(|| "derived".into());
                if let Some(table) = need.table.filter(|_| taken.contains(&stem)) {
                    stem = format!("{}_{stem}", singular(&last_part(&table).to_lowercase()));
                }
                let mut name = stem.clone();
                let mut n = 2;
                while !taken.insert(name.clone()) {
                    name = format!("{stem}_{n}");
                    n += 1;
                }
                ColumnToAdd {
                    name,
                    expression: need.text,
                    needed_by: need
                        .who
                        .iter()
                        .map(|&i| self.models[i].key.clone())
                        .collect(),
                }
            })
            .collect()
    }
}
