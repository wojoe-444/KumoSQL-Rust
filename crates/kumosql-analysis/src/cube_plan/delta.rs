//! The plan as a delta over existing cubes: reuse, extend, new.
//!
//! Every output is sorted into exactly one of three groups:
//!
//! * **reuse**: an existing cube answers the output. The proof is the roll-up proof of
//!   [`check_rollup`](super::check_rollup): the same rules as any other roll-up, and the SQL that
//!   computes the output from the cube. The cheapest cube that proves wins, ties by id.
//! * **extend**: no existing cube answers it, but one would if it gained measures or grain
//!   columns. The extension is the smallest the search finds (grain columns first, then
//!   measures), and the proof is the roll-up proof from the extended cube: the cube as the
//!   report's `extended` spec defines it. The impact on the cube's current readers is stated:
//!   a new measure is additive, a new grain column changes the cube's row count.
//! * **new**: neither. The reasons per existing cube on the output's fact table say which rule
//!   failed, and the output is planned like any other (shared cubes or its base tables).
//!
//! Nothing is claimed that is not proved: an extension is a hypothetical cube, `derive` runs on
//! it exactly as on a materialized one, and an output the proof refuses is never reuse or extend.
//! A cube is never extended when it keeps only rows an output does not (a stricter filter),
//! since adding columns cannot widen it, or when a join the output needs could drop or repeat
//! the cube's rows.

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::*;
use crate::cube_existing::{ExistingCube, UnreadCube};

/// The plan as a delta over the existing cubes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CubeDelta {
    /// The existing cubes read: from the request's `existing` and from the project.
    pub existing_cubes: Vec<ExistingCube>,
    /// Outputs an existing cube answers, in request order.
    pub reuse: Vec<Reuse>,
    /// Existing cubes that should gain measures or grain columns, by cube id.
    pub extend: Vec<Extend>,
    /// Outputs no existing cube answers or could answer, in request order.
    pub new: Vec<NewOutput>,
    /// Selected models that could not be read as cubes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<UnreadCube>,
}

/// An output that moves to an existing cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reuse {
    pub output: String,
    pub cube: String,
    /// The roll-up proof: the joined-back dimensions and the SQL.
    pub proof: RollupProof,
    pub estimated_rows: f64,
    /// Cost of computing the output from the cube.
    pub cost: f64,
    /// Cost of computing it from the base tables.
    pub naive_cost: f64,
}

/// What an extension adds to a cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Additions {
    /// New grain columns, `TABLE.COLUMN`. They change the cube's row count.
    pub grain_columns: Vec<String>,
    /// Dimensions joined into the cube to supply those columns (row-preserving joins only).
    pub joins: Vec<JoinSpec>,
    /// New measures, additive.
    pub measures: Vec<Measure>,
}

/// An output served by an extended cube, with the proof from the extended cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtendProof {
    pub output: String,
    pub proof: RollupProof,
}

/// A current reader of a cube and what an extension does to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReaderImpact {
    pub model: String,
    /// `row_count_changes` when the cube gains a grain column: a reader that aggregates, counts
    /// or joins on the cube sees different rows unless it re-aggregates to the old grain.
    /// `additive` when it only gains a measure column: existing columns and rows are unchanged
    /// (a reader that selects `*` gains a column).
    pub effect: &'static str,
}

/// How an extension affects the cube's current readers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtendImpact {
    /// `additive` or `row_count_changes`.
    pub kind: &'static str,
    pub rows_before: f64,
    pub rows_after: f64,
    /// The cube's current readers, sorted; none are known for a cube a request declares.
    pub readers: Vec<ReaderImpact>,
}

/// An existing cube that should gain measures or grain columns.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Extend {
    pub cube: String,
    pub table: String,
    pub adds: Additions,
    /// The outputs the extended cube answers, with their proofs.
    pub serves: Vec<ExtendProof>,
    pub impact: ExtendImpact,
    /// The cube as it would be: its current definition plus the additions.
    pub extended: CubeSpec,
    /// A build SQL sketch of the extended cube from the base tables (the model's own SQL is
    /// not rewritten).
    pub extended_sql: String,
    /// Cost-model cost of rebuilding the extended cube; not part of `planned_cost`.
    pub rebuild_cost: f64,
}

/// Why one existing cube neither answers an output nor could.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Considered {
    pub cube: String,
    /// The rule the roll-up proof failed on.
    pub reuse: String,
    /// Why no extension makes the cube answer it.
    pub extend: String,
}

/// An output no existing cube answers or could answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewOutput {
    pub output: String,
    /// `base` or the id of the shared cube the plan computes it from.
    pub source: String,
    /// The existing cubes on the output's fact table, each with its reasons. Empty when none
    /// reads that fact table.
    pub considered: Vec<Considered>,
}

/// The delta before the plan names the outputs' sources.
#[derive(Debug, Clone)]
pub(super) struct DeltaDraft {
    existing_cubes: Vec<ExistingCube>,
    reuse: Vec<Reuse>,
    extend: Vec<Extend>,
    new: Vec<NewOutput>,
    unread: Vec<UnreadCube>,
}

impl DeltaDraft {
    pub(super) fn finish(mut self, sources: &BTreeMap<String, String>) -> CubeDelta {
        for n in &mut self.new {
            n.source = sources
                .get(&n.output)
                .cloned()
                .unwrap_or_else(|| "base".to_string());
        }
        CubeDelta {
            existing_cubes: self.existing_cubes,
            reuse: self.reuse,
            extend: self.extend,
            new: self.new,
            unread: self.unread,
        }
    }
}

/// An extension of one cube for one output.
struct Extension {
    node: Node,
    grain: BTreeSet<String>,
    joins: BTreeSet<String>,
    measures: Vec<String>,
}

impl Extension {
    fn size(&self) -> (usize, usize, usize) {
        (self.grain.len(), self.joins.len(), self.measures.len())
    }
}

fn components(def: &Def) -> Vec<Def> {
    let with = |agg| Def {
        agg,
        column: def.column.clone(),
        filters: def.filters.clone(),
    };
    match def.agg {
        Agg::Sum | Agg::Min | Agg::Max | Agg::Count => vec![def.clone()],
        Agg::Avg => vec![with(Agg::Sum), with(Agg::Count)],
        Agg::CountDistinct => Vec::new(),
    }
}

impl Planner {
    /// Sort the outputs into reuse, extend and new. `outputs` are the output nodes in request
    /// order and `existing` the existing cubes' nodes, aligned with `cubes`.
    pub(super) fn plan_delta(
        &mut self,
        outputs: &[usize],
        existing: &[usize],
        cubes: Vec<ExistingCube>,
        unread: Vec<UnreadCube>,
    ) {
        let mut by_id: Vec<usize> = (0..existing.len()).collect();
        by_id.sort_by(|&a, &b| self.nodes[existing[a]].id.cmp(&self.nodes[existing[b]].id));
        let ordered: Vec<usize> = by_id.iter().map(|&i| existing[i]).collect();
        let mut reuse = Vec::new();
        let mut remaining = Vec::new();
        for &t in outputs {
            let mut best: Option<(f64, usize, Derivation)> = None;
            for &s in &ordered {
                if let Ok(d) = self.derive(t, s) {
                    let cost = self.derive_cost(s, &d.late);
                    if best.as_ref().is_none_or(|(c, _, _)| cost < *c) {
                        best = Some((cost, s, d));
                    }
                }
            }
            match best {
                Some((cost, s, d)) => reuse.push(Reuse {
                    output: self.nodes[t].id.clone(),
                    cube: self.nodes[s].id.clone(),
                    proof: RollupProof {
                        sql: self.derived_sql(t, s, &d),
                        late_joins: d.late.into_iter().collect(),
                    },
                    estimated_rows: self.nodes[s].rows,
                    cost,
                    naive_cost: self.nodes[t].unshortcutted_base,
                }),
                None => remaining.push(t),
            }
        }
        // The cheapest extension of any cube, per output.
        let mut chosen: BTreeMap<usize, Vec<(usize, Extension)>> = BTreeMap::new();
        let mut extend_refusal: BTreeMap<(usize, usize), String> = BTreeMap::new();
        for &t in &remaining {
            let mut best: Option<(usize, Extension)> = None;
            for &s in &ordered {
                match self.extension(t, s) {
                    Ok(ext) => {
                        if best.as_ref().is_none_or(|(_, b)| ext.size() < b.size()) {
                            best = Some((s, ext));
                        }
                    }
                    Err(reason) => {
                        extend_refusal.insert((t, s), reason);
                    }
                }
            }
            if let Some((s, ext)) = best {
                chosen.entry(s).or_default().push((t, ext));
            }
        }
        // One extended cube per extended existing cube: the union of what its outputs need.
        let mut extend = Vec::new();
        for &s in &ordered {
            let Some(members) = chosen.remove(&s) else {
                continue;
            };
            let mut node = self.nodes[s].clone();
            node.hypothetical = true;
            let base = self.nodes[s].clone();
            let mut grain = BTreeSet::new();
            let mut joins = BTreeSet::new();
            for (_, ext) in &members {
                grain.extend(ext.grain.iter().cloned());
                joins.extend(ext.joins.iter().cloned());
                for (name, def) in ext
                    .node
                    .measures
                    .iter()
                    .filter(|(n, _)| ext.measures.contains(n))
                {
                    if !node.measures.iter().any(|(_, d)| d == def) {
                        let unique = unique_name(&node, name);
                        node.measures.push((unique.clone(), def.clone()));
                        node.added.insert(unique);
                    }
                }
                for dim in &ext.joins {
                    if let Some(j) = ext.node.joins.get(dim) {
                        node.joins.insert(dim.clone(), j.clone());
                    }
                }
            }
            for col in &grain {
                node.grain.insert(col.clone());
                node.added.insert(cube_col(col));
            }
            let rows_before = base.rows;
            node.rows = if grain.is_empty() {
                rows_before
            } else {
                self.estimate_rows(&node).max(rows_before)
            };
            let ni = self.nodes.len();
            self.nodes.push(node);
            // Every member must still be answered by the union; one that is not is new.
            let mut serves = Vec::new();
            for (t, _) in &members {
                match self.derive(*t, ni) {
                    Ok(d) => serves.push(ExtendProof {
                        output: self.nodes[*t].id.clone(),
                        proof: RollupProof {
                            sql: self.derived_sql(*t, ni, &d),
                            late_joins: d.late.into_iter().collect(),
                        },
                    }),
                    Err(reason) => {
                        extend_refusal.insert((*t, s), reason);
                    }
                }
            }
            if serves.is_empty() {
                self.nodes.pop();
                continue;
            }
            let node = self.nodes[ni].clone();
            let meta = cubes
                .iter()
                .find(|c| c.spec.id == base.id)
                .cloned()
                .unwrap_or_else(|| ExistingCube::declared(&self.spec_of(s)));
            let kind = if grain.is_empty() {
                "additive"
            } else {
                "row_count_changes"
            };
            let adds_measures: Vec<Measure> = node
                .measures
                .iter()
                .filter(|(n, _)| node.added.contains(n))
                .map(|(name, def)| Measure {
                    name: name.clone(),
                    agg: def.agg,
                    column: def.column.clone(),
                    filters: def
                        .filters
                        .iter()
                        .map(|k| self.filters[k].clone())
                        .collect(),
                })
                .collect();
            let mut extended = self.spec_of(ni);
            extended.id = base.id.clone();
            extended.table = Some(base.table.clone());
            extended.columns = base.columns.clone();
            extended.rows = Some(node.rows);
            extend.push(Extend {
                cube: base.id.clone(),
                table: base.table.clone(),
                adds: Additions {
                    grain_columns: grain.iter().cloned().collect(),
                    joins: joins
                        .iter()
                        .filter_map(|d| node.joins.get(d).cloned())
                        .collect(),
                    measures: adds_measures,
                },
                serves,
                impact: ExtendImpact {
                    kind,
                    rows_before,
                    rows_after: node.rows,
                    readers: meta
                        .readers
                        .iter()
                        .map(|model| ReaderImpact {
                            model: model.clone(),
                            effect: kind,
                        })
                        .collect(),
                },
                extended,
                extended_sql: self.base_sql(ni),
                rebuild_cost: self.base_cost(ni)
                    + self.nodes[ni].rows * self.cost.write_row
                    + self.cost.materialize_fixed,
            });
        }
        let served: BTreeSet<&str> = extend
            .iter()
            .flat_map(|e| e.serves.iter().map(|p| p.output.as_str()))
            .collect();
        let reused: BTreeSet<&str> = reuse.iter().map(|r| r.output.as_str()).collect();
        let mut new = Vec::new();
        for &t in outputs {
            let id = &self.nodes[t].id;
            if served.contains(id.as_str()) || reused.contains(id.as_str()) {
                continue;
            }
            let mut considered = Vec::new();
            for &s in &ordered {
                if self.nodes[s].fact != self.nodes[t].fact {
                    continue;
                }
                let reuse_reason = self.derive(t, s).err().unwrap_or_default();
                considered.push(Considered {
                    cube: self.nodes[s].id.clone(),
                    reuse: reuse_reason,
                    extend: extend_refusal
                        .get(&(t, s))
                        .cloned()
                        .unwrap_or_else(|| "a cheaper extension of another cube was chosen".into()),
                });
            }
            new.push(NewOutput {
                output: id.clone(),
                source: String::new(),
                considered,
            });
        }
        extend.sort_by(|a, b| a.cube.cmp(&b.cube));
        self.delta = Some(DeltaDraft {
            existing_cubes: cubes,
            reuse,
            extend,
            new,
            unread,
        });
    }

    /// The smallest extension of the existing cube `s` that makes it answer the output `t`.
    fn extension(&mut self, t: usize, s: usize) -> Result<Extension, String> {
        let target = self.nodes[t].clone();
        let source = self.nodes[s].clone();
        if target.fact != source.fact {
            return Err(format!(
                "reads fact table {} while the cube reads {}",
                target.fact, source.fact
            ));
        }
        for key in &source.filters {
            if !target.filters.contains(key) {
                return Err(format!(
                    "the cube keeps only rows passing a filter on {} that the output does not apply, and adding columns cannot widen it",
                    self.filters[key].column
                ));
            }
        }
        for (dim, join) in &source.joins {
            if target.joins.get(dim) != Some(join) && !preserving(join, &self.tables) {
                return Err(format!(
                    "the cube joins {dim} in a way that can drop or repeat fact rows, and the output does not join it the same way"
                ));
            }
        }
        let mut ext = source.clone();
        ext.hypothetical = true;
        let mut need: BTreeSet<String> = target.grain.clone();
        for key in target.filters.difference(&source.filters) {
            need.insert(self.filters[key].column.clone());
        }
        for (_, def) in &target.measures {
            for key in &def.filters {
                need.insert(self.filters[key].column.clone());
            }
            if matches!(def.agg, Agg::CountDistinct | Agg::Min | Agg::Max) {
                if let Some(c) = &def.column {
                    need.insert(c.clone());
                }
            }
        }
        let mut grain = BTreeSet::new();
        let mut joins = BTreeSet::new();
        for col in &need {
            if ext.grain.contains(col) {
                continue;
            }
            let table = split_col(col).map(|(t, _)| t).unwrap_or_default();
            if table != ext.fact && !ext.joins.contains_key(table) {
                match target.joins.get(table) {
                    Some(join) if preserving(join, &self.tables) => {
                        ext.joins.insert(table.to_string(), join.clone());
                        joins.insert(table.to_string());
                    }
                    Some(_) => {
                        return Err(format!(
                            "{col} needs a join of {table} that can drop or repeat the cube's rows"
                        ))
                    }
                    None => return Err(format!("{col} is not a column of the output's tables")),
                }
            }
            ext.grain.insert(col.clone());
            grain.insert(col.clone());
        }
        // The measures the output decomposes into.
        let mut measures: Vec<String> = Vec::new();
        for (_, def) in &target.measures {
            for comp in components(def) {
                if !ext.measures.iter().any(|(_, d)| *d == comp) {
                    let name = self.measure_name(&ext, &comp);
                    ext.measures.push((name.clone(), comp));
                    measures.push(name);
                }
            }
        }
        for col in grain.clone() {
            let mut trial = ext.clone();
            trial.grain.remove(&col);
            if self.proves(t, &trial) {
                ext = trial;
                grain.remove(&col);
            }
        }
        for dim in joins.clone() {
            if ext
                .grain
                .iter()
                .any(|c| split_col(c).is_some_and(|(t, _)| t == dim))
            {
                continue;
            }
            let mut trial = ext.clone();
            trial.joins.remove(&dim);
            if self.proves(t, &trial) {
                ext = trial;
                joins.remove(&dim);
            }
        }
        for name in measures.clone() {
            let mut trial = ext.clone();
            trial.measures.retain(|(n, _)| *n != name);
            if self.proves(t, &trial) {
                ext = trial;
                measures.retain(|n| *n != name);
            }
        }
        ext.added = grain
            .iter()
            .map(|c| cube_col(c))
            .chain(measures.iter().cloned())
            .collect();
        // the proof on the finished extension
        let ni = self.nodes.len();
        self.nodes.push(ext.clone());
        let proven = self.derive(t, ni).map(|_| ());
        self.nodes.pop();
        proven?;
        if grain.is_empty() && measures.is_empty() && joins.is_empty() {
            return Err("the cube already answers the output".into());
        }
        Ok(Extension {
            node: ext,
            grain,
            joins,
            measures,
        })
    }

    fn proves(&mut self, t: usize, hypothetical: &Node) -> bool {
        self.nodes.push(hypothetical.clone());
        let ok = self.derive(t, self.nodes.len() - 1).is_ok();
        self.nodes.pop();
        ok
    }

    /// A name for a measure an extension adds, like the planner names shared cubes' measures.
    fn measure_name(&self, node: &Node, def: &Def) -> String {
        let agg = def.agg.sql().to_lowercase();
        let mut name = match &def.column {
            Some(col) => format!("{agg}_{}", cube_col(col)),
            None => format!("{agg}_all"),
        };
        if !def.filters.is_empty() {
            let mut hasher = Sha256::new();
            for key in &def.filters {
                hasher.update(key.as_bytes());
                hasher.update([0]);
            }
            let digest = hasher.finalize();
            let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
            name.push_str(&format!("_f{hex}"));
        }
        unique_name(node, &name)
    }
}

/// `name`, made different from every measure and grain column of the node.
fn unique_name(node: &Node, name: &str) -> String {
    let taken = |n: &str| {
        node.measures.iter().any(|(m, _)| m.eq_ignore_ascii_case(n))
            || node
                .grain
                .iter()
                .any(|c| cube_col(c).eq_ignore_ascii_case(n))
            || node.columns.values().any(|p| p.eq_ignore_ascii_case(n))
    };
    let mut candidate = name.to_string();
    let mut k = 1;
    while taken(&candidate) {
        k += 1;
        candidate = format!("{name}_{k}");
    }
    candidate
}
