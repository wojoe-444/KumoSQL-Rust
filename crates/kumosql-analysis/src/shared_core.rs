//! Shared-core discovery: groups of models that write the same joins and derived columns again,
//! and the one base each group could read instead.
//!
//! [`find_shared_cores`] traces every model through CTEs, subqueries, in-repo models and stand-in
//! hints down to base columns, clusters the models that repeat join edges and derived
//! expressions, and proposes per cluster an existing model as the base (or a new unfiltered core
//! when none fits). Filters, date ranges, grain and extra columns never keep models apart: they
//! are what each consumer keeps. Disagreeing definitions of one column are listed as decisions.
//!
//! Every cluster, rewrite and check is an **unverified hypothesis** until the check passes or a
//! prover says otherwise. Offline and deterministic: nothing is run or written.

mod canonical;
#[cfg(test)]
mod canonical_tests;
mod kept;
mod per_table;
mod plan;
mod rewrite;
mod trace;

pub(crate) use plan::is_own_id;

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::time::Instant;

use kumosql_core::num::round_half_away;
use kumosql_pipeline::sqlutil::{has_window, is_column};
use kumosql_pipeline::{ModelKind, Pipeline, SchemaFile};
use kumosql_sql::ast::{Expr, JoinKind, Query};
use kumosql_sql::printer::query_to_sql;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::model_overlap::{canonicalize_source, deadline_passed, resolve_key, EquivalenceMap};
use crate::stand_in_discovery::{detect_thin_wrappers, last_part, WrapperInfo};
use canonical::Equal;
use plan::{
    check_sql, fit, grain_node, may_repeat, node_columns, row_level_parts, thin, Base, Facts, Fit,
};
use trace::{
    below_aggregate, below_date_bucket, column_of, column_origins, dedup_keys, grain_of,
    is_calendar, joins_behind, joins_of, joins_to, nodes_of, origin_text, path_text, plain_text,
    renumber, source_table, unresolved, written_joins, JoinKey, Naming, Node, Own, Rel, Step,
    Tracer, WHOLE_ROW,
};

/// Options of [`find_shared_cores`].
#[derive(Debug, Clone)]
pub struct SharedCoreOptions<'a> {
    /// The fewest models that make a cluster (default 2).
    pub min_models: usize,
    /// Stop once this passes; the report is then `timed_out`.
    pub deadline: Option<Instant>,
    /// Typed columns beyond the pipeline's declared schema.
    pub schema: Option<&'a SchemaFile>,
    /// Stand-in equivalences `(stand_in, canonical)`, used only to read two tables as one.
    pub stand_in_equivalences: &'a [(String, String)],
}

impl Default for SharedCoreOptions<'_> {
    fn default() -> Self {
        SharedCoreOptions {
            min_models: 2,
            deadline: None,
            schema: None,
            stand_in_equivalences: &[],
        }
    }
}

/// How much logic the consumers would stop repeating.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RemovedLogic {
    pub joins: usize,
    pub cases: usize,
    pub expressions: usize,
}

/// A join the cluster repeats, on base columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreJoin {
    /// The two base tables, sorted.
    pub tables: [String; 2],
    /// The equality, on base columns.
    pub on: String,
    /// The members that write it.
    pub models: Vec<String>,
}

/// A derived expression the cluster repeats, on base columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreExpression {
    /// The column name the base has or would give it.
    pub name: String,
    pub expression: String,
    /// `case` or `expression`.
    pub kind: &'static str,
    pub models: Vec<String>,
}

/// A column the base lacks and its consumers need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnToAdd {
    pub name: String,
    /// The definition, on base columns.
    pub expression: String,
    pub needed_by: Vec<String>,
}

/// A column the base already has that consumers would read, under the base's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReusedColumn {
    pub name: String,
    pub expression: String,
}

/// The one base a cluster would share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreBase {
    /// `existing` (a model of the project) or `new`.
    pub kind: &'static str,
    /// The existing model's key, or a suggested name.
    pub table: String,
    /// The table whose rows the base keeps.
    pub grain_table: String,
    /// The columns known to identify one of its rows, on base columns (empty when unknown).
    pub grain: Vec<String>,
    /// Filters an existing base already applies.
    pub filters: Vec<String>,
    pub reused_columns: Vec<ReusedColumn>,
    pub columns_to_add: Vec<ColumnToAdd>,
    /// Joins of the core an existing base does not have yet.
    pub joins_to_add: Vec<String>,
    /// The base as one query with every column to add: a new core, or a sketch of the extended
    /// model. `None` when it cannot be written safely.
    pub sql: Option<String>,
    pub notes: Vec<String>,
}

/// What a consumer keeps on top of the base.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConsumerResidual {
    pub joins: Vec<String>,
    pub filters: Vec<String>,
    /// The rollup, on base columns (empty for a row-level consumer).
    pub group_by: Vec<String>,
    /// Output columns the core does not define for it.
    pub columns: Vec<String>,
}

/// One model that would read the base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreConsumer {
    pub model: String,
    /// `hypothesis` until a proof is admitted (`proven`).
    pub status: &'static str,
    pub residual: ConsumerResidual,
    /// The model as a thin query over the base.
    pub rewrite_sql: Option<String>,
    /// Why there is no rewrite, or what it takes for granted.
    pub notes: Vec<String>,
    /// Compares the rewrite with this model's own old query. Never with another consumer.
    pub check_sql: Option<String>,
    /// `violations = 0`.
    pub expect: &'static str,
}

/// One definition of a disputed concept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictDefinition {
    pub expression: String,
    pub models: Vec<String>,
}

/// Models that define the same concept differently: a decision for the owner, not a rejection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefinitionConflict {
    /// `column` or `join`.
    pub kind: &'static str,
    /// The column name, or the joined tables.
    pub concept: String,
    /// Most used first.
    pub definitions: Vec<ConflictDefinition>,
    pub decision: String,
}

/// Models that repeat one core, and the base they could share.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedCoreCluster {
    /// `sc-` and 16 hex digits of the members and their joins.
    pub id: String,
    /// Always `true`: the cluster is an unverified hypothesis.
    pub hypothesis: bool,
    /// Weighted logic removed: joins 3, CASEs 3 to 8 by branches, other expressions 1.
    pub score: f64,
    pub removed: RemovedLogic,
    /// Every model in the cluster, sorted (an existing base may be one of them).
    pub models: Vec<String>,
    pub joins: Vec<CoreJoin>,
    pub expressions: Vec<CoreExpression>,
    pub base: CoreBase,
    pub consumers: Vec<CoreConsumer>,
    pub conflicts: Vec<DefinitionConflict>,
}

/// A CTE that only lists columns of one table: inline it rather than share it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassThroughCte {
    pub model: String,
    pub cte: String,
    pub source: String,
}

/// The result of [`find_shared_cores`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SharedCoreReport {
    /// Actionable clusters first (an existing base, a base that can be written or a rewrite), then
    /// most logic removed, then by id.
    pub clusters: Vec<SharedCoreCluster>,
    pub pass_through_ctes: Vec<PassThroughCte>,
    pub models_analyzed: usize,
    /// Why models (and, as `cluster_…`, whole clusters) were left out, by reason.
    pub skipped: BTreeMap<String, usize>,
    pub timed_out: bool,
}

// ------------------------------------------------------------------------------- engine

/// Two models without a shared multi-table core belong together when what they share is this much
/// of the smaller one's logic.
const MIN_SIMILARITY: f64 = 0.5;
/// A cluster that removes less than one join is not worth a base.
const MIN_SCORE: f64 = 3.0;
const JOIN_WEIGHT: f64 = 3.0;
/// Existing models tried as the base of one cluster.
const MAX_BASES: usize = 12;
const MAX_PASS_THROUGH: usize = 200;
/// Shared joins that make two models copies of one multi-table core.
const CORE_JOINS: u32 = 2;
/// Why a cluster with no real table to build on and no existing base is left out.
const NO_BASE_TABLE: &str = "cluster_without_a_real_base_table";

fn case_weight(branches: usize) -> f64 {
    (2 + branches).clamp(3, 8) as f64
}

struct Traced<'a> {
    key: String,
    query: &'a Query,
    kind: ModelKind,
    rel: Rc<Rel>,
    own: Own,
}

impl Traced<'_> {
    /// Every join behind the model, its own and those of the models it reads.
    fn all_joins(&self) -> BTreeSet<JoinKey> {
        joins_behind(&self.rel.nodes)
    }

    /// Canonical text of every row-level expression among its columns.
    fn column_texts(&self) -> BTreeSet<String> {
        let naming = Naming::of(&self.rel.nodes);
        let mut out: BTreeSet<String> = self
            .rel
            .columns
            .iter()
            .filter(|(_, e)| !has_window(e) && !unresolved(e))
            .map(|(_, e)| naming.text(e))
            .collect();
        // a column of a table that stands for a query also counts as what it comes from
        if self.rel.nodes.iter().any(|n| n.lineage.is_some()) {
            let origins = column_origins(&self.rel).into_iter().flatten();
            out.extend(
                origins
                    .filter(|o| o.len() == 1)
                    .flatten()
                    .map(|origin| origin.text),
            );
        }
        out
    }

    /// What each output column says, aggregate taken off.
    fn definitions(&self) -> Vec<Definition> {
        let naming = Naming::of(&self.rel.nodes);
        let nodes = &self.rel.nodes;
        // the text of an expression, and whether it is more than a column
        let said = |e: &Expr| -> Option<(String, bool)> {
            let traced = |n: &usize| nodes[*n].lineage.is_some() && nodes[*n].derived.is_none();
            if !nodes_of(e).iter().any(traced) {
                return Some((naming.text(e), !is_column(e)));
            }
            let Some((node, path)) = column_of(e) else {
                return Some((origin_text(e, nodes), true));
            };
            let origins = match path {
                [only] => nodes[node].lineage.as_ref()?.origins(&only.value),
                _ => None,
            };
            match origins {
                Some(o) if o.len() == 1 => o.first().map(|o| (o.text.clone(), o.table.is_none())),
                // a union column the branches define differently has no one definition
                _ if nodes[node].table.starts_with('(') => None,
                _ => Some((naming.text(e), false)),
            }
        };
        self.rel
            .columns
            .iter()
            .filter_map(|(name, e)| {
                let body = below_aggregate(e);
                if unresolved(body) || nodes_of(body).is_empty() || has_window(body) {
                    return None;
                }
                let (text, derived) = said(body)?;
                let subject = match below_date_bucket(body) {
                    inner if std::ptr::eq(inner, body) => text.clone(),
                    inner => said(inner)?.0,
                };
                Some(Definition {
                    name: name.clone(),
                    text,
                    subject: without_roles(&subject),
                    derived,
                })
            })
            .collect()
    }
}

/// What a model says one of its output columns is.
struct Definition {
    name: String,
    text: String,
    /// The text below date truncations, without roles: two periods of one column are a choice of
    /// grain, two columns are two definitions.
    subject: String,
    /// It is more than a column.
    derived: bool,
}

/// Calendar joins, and joins on nothing but a date, are not shared logic.
fn is_shared_logic(join: &JoinKey) -> bool {
    let on_a_date = !join.1.contains(" AND ")
        && join.1.split(" = ").all(|side| {
            let column = last_part(side);
            crate::stand_in_discovery::tokens(column)
                .iter()
                .any(|w| ["date", "day", "week", "month", "year", "dt"].contains(&w.as_str()))
        });
    join.0[0] != join.0[1] && !join.0.iter().any(|t| is_calendar(t)) && !on_a_date
}

fn models_reached(pipeline: &Pipeline, from: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    let upstream = pipeline.upstream();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = from.into_iter().collect();
    while let Some(key) = stack.pop() {
        if let Some(parents) = upstream.get(&key) {
            stack.extend(parents.iter().filter(|p| !seen.contains(*p)).cloned());
        }
        seen.insert(key);
    }
    seen
}

/// A table the tracer made up for something it could not follow, such as `(a set operation)`.
fn is_pseudo_table(table: &str) -> bool {
    table.starts_with('(')
}

/// Average-linkage groups over the pairs that share enough logic, as sorted index lists.
///
/// Two models that share [`CORE_JOINS`] joins repeat one core, whatever lookups or definitions
/// each adds. Two that each repeat that many joins and share fewer have different cores.
fn cluster(models: &[Traced<'_>]) -> Vec<Vec<usize>> {
    let mut readers: BTreeMap<(u8, &str), (f64, Vec<usize>)> = BTreeMap::new();
    let mut lone = vec![0.0f64; models.len()];
    for (i, m) in models.iter().enumerate() {
        for join in m.own.joins.iter().filter(|j| is_shared_logic(j)) {
            let entry = readers.entry((0, &join.1)).or_insert((JOIN_WEIGHT, vec![]));
            entry.1.push(i);
        }
        for join in m.own.near_joins.iter().filter(|j| is_shared_logic(j)) {
            if !m.own.joins.contains(join) {
                let entry = readers.entry((0, &join.1)).or_insert((JOIN_WEIGHT, vec![]));
                entry.1.push(i);
            }
        }
        for (text, e) in &m.own.expressions {
            let weight = if e.branches > 0 {
                case_weight(e.branches)
            } else {
                1.0
            };
            readers
                .entry((1, text))
                .or_insert((weight, vec![]))
                .1
                .push(i);
        }
    }
    // per pair, the weight and the number of joins of what both write
    let mut shared: HashMap<(usize, usize), (f64, u32)> = HashMap::new();
    // per model, the joins another model writes too
    let mut repeated = vec![0u32; models.len()];
    for ((kind, _), (weight, mut who)) in readers {
        who.dedup();
        if who.len() < 2 {
            // an extra join counts a little against a match, an extra column not at all
            if kind == 0 {
                lone[who[0]] += weight / 2.0;
            }
            continue;
        }
        let join = u32::from(kind == 0);
        for (n, &a) in who.iter().enumerate() {
            lone[a] += weight;
            repeated[a] += join;
            for &b in &who[n + 1..] {
                let pair = shared.entry((a, b)).or_default();
                pair.0 += weight;
                pair.1 += join;
            }
        }
    }
    let core: Vec<bool> = repeated.iter().map(|&n| n >= CORE_JOINS).collect();
    let total = lone;
    let mut links: Vec<Vec<usize>> = vec![Vec::new(); models.len()];
    let mut similar: HashMap<(usize, usize), f64> = HashMap::new();
    for ((a, b), (weight, joins)) in shared {
        let s = if joins >= CORE_JOINS {
            1.0
        } else if core[a] && core[b] {
            continue;
        } else {
            weight / total[a].min(total[b]).max(f64::MIN_POSITIVE)
        };
        similar.insert((a, b), s);
        if s >= MIN_SIMILARITY {
            links[a].push(b);
            links[b].push(a);
        }
    }
    let mut seen = vec![false; models.len()];
    let mut out = Vec::new();
    for start in 0..models.len() {
        if seen[start] || links[start].is_empty() {
            continue;
        }
        let mut component = Vec::new();
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(i) = stack.pop() {
            component.push(i);
            for &j in &links[i] {
                if !std::mem::replace(&mut seen[j], true) {
                    stack.push(j);
                }
            }
        }
        component.sort_unstable();
        out.extend(merge_component(&component, &similar, &core));
    }
    out.retain(|c| c.len() > 1);
    out
}

/// Merge the closest groups of one component. `core` marks the models with a multi-table core:
/// once a group holds one, only those count towards how close it is to another group, so a model
/// with one common join never pulls two cores together.
fn merge_component(
    members: &[usize],
    similar: &HashMap<(usize, usize), f64>,
    core: &[bool],
) -> Vec<Vec<usize>> {
    let n = members.len();
    let mut s = vec![0.0f32; n * n];
    for a in 0..n {
        for b in a + 1..n {
            let v = similar
                .get(&(members[a], members[b]))
                .copied()
                .unwrap_or(0.0) as f32;
            s[a * n + b] = v;
            s[b * n + a] = v;
        }
    }
    let mut groups: Vec<Option<Vec<usize>>> = members.iter().map(|m| Some(vec![*m])).collect();
    let mut cores: Vec<usize> = members.iter().map(|&m| usize::from(core[m])).collect();
    let best_of = |s: &[f32], groups: &[Option<Vec<usize>>], a: usize| -> (f32, usize) {
        let mut best = (-1.0f32, usize::MAX);
        for b in 0..n {
            if b != a && groups[b].is_some() && s[a * n + b] > best.0 {
                best = (s[a * n + b], b);
            }
        }
        best
    };
    let mut best: Vec<(f32, usize)> = (0..n).map(|a| best_of(&s, &groups, a)).collect();
    loop {
        let mut top = (-1.0f32, usize::MAX);
        for a in 0..n {
            if groups[a].is_some() && best[a].0 > top.0 {
                top = (best[a].0, a);
            }
        }
        if top.1 == usize::MAX || (top.0 as f64) < MIN_SIMILARITY {
            break;
        }
        let (a, b) = (top.1.min(best[top.1].1), top.1.max(best[top.1].1));
        let gone = groups[b].take().unwrap_or_default();
        let kept = groups[a].as_ref().map_or(0, Vec::len);
        let (wa, wb) = if cores[a] + cores[b] > 0 {
            (cores[a] as f32, cores[b] as f32)
        } else {
            (kept as f32, gone.len() as f32)
        };
        cores[a] += cores[b];
        for c in 0..n {
            if c != a && groups[c].is_some() {
                let v = (wa * s[a * n + c] + wb * s[b * n + c]) / (wa + wb);
                s[a * n + c] = v;
                s[c * n + a] = v;
            }
        }
        if let Some(group) = groups[a].as_mut() {
            group.extend(gone);
        }
        for c in 0..n {
            if groups[c].is_some() && (c == a || best[c].1 == a || best[c].1 == b) {
                best[c] = best_of(&s, &groups, c);
            } else if groups[c].is_some() && s[c * n + a] > best[c].0 {
                best[c] = (s[c * n + a], a);
            }
        }
    }
    groups
        .into_iter()
        .flatten()
        .map(|mut g| {
            g.sort_unstable();
            g
        })
        .collect()
}

/// A core join with its columns, those of `on[0]` first.
#[derive(Clone)]
struct JoinShape {
    /// The base tables it joins.
    tables: [String; 2],
    /// The tables it is written on: the same, or ones that stand for a query over them.
    on: [String; 2],
    text: String,
    pairs: Vec<(Expr, Expr)>,
    models: BTreeSet<usize>,
}

struct Engine<'a> {
    pipeline: &'a Pipeline,
    wrappers: &'a BTreeMap<String, WrapperInfo>,
    models: Vec<Traced<'a>>,
    /// Stand-in pairs' kept side, by the table both count as.
    preferred: BTreeMap<String, String>,
    joins: Vec<OnceCell<BTreeSet<JoinKey>>>,
    /// Models another model reads.
    readers: OnceCell<BTreeSet<String>>,
    tracer: RefCell<Tracer<'a>>,
    /// Names written for Dataform expressions, and those expressions.
    unresolved: BTreeMap<String, String>,
}

/// One way to serve a cluster.
struct Serving {
    base: Base,
    /// Index of the existing model, or `None` for a new core.
    model: Option<usize>,
    /// Core joins the base had before any was added.
    held: BTreeSet<String>,
    joins_added: Vec<String>,
    fits: BTreeMap<usize, Result<Fit, BTreeSet<String>>>,
    value: f64,
    notes: Vec<String>,
    /// Consumers the base's grain cannot serve.
    coarse: BTreeSet<usize>,
    /// What an existing base lacks when no column can be added to it here.
    lacking: Vec<ColumnToAdd>,
    /// Base nodes that consumers keeping their own query rely on.
    places: BTreeSet<usize>,
    /// Those consumers' rewrites.
    scoped: BTreeMap<usize, rewrite::Rewrite>,
    /// Set when an existing base keeps its own query and gains columns by joins to it.
    kept: Option<kept::Kept>,
}

impl<'a> Engine<'a> {
    /// Which Dataform expressions the names in `sql` stand for, when it holds any.
    fn unresolved_note<'s>(&self, sql: impl Iterator<Item = &'s String>) -> Option<String> {
        let sql: Vec<&String> = sql.collect();
        let held = self.unresolved.iter().filter(|(name, _)| {
            let name = name.as_str();
            sql.iter().any(|s| s.contains(name))
        });
        let held: Vec<String> = held.map(|(n, e)| format!("{n} is {e}")).collect();
        (!held.is_empty()).then(|| {
            format!(
                "Dataform expressions that could not be resolved are named in the SQL, put their \
                 values there before running it: {}",
                held.join(", ")
            )
        })
    }

    fn joins_behind(&self, i: usize) -> &BTreeSet<JoinKey> {
        self.joins[i].get_or_init(|| self.models[i].all_joins())
    }

    /// The declared unique keys of a table, or of the source a wrapper copies.
    fn unique_keys(&self, table: &str) -> Option<&Vec<Vec<String>>> {
        let keys = &self.pipeline.source_unique_keys;
        keys.get(table)
            .or_else(|| keys.get(&self.wrappers.get(table)?.root))
    }

    fn declared_unique(&self, table: &str, columns: &BTreeSet<String>) -> bool {
        self.unique_keys(table).is_some_and(|keys| {
            keys.iter()
                .any(|k| !k.is_empty() && k.iter().all(|c| columns.contains(&c.to_lowercase())))
        })
    }

    /// The tables a node reads.
    fn reads(&self, node: &Node) -> Vec<String> {
        match &node.derived {
            None => vec![node.read.clone()],
            Some(d) => {
                let tables = d.query.referenced_tables();
                tables
                    .iter()
                    .map(|t| resolve_key(self.pipeline, &t.dotted()))
                    .collect()
            }
        }
    }

    /// The core joins of `members`: written by at least two, with their columns.
    fn shapes(&self, members: &[usize]) -> Vec<JoinShape> {
        let mut writers: BTreeMap<&JoinKey, BTreeSet<usize>> = BTreeMap::new();
        for &i in members {
            for j in self.models[i]
                .own
                .joins
                .iter()
                .filter(|j| is_shared_logic(j))
            {
                writers.entry(j).or_default().insert(i);
            }
        }
        let mut out = Vec::new();
        for (join, models) in writers.into_iter().filter(|(_, w)| w.len() > 1) {
            // one written on the tables themselves, else on tables that stand for them
            let shape = [true, false].into_iter().find_map(|written| {
                models.iter().find_map(|&i| {
                    let nodes = &self.models[i].rel.nodes;
                    (0..nodes.len()).find_map(|n| {
                        if written && !written_joins(nodes, n).contains(join) {
                            return None;
                        }
                        let (other, _) = joins_to(nodes, n).into_iter().find(|j| j.1 == *join)?;
                        let on = [nodes[n].table.clone(), nodes[other].table.clone()];
                        if on.iter().any(|t| t.starts_with('(')) {
                            return None;
                        }
                        let step = nodes[n].step.as_ref()?;
                        let pairs: Vec<(Expr, Expr)> = step
                            .on
                            .iter()
                            .filter(|(_, b)| nodes_of(b).contains(&other))
                            .map(|(a, b)| (renumber(a, &|_| 0), renumber(b, &|_| 0)))
                            .collect();
                        Some((on, pairs))
                    })
                })
            });
            // a join only seen inside an aggregated subquery has no shape to rebuild
            let (on, pairs) = shape.unwrap_or_else(|| (join.0.clone(), Vec::new()));
            out.push(JoinShape {
                tables: join.0.clone(),
                on,
                text: join.1.clone(),
                pairs,
                models,
            });
        }
        out.sort_by(|a, b| (b.models.len().cmp(&a.models.len())).then_with(|| a.text.cmp(&b.text)));
        out
    }

    fn node(&self, table: &str, members: &[usize]) -> Node {
        let mut reads: BTreeMap<&str, usize> = BTreeMap::new();
        let mut conditions: BTreeMap<String, (usize, &Node)> = BTreeMap::new();
        let mut seen = 0usize;
        for &i in members {
            let nodes = &self.models[i].rel.nodes;
            for n in nodes.iter().filter(|n| n.table == table) {
                *reads.entry(n.read.as_str()).or_default() += 1;
                seen += 1;
                let text: Vec<String> = n
                    .filters
                    .iter()
                    .map(|e| plain_text(e, nodes))
                    .chain(
                        n.qualify
                            .iter()
                            .map(|e| format!("Q{}", plain_text(e, nodes))),
                    )
                    .collect();
                conditions.entry(text.join("\n")).or_insert((0, n)).0 += 1;
            }
        }
        let preferred = self.preferred.get(table);
        // a copy of the preferred table has its rows too, so it may be read in its place
        let mirror = self.mirror_read(table, members).filter(|read| {
            preferred.is_none_or(|p| self.wrappers.get(read).is_some_and(|w| w.root == *p))
        });
        let read = mirror
            .or_else(|| preferred.cloned())
            .or_else(|| {
                reads
                    .iter()
                    .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                    .map(|(k, _)| k.to_string())
            })
            .unwrap_or_else(|| table.to_string());
        let own = |v: &[Expr]| v.iter().map(|e| renumber(e, &|_| 0)).collect::<Vec<_>>();
        // conditions every reader puts on the table itself (a deduplication) come along
        let (filters, qualify) = match conditions.values().next() {
            Some((n, node)) if conditions.len() == 1 && *n == seen => {
                (own(&node.filters), own(&node.qualify))
            }
            _ => (Vec::new(), Vec::new()),
        };
        let mirror = members
            .iter()
            .flat_map(|&i| &self.models[i].rel.nodes)
            .find(|n| n.table == table && n.read == read)
            .and_then(|n| n.mirror.clone());
        Node {
            table: table.to_string(),
            read,
            mirror,
            filters,
            qualify,
            step: None,
            lineage: members
                .iter()
                .flat_map(|&i| &self.models[i].rel.nodes)
                .find(|n| n.table == table)
                .and_then(|n| n.lineage.clone()),
            derived: members
                .iter()
                .flat_map(|&i| &self.models[i].rel.nodes)
                .find(|n| n.table == table)
                .and_then(|n| n.derived.clone()),
        }
    }

    /// The unfiltered copy of `table` some member reads, when it has every column the members
    /// read from the source itself: it has the copy's own columns besides.
    fn mirror_read(&self, table: &str, members: &[usize]) -> Option<String> {
        let uses = || {
            members.iter().flat_map(|&i| {
                let rel = &self.models[i].rel;
                let nodes = rel.nodes.iter().enumerate();
                nodes
                    .filter(|(_, n)| n.table == table)
                    .map(move |(at, n)| (rel, at, n))
            })
        };
        let needed: BTreeSet<String> = uses()
            .filter(|(_, _, n)| n.mirror.is_none())
            .flat_map(|(rel, at, _)| node_columns(rel, at))
            .collect();
        let mut reads: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, _, n) in uses() {
            let full = n
                .mirror
                .as_ref()
                .is_some_and(|m| m.unfiltered && needed.iter().all(|c| m.carries(c)));
            if full {
                *reads.entry(n.read.as_str()).or_default() += 1;
            }
        }
        reads
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(k, _)| k.to_string())
    }

    /// Outer join the core joins `base` lacks, as long as they cannot repeat its rows
    /// (`grow`: a new core may take the finer grain). Returns the texts of those added.
    fn extend(
        &self,
        base: &mut Base,
        shapes: &[JoinShape],
        members: &[usize],
        grow: bool,
    ) -> Vec<String> {
        let mut added = Vec::new();
        let mut held: BTreeSet<String> = (0..base.nodes.len())
            .flat_map(|n| joins_of(&base.nodes, n))
            .map(|(_, t)| t)
            .collect();
        let facts_unique = |t: &str, c: &BTreeSet<String>| -> bool { self.declared_unique(t, c) };
        let in_repo = |t: &str| self.pipeline.models.contains_key(t);
        let facts = Facts {
            declared_unique: &facts_unique,
            in_repo: &in_repo,
        };
        loop {
            let next = shapes.iter().find_map(|shape| {
                if held.contains(&shape.text) || shape.pairs.is_empty() {
                    return None;
                }
                (0..2).find_map(|side| {
                    let (near, far) = (&shape.on[side], &shape.on[1 - side]);
                    let at = base.nodes.iter().position(|n| n.table == *near)?;
                    let roles = members
                        .iter()
                        .map(|&i| {
                            let nodes = &self.models[i].rel.nodes;
                            nodes.iter().filter(|n| n.table == *far).count()
                        })
                        .max()
                        .unwrap_or(0);
                    let present = base.nodes.iter().filter(|n| n.table == *far).count();
                    if present >= roles.max(1) {
                        return None;
                    }
                    let new = base.nodes.len();
                    let place = |e: &Expr, n: usize| renumber(e, &|_| n);
                    let mut node = self.node(far, members);
                    let own = |v: &[Expr]| v.iter().map(|e| place(e, new)).collect::<Vec<_>>();
                    node.filters = own(&node.filters);
                    node.qualify = own(&node.qualify);
                    node.step = Some(Step {
                        kind: JoinKind::Left,
                        on: shape
                            .pairs
                            .iter()
                            .map(|(a, b)| {
                                let (near, far) = if side == 0 { (a, b) } else { (b, a) };
                                (place(far, new), place(near, at))
                            })
                            .collect(),
                        extra: Vec::new(),
                    });
                    Some((shape.text.clone(), node))
                })
            });
            let Some((text, node)) = next else { break };
            held.insert(text.clone());
            base.nodes.push(node);
            if !grow && may_repeat(&base.nodes, base.nodes.len() - 1, &facts) {
                base.nodes.pop();
                continue;
            }
            added.push(text);
        }
        added
    }

    /// A new unfiltered core: the core joins from the table that serves most members.
    fn new_core(&self, shapes: &[JoinShape], members: &[usize]) -> Option<Base> {
        let mut tables: BTreeSet<&String> = shapes
            .iter()
            .filter(|s| !s.pairs.is_empty())
            .flat_map(|s| &s.on)
            .filter(|t| !is_pseudo_table(t))
            .collect();
        if tables.is_empty() {
            // one table and its derived columns
            let table = members.iter().find_map(|&i| {
                let nodes = &self.models[i].rel.nodes;
                (nodes.len() == 1 && !is_pseudo_table(&nodes[0].table)).then(|| &nodes[0].table)
            })?;
            tables.insert(table);
        }
        let mut best: Option<((usize, usize, usize, usize), Base)> = None;
        for root in tables {
            let mut base = Base {
                nodes: vec![self.node(root, members)],
                own_nodes: 1,
                ..Base::default()
            };
            let joined = self.extend(&mut base, shapes, members, true).len();
            let facts_unique =
                |t: &str, c: &BTreeSet<String>| -> bool { self.declared_unique(t, c) };
            let in_repo = |t: &str| self.pipeline.models.contains_key(t);
            let facts = Facts {
                declared_unique: &facts_unique,
                in_repo: &in_repo,
            };
            let served = members
                .iter()
                .filter(|&&i| fit(&self.models[i].rel, &base, &facts).is_ok())
                .count();
            let lookups = (1..base.nodes.len())
                .filter(|&n| !may_repeat(&base.nodes, n, &facts))
                .count();
            let started = members
                .iter()
                .filter(|&&i| {
                    self.models[i]
                        .rel
                        .nodes
                        .first()
                        .is_some_and(|n| n.table == *root)
                })
                .count();
            let rank = (joined, served, lookups, started);
            if best.as_ref().is_none_or(|(r, _)| rank > *r) {
                best = Some((rank, base));
            }
        }
        best.map(|(_, b)| b)
    }

    fn serve(
        &self,
        mut base: Base,
        model: Option<usize>,
        shapes: &[JoinShape],
        members: &[usize],
        facts: &Facts<'_>,
    ) -> Serving {
        let text_of = |base: &Base| -> BTreeSet<String> {
            joins_behind(&base.nodes)
                .into_iter()
                .map(|(_, t)| t)
                .collect()
        };
        let held = text_of(&base);
        let mut joins_added = Vec::new();
        if model.is_some() && base.blockers.is_empty() && !base.reshapes_rows() {
            joins_added = self.extend(&mut base, shapes, members, false);
        }
        // the base may not read, directly or not, a model that would read it
        let behind = models_reached(
            self.pipeline,
            model
                .map(|i| self.models[i].key.clone())
                .into_iter()
                .chain(base.nodes.iter().flat_map(|n| self.reads(n))),
        );
        if let Some(i) = model {
            let own = &self.models[i].key;
            while base.nodes.len() > base.own_nodes
                && models_reached(
                    self.pipeline,
                    base.nodes[base.own_nodes..]
                        .iter()
                        .flat_map(|n| self.reads(n)),
                )
                .contains(own)
            {
                base.nodes.pop();
                joins_added.pop();
            }
        }
        let covered = text_of(&base);
        let equal = Equal::of(
            covered
                .iter()
                .map(String::as_str)
                .chain(shapes.iter().map(|s| s.text.as_str())),
        );
        let mut coarse = BTreeSet::new();
        let mut fits = BTreeMap::new();
        let mut value = 0.0;
        let mut notes = Vec::new();
        let mut places = BTreeSet::new();
        for &i in members.iter().filter(|&&i| Some(i) != model) {
            let m = &self.models[i];
            if behind.contains(&m.key) {
                // reading the base from here would make a cycle
                notes.push(format!("built from {}, which stays as it is", m.key));
                continue;
            }
            let keys = base.grain.as_ref().filter(|_| model.is_some());
            if let Some(keys) = keys.filter(|k| !self.serves(k, &m.rel, &equal, facts)) {
                let why = canonical::coarser(&base.table, keys);
                fits.insert(i, Err(BTreeSet::from([why])));
                coarse.insert(i);
                continue;
            }
            let result = if base.reshapes_rows() {
                Err(BTreeSet::from([canonical::reshaped(&base)]))
            } else if !base.blockers.is_empty() {
                Err(m
                    .rel
                    .blockers
                    .iter()
                    .cloned()
                    .chain(["the base cannot be followed whole".to_string()])
                    .collect())
            } else {
                fit(&m.rel, &base, facts)
            };
            let removes: f64 = m
                .own
                .joins
                .iter()
                .filter(|j| covered.contains(&j.1) && is_shared_logic(j))
                .map(|j| {
                    // a join the base has beats one it would have to gain
                    if model.is_none() || held.contains(&j.1) {
                        JOIN_WEIGHT
                    } else {
                        JOIN_WEIGHT * 2.0 / 3.0
                    }
                })
                .sum::<f64>()
                + 1.0;
            let kept = match &result {
                Ok(_) => true,
                Err(_) => self.keeps_query(i, &base, facts, &mut places),
            };
            value += if kept { removes } else { removes / 4.0 };
            fits.insert(i, result);
        }
        Serving {
            base,
            model,
            held,
            joins_added,
            fits,
            value,
            notes,
            coarse,
            lacking: Vec::new(),
            places,
            scoped: BTreeMap::new(),
            kept: None,
        }
    }

    /// A filtered rollup, or a `QUALIFY` that does more than keep one row per key, drops rows.
    fn can_be_base(&self, i: usize) -> bool {
        let rel = &self.models[i].rel;
        !(rel.limited
            || rel.columns.is_empty()
            || (rel.group.is_some() && !rel.having.is_empty())
            || (!rel.qualify.is_empty() && dedup_keys(&rel.qualify).is_none()))
    }

    fn existing_base(&self, i: usize, facts: &Facts<'_>) -> Option<Base> {
        if !self.can_be_base(i) {
            return None;
        }
        let m = &self.models[i];
        let rel = &m.rel;
        Some(Base {
            table: m.key.clone(),
            nodes: rel.nodes.clone(),
            filters: rel.filters.clone(),
            columns: rel.columns.clone(),
            existing: rel.columns.len(),
            open: rel.open.clone(),
            own_nodes: rel.nodes.len(),
            blockers: rel.blockers.clone(),
            group: rel.group.clone(),
            qualify: rel.qualify.clone(),
            grain: grain_of(rel, facts),
            origins: column_origins(rel),
            anchor: None,
        })
    }

    fn choose(
        &self,
        shapes: &[JoinShape],
        expressions: &BTreeMap<String, (f64, BTreeSet<usize>)>,
        members: &[usize],
        facts: &Facts<'_>,
    ) -> Option<Serving> {
        let new = self
            .new_core(shapes, members)
            .map(|base| self.serve(base, None, shapes, members, facts));
        // a join every member writes counts for more than a lookup two of them share
        let wanted: BTreeMap<&str, usize> = shapes
            .iter()
            .map(|s| (s.text.as_str(), s.models.len()))
            .collect();
        let written: usize = wanted.values().sum();
        let mut candidates: Vec<(f64, usize)> = Vec::new();
        for i in 0..self.models.len() {
            let m = &self.models[i];
            if !matches!(
                m.kind,
                ModelKind::Table
                    | ModelKind::View
                    | ModelKind::Incremental
                    | ModelKind::MaterializedView
            ) {
                continue;
            }
            let held = if wanted.is_empty() {
                let texts = m.column_texts();
                let hit = expressions.keys().filter(|t| texts.contains(*t)).count();
                hit as f64 / expressions.len().max(1) as f64
            } else {
                let behind = self.joins_behind(i);
                let hit = behind.iter().filter_map(|j| wanted.get(j.1.as_str()));
                hit.sum::<usize>() as f64 / written as f64
            };
            if held >= 0.5 {
                candidates.push((held, i));
            }
        }
        let mut served: Vec<(Vec<i64>, usize, Serving)> = Vec::new();
        // a grouped or deduplicated model is a base only when it is a canonical table
        let mut plain: Vec<(f64, usize)> = candidates.clone();
        plain.retain(|&(_, i)| {
            let rel = &self.models[i].rel;
            self.can_be_base(i) && rel.group.is_none() && rel.qualify.is_empty()
        });
        plain.sort_by(|a, b| {
            let filters = |i: usize| self.models[i].rel.filters.len();
            (b.0.total_cmp(&a.0))
                .then_with(|| filters(a.1).cmp(&filters(b.1)))
                .then_with(|| {
                    let width = |i: usize| self.models[i].rel.columns.len();
                    width(b.1).cmp(&width(a.1))
                })
                .then_with(|| a.1.cmp(&b.1))
        });
        plain.truncate(MAX_BASES);
        for (_, i) in plain {
            let Some(base) = self.existing_base(i, facts) else {
                continue;
            };
            // a report that cannot be followed (a union summary) only repeats the core
            if !base.blockers.is_empty() && self.ad_hoc(i) {
                continue;
            }
            let serving = self.serve(base, Some(i), shapes, members, facts);
            if !serving.fits.is_empty() && serving.coarse.len() == serving.fits.len() {
                continue;
            }
            let texts = self.models[i].column_texts();
            let defined = expressions.keys().filter(|t| texts.contains(*t)).count();
            let named = crate::stand_in_discovery::tokens(last_part(&self.models[i].key))
                .iter()
                .any(|t| ["core", "base", "enriched", "int"].contains(&t.as_str()));
            let rank = vec![
                (serving.value * 1000.0) as i64,
                -(serving.base.filters.len() as i64),
                defined as i64,
                named as i64,
                serving.held.len() as i64,
                self.models[i].rel.columns.len() as i64,
            ];
            served.push((rank, i, serving));
        }
        served.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let existing = served.into_iter().next().map(|(_, _, s)| s);
        let today = match (existing, new) {
            (Some(e), Some(n)) => {
                // being a member, the existing base serves one consumer less
                let floor = n.value / 2.0;
                Some(if e.value > 0.0 && e.value >= floor {
                    e
                } else {
                    n
                })
            }
            (e, n) => e.or(n),
        };
        // an existing canonical table beats a new one and an ad-hoc report
        let keeps = |s: &Serving| s.model.is_some_and(|i| !self.ad_hoc(i));
        if today.as_ref().is_some_and(keeps) {
            return today;
        }
        self.canonical_base(&candidates, shapes, members, facts)
            .or(today)
    }

    /// The cluster of `members`; `None` when it removes too little, an error (the reason it is
    /// skipped) when there is nothing to build its base on.
    fn plan(&self, members: &[usize]) -> Result<Option<SharedCoreCluster>, &'static str> {
        let declared_unique =
            |t: &str, c: &BTreeSet<String>| -> bool { self.declared_unique(t, c) };
        let in_repo = |t: &str| {
            self.pipeline
                .models
                .get(t)
                .is_some_and(|m| m.kind != ModelKind::Declaration)
        };
        let facts = Facts {
            declared_unique: &declared_unique,
            in_repo: &in_repo,
        };
        let shapes = self.shapes(members);
        let mut expressions: BTreeMap<String, (f64, BTreeSet<usize>)> = BTreeMap::new();
        for &i in members {
            for (text, e) in &self.models[i].own.expressions {
                let weight = if e.branches > 0 {
                    case_weight(e.branches)
                } else {
                    1.0
                };
                let entry = expressions
                    .entry(text.clone())
                    .or_insert((weight, BTreeSet::new()));
                entry.1.insert(i);
            }
        }
        expressions.retain(|_, (_, who)| who.len() > 1);
        let mut serving = self
            .choose(&shapes, &expressions, members, &facts)
            .ok_or(NO_BASE_TABLE)?;

        // Score: what the consumers stop repeating.
        let consumers: Vec<usize> = serving
            .fits
            .keys()
            .copied()
            .filter(|i| !serving.coarse.contains(i))
            .collect();
        let base_texts = serving
            .model
            .map(|i| self.models[i].column_texts())
            .unwrap_or_default();
        let mut removed = RemovedLogic::default();
        let mut score = 0.0;
        for s in &shapes {
            let writers = consumers.iter().filter(|c| s.models.contains(c)).count();
            let left = usize::from(!serving.held.contains(&s.text) || serving.model.is_none());
            let n = writers.saturating_sub(left);
            removed.joins += n;
            score += n as f64 * JOIN_WEIGHT;
        }
        for (text, (weight, who)) in &expressions {
            let writers = consumers.iter().filter(|c| who.contains(c)).count();
            let n = writers.saturating_sub(usize::from(!base_texts.contains(text)));
            if *weight > 1.0 {
                removed.cases += n;
            } else {
                removed.expressions += n;
            }
            score += n as f64 * weight;
        }
        if score < MIN_SCORE {
            return Ok(None);
        }

        self.add_columns(&mut serving, &facts);
        if serving.model.is_none() {
            serving.base.table = self.new_name(&serving.base, serving.fits.keys().copied());
        }
        let shared: BTreeSet<String> = expressions.keys().cloned().collect();
        let followed = serving.base.blockers.is_empty() && !serving.base.reshapes_rows();
        let extended = (!followed || !serving.lacking.is_empty())
            && self.keep_base(&mut serving, members, &shared, &facts);
        if !extended {
            self.keep_queries(&mut serving, &shared, &facts);
        }
        let conflicts = self.conflicts(members, serving.model);
        let (base_out, consumers_out) = self.write(&serving, &shapes, &expressions, &facts);

        let mut everyone: BTreeSet<usize> = members.iter().copied().collect();
        everyone.extend(serving.model);
        let models: Vec<String> = everyone
            .iter()
            .map(|&i| self.models[i].key.clone())
            .collect();
        let keys = |who: &BTreeSet<usize>| -> Vec<String> {
            who.iter().map(|&i| self.models[i].key.clone()).collect()
        };
        let joins: Vec<CoreJoin> = shapes
            .iter()
            .map(|s| CoreJoin {
                tables: s.tables.clone(),
                on: s.text.clone(),
                models: keys(&s.models),
            })
            .collect();
        let mut listed: Vec<(f64, CoreExpression)> = expressions
            .iter()
            .map(|(text, (weight, who))| {
                (
                    *weight * who.len() as f64,
                    CoreExpression {
                        name: self.name_of(text, who, serving.model),
                        expression: text.clone(),
                        kind: if *weight > 1.0 { "case" } else { "expression" },
                        models: keys(who),
                    },
                )
            })
            .collect();
        listed.sort_by(|a, b| {
            (b.0.total_cmp(&a.0)).then_with(|| a.1.expression.cmp(&b.1.expression))
        });
        let mut digest = Sha256::new();
        for part in models.iter().chain(joins.iter().map(|j| &j.on)) {
            digest.update(part.as_bytes());
            digest.update([0]);
        }
        Ok(Some(SharedCoreCluster {
            id: format!("sc-{}", &hex::encode(digest.finalize())[..16]),
            hypothesis: true,
            score: round_half_away(score, 3),
            removed,
            models,
            joins,
            expressions: listed.into_iter().map(|(_, e)| e).collect(),
            base: base_out,
            consumers: consumers_out,
            conflicts,
        }))
    }

    /// The name an expression goes by: the base's, else the members' most common one.
    fn name_of(&self, text: &str, who: &BTreeSet<usize>, base: Option<usize>) -> String {
        if let Some(i) = base {
            let m = &self.models[i];
            let naming = Naming::of(&m.rel.nodes);
            let held = m.rel.columns.iter().find(|(_, e)| {
                !has_window(e)
                    && !unresolved(e)
                    && (naming.text(e) == text || origin_text(e, &m.rel.nodes) == text)
            });
            if let Some((name, _)) = held {
                return name.clone();
            }
        }
        let mut votes: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        for &i in who {
            if let Some(e) = self.models[i].own.expressions.get(text) {
                for n in &e.names {
                    votes.entry(n).or_default().0 += 1;
                }
                for n in &e.inner_names {
                    votes.entry(n).or_default().1 += 1;
                }
            }
        }
        votes
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(n, _)| n.to_string())
            .unwrap_or_default()
    }

    /// Give the base the shared expressions and the columns its consumers need.
    fn add_columns(&self, serving: &mut Serving, facts: &Facts<'_>) {
        let whole = serving.base.reshapes_rows() || !serving.base.blockers.is_empty();
        // a base that reads its tables through another model can be as far from a rewrite
        let through = serving.base.nodes.iter().any(|n| n.lineage.is_some())
            && serving.fits.values().all(Result::is_err);
        if serving.model.is_some() && (whole || through) {
            serving.lacking = self.lacking(serving);
            return;
        }
        struct Shared {
            expr: Expr,
            who: BTreeSet<usize>,
            names: BTreeMap<String, (usize, usize)>,
        }
        let fits: Vec<(usize, &Fit)> = serving
            .fits
            .iter()
            .filter_map(|(i, f)| f.as_ref().ok().map(|f| (*i, f)))
            .collect();
        let mut shared: BTreeMap<String, Shared> = BTreeMap::new();
        for (i, f) in &fits {
            let naming = f.naming(&serving.base);
            for (name, e) in &self.models[*i].rel.columns {
                for part in row_level_parts(e) {
                    if !f.covers(part.expr, &serving.base) {
                        continue;
                    }
                    let mapped = f.map(part.expr);
                    let entry = shared.entry(naming.text(&mapped)).or_insert(Shared {
                        expr: mapped,
                        who: BTreeSet::new(),
                        names: BTreeMap::new(),
                    });
                    entry.who.insert(*i);
                    let votes = entry.names.entry(name.clone()).or_default();
                    if part.whole {
                        votes.0 += 1;
                    } else {
                        votes.1 += 1;
                    }
                }
            }
        }
        shared.retain(|_, s| s.who.len() > 1);
        let mut order: Vec<Shared> = shared.into_values().collect();
        order.sort_by_key(|s| {
            (
                std::cmp::Reverse(s.who.len()),
                std::cmp::Reverse(kumosql_pipeline::sqlutil::node_count(&s.expr)),
                kumosql_sql::expr_to_sql(&s.expr),
            )
        });
        let mut wide = serving.base.clone();
        for s in &order {
            let name = s
                .names
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .map(|(n, _)| n.clone())
                .unwrap_or_else(|| "derived".into());
            wide.add_column(&name, &s.expr);
        }
        for (i, f) in &fits {
            if let Ok(t) = thin(&self.models[*i].rel, &wide, f, facts) {
                for e in t.missing {
                    let name = plan::column_name(&e);
                    wide.add_column(&name, &e);
                }
            }
        }
        // keep only the added columns some rewrite reads
        let mut read: BTreeSet<String> = BTreeSet::new();
        for (i, f) in &fits {
            if let Ok(t) = thin(&self.models[*i].rel, &wide, f, facts) {
                read.extend(core_columns(&t.query));
            }
        }
        let existing = wide.existing;
        let mut n = 0;
        wide.columns.retain(|(name, _)| {
            n += 1;
            n <= existing || read.contains(name)
        });
        serving.base = wide;
        if serving.joins_added.is_empty() {
            return;
        }
        // a join added for nothing goes again
        while serving.base.nodes.len() > serving.base.own_nodes {
            let last = serving.base.nodes.len() - 1;
            let used = serving
                .base
                .columns
                .iter()
                .any(|(_, e)| nodes_of(e).contains(&last))
                || fits_use(&serving.fits, last)
                || serving.places.contains(&last);
            if used {
                break;
            }
            serving.base.nodes.pop();
            serving.joins_added.pop();
        }
    }

    fn conflicts(&self, members: &[usize], base: Option<usize>) -> Vec<DefinitionConflict> {
        let mut who: Vec<usize> = members.to_vec();
        who.extend(base.filter(|b| !members.contains(b)));
        who.sort_unstable();
        #[derive(Default)]
        struct Concept {
            subjects: BTreeSet<String>,
            derived: bool,
            texts: BTreeMap<String, BTreeSet<usize>>,
        }
        let mut by_name: BTreeMap<String, Concept> = BTreeMap::new();
        for &i in &who {
            for d in self.models[i].definitions() {
                let concept = by_name.entry(d.name).or_default();
                concept.subjects.insert(d.subject);
                concept.derived |= d.derived;
                concept.texts.entry(d.text).or_default().insert(i);
            }
        }
        let keys = |who: &BTreeSet<usize>| -> Vec<String> {
            who.iter().map(|&i| self.models[i].key.clone()).collect()
        };
        let sorted = |mut d: Vec<ConflictDefinition>| {
            d.sort_by(|a, b| {
                (b.models.len().cmp(&a.models.len())).then_with(|| a.expression.cmp(&b.expression))
            });
            d
        };
        let mut out = Vec::new();
        for (name, concept) in by_name {
            if concept.subjects.len() < 2 || !concept.derived {
                continue;
            }
            out.push(DefinitionConflict {
                kind: "column",
                decision: format!(
                    "Decide which definition of {name} the base holds. A consumer that keeps another one computes it on top of the base."
                ),
                concept: name,
                definitions: sorted(
                    concept
                        .texts
                        .into_iter()
                        .map(|(expression, who)| ConflictDefinition {
                            expression,
                            models: keys(&who),
                        })
                        .collect(),
                ),
            });
        }
        let mut by_tables: BTreeMap<&[String; 2], BTreeMap<&str, BTreeSet<usize>>> =
            BTreeMap::new();
        for &i in &who {
            for j in self.models[i]
                .own
                .joins
                .iter()
                .filter(|j| is_shared_logic(j))
            {
                let entry = by_tables.entry(&j.0).or_default().entry(&j.1).or_default();
                entry.insert(i);
            }
        }
        for (tables, texts) in by_tables {
            let one_way = {
                let mut seen: BTreeSet<usize> = BTreeSet::new();
                texts.values().flatten().all(|i| seen.insert(*i))
            };
            if texts.len() < 2 || !one_way {
                continue;
            }
            out.push(DefinitionConflict {
                kind: "join",
                concept: format!("{} and {}", tables[0], tables[1]),
                decision: "Decide which columns join these tables in the base. A consumer that joins them another way keeps its own join.".into(),
                definitions: sorted(
                    texts
                        .into_iter()
                        .map(|(text, who)| ConflictDefinition {
                            expression: text.to_string(),
                            models: keys(&who),
                        })
                        .collect(),
                ),
            });
        }
        out
    }

    fn write(
        &self,
        serving: &Serving,
        shapes: &[JoinShape],
        expressions: &BTreeMap<String, (f64, BTreeSet<usize>)>,
        facts: &Facts<'_>,
    ) -> (CoreBase, Vec<CoreConsumer>) {
        let base = &serving.base;
        let kept_base = serving.kept.as_ref();
        let core_query = match kept_base {
            Some(kept) => Some(kept.query.clone()),
            None => base.query(),
        };
        let mut needed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut consumers = Vec::new();
        for (&i, fitted) in &serving.fits {
            let m = &self.models[i];
            let mut notes: Vec<String> = Vec::new();
            let mut rewrite = None;
            let kept = serving.scoped.get(&i);
            match fitted {
                _ if kept.is_some() => {
                    let kept = kept.expect("checked");
                    for c in &kept.reads {
                        needed.entry(c.clone()).or_default().insert(m.key.clone());
                    }
                    notes.extend(kept.notes.iter().cloned());
                    rewrite = Some(kept.query.clone());
                }
                Err(why) => notes.extend(why.iter().map(|w| format!("no rewrite: {w}"))),
                Ok(f) => match thin(&m.rel, base, f, facts) {
                    Err(why) => notes.extend(why.iter().map(|w| format!("no rewrite: {w}"))),
                    Ok(t) if !t.missing.is_empty() => {
                        notes.push("no rewrite: it needs a column the base cannot give".into());
                    }
                    Ok(t) => {
                        for c in core_columns(&t.query) {
                            needed.entry(c).or_default().insert(m.key.clone());
                        }
                        notes.extend(t.notes);
                        rewrite = Some(t.query);
                    }
                },
            }
            let check = rewrite.as_ref().and_then(|q| {
                let named = self.tracer.borrow_mut().names_columns(m.query);
                let columns = named.then_some(m.rel.columns.as_slice());
                check_sql(m.query, q, core_query.as_ref(), &base.table, columns)
            });
            let written = [rewrite.as_ref().map(query_to_sql), check.clone()];
            notes.extend(self.unresolved_note(written.iter().flatten()));
            consumers.push(CoreConsumer {
                model: m.key.clone(),
                status: "hypothesis",
                residual: self.residual(m, serving, shapes, expressions, base),
                rewrite_sql: rewrite.as_ref().map(query_to_sql),
                notes,
                check_sql: check,
                expect: "violations = 0",
            });
        }
        let naming = Naming::strict(&base.nodes);
        let at = match kept_base {
            Some(_) => 0,
            None => grain_node(&base.nodes, facts),
        };
        let node = base.nodes.get(at);
        let table = match kept_base {
            Some(kept) => Some(kept.table.clone()),
            None => node.map(|n| source_table(n).unwrap_or_else(|| base.table.clone())),
        };
        let grain = match &base.grain {
            _ if kept_base.is_some() => kept_base.iter().map(|k| k.anchor.clone()).collect(),
            Some(keys) => keys
                .iter()
                .map(|k| {
                    let column = base
                        .columns
                        .iter()
                        .find(|(_, e)| origin_text(e, &base.nodes) == k.text);
                    column.map_or_else(|| k.text.clone(), |(name, _)| name.clone())
                })
                .collect(),
            None => node
                .and_then(|n| {
                    let read = self.unique_keys(&n.read);
                    read.or_else(|| self.unique_keys(table.as_ref()?))
                })
                .and_then(|keys| keys.iter().find(|k| !k.is_empty()))
                .map(|k| k.iter().map(|c| c.to_lowercase()).collect())
                .unwrap_or_default(),
        };
        let mut notes = serving.notes.clone();
        if !base.blockers.is_empty() {
            notes.extend(base.blockers.iter().map(|b| format!("{} {b}", base.table)));
        }
        if serving.model.is_some() && base.reshapes_rows() {
            notes.push(canonical::reshaped(base));
        }
        notes.extend(self.unresolved_note(core_query.as_ref().map(query_to_sql).iter()));
        if let Some(kept) = kept_base {
            notes.push(format!(
                "{} keeps its own query and the columns are joined to it on {}, taking it to \
                 hold each row of {} exactly once and each table joined to have one row per key",
                base.table, kept.anchor, kept.table
            ));
        }
        let whole = base.reshapes_rows() || !base.blockers.is_empty();
        let joins_to_add = if let Some(kept) = kept_base {
            let new = kept.joins.iter().filter(|j| !serving.held.contains(*j));
            new.cloned().collect()
        } else if serving.model.is_some() && whole {
            let missing = shapes.iter().filter(|s| !serving.held.contains(&s.text));
            missing.map(|s| s.text.clone()).collect()
        } else {
            serving.joins_added.clone()
        };
        if kept_base.is_none() {
            notes.extend(self.join_hints(serving));
        }
        let mut columns_to_add = serving.lacking.clone();
        let mut sql = core_query.as_ref().map(query_to_sql);
        if let (Some(kept), false) = (kept_base, columns_to_add.is_empty()) {
            let left: Vec<&str> = columns_to_add
                .iter()
                .map(|c| c.expression.as_str())
                .collect();
            notes.push(format!(
                "sql leaves out {}: one row per {} has no place for it",
                left.join(", "),
                kept.anchor
            ));
        } else if !columns_to_add.is_empty() && sql.take().is_some() {
            notes.push("no sql: the columns to add cannot be written into this model here".into());
        }
        let entry = |(name, e): &(String, Expr)| match column_of(e) {
            Some((node, path)) if path_text(path) == WHOLE_ROW => {
                (name.clone(), base.nodes[node].table.clone())
            }
            _ => (name.clone(), naming.text(e)),
        };
        columns_to_add.extend(base.columns[base.existing..].iter().map(entry).map(
            |(name, expression)| ColumnToAdd {
                needed_by: needed.get(&name).into_iter().flatten().cloned().collect(),
                name,
                expression,
            },
        ));
        let out = CoreBase {
            kind: if serving.model.is_some() {
                "existing"
            } else {
                "new"
            },
            table: base.table.clone(),
            grain_table: table.unwrap_or_default(),
            grain,
            filters: base.filters.iter().map(|f| naming.text(f)).collect(),
            reused_columns: base.columns[..base.existing]
                .iter()
                .filter(|(n, _)| needed.contains_key(n))
                .map(entry)
                .map(|(name, expression)| ReusedColumn { name, expression })
                .collect(),
            columns_to_add,
            joins_to_add,
            sql,
            notes,
        };
        (out, consumers)
    }

    fn residual(
        &self,
        m: &Traced<'_>,
        serving: &Serving,
        shapes: &[JoinShape],
        expressions: &BTreeMap<String, (f64, BTreeSet<usize>)>,
        base: &Base,
    ) -> ConsumerResidual {
        let nodes = &m.rel.nodes;
        let text = |e: &Expr| plain_text(e, nodes);
        let naming = Naming::of(nodes);
        let core: BTreeSet<&str> = shapes.iter().map(|s| s.text.as_str()).collect();
        let base_joins: BTreeSet<String> = joins_behind(&base.nodes)
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        let base_naming = Naming::of(&base.nodes);
        let mut defined: BTreeSet<String> = base
            .columns
            .iter()
            .map(|(_, e)| base_naming.text(e))
            .collect();
        if base.nodes.iter().any(|n| n.lineage.is_some()) {
            defined.extend(
                base.columns
                    .iter()
                    .map(|(_, e)| origin_text(e, &base.nodes)),
            );
        }
        let mut filters: Vec<String> = nodes
            .iter()
            .flat_map(|n| n.filters.iter().chain(&n.qualify))
            .chain(&m.rel.filters)
            .chain(&m.rel.having)
            .chain(&m.rel.qualify)
            .map(text)
            .collect();
        filters.retain(|f| {
            !serving
                .base
                .filters
                .iter()
                .any(|b| base_naming.text(b) == *f)
        });
        filters.dedup();
        ConsumerResidual {
            joins: m
                .own
                .joins
                .iter()
                .filter(|j| !base_joins.contains(&j.1) || !core.contains(j.1.as_str()))
                .map(|j| j.1.clone())
                .collect(),
            filters,
            group_by: m.rel.group.iter().flatten().map(text).collect(),
            columns: m
                .rel
                .columns
                .iter()
                .filter(|(_, e)| {
                    let body = below_aggregate(e);
                    if is_column(body) && column_of(body).is_some() {
                        return false;
                    }
                    let t = naming.text(body);
                    !defined.contains(&t) && !expressions.contains_key(&t)
                })
                .map(|(n, _)| n.clone())
                .collect(),
        }
    }

    fn new_name(&self, base: &Base, consumers: impl Iterator<Item = usize>) -> String {
        let mut datasets: BTreeMap<String, usize> = BTreeMap::new();
        for i in consumers {
            let key = &self.models[i].key;
            let dataset = key.rsplit_once('.').map(|(d, _)| d).unwrap_or_default();
            *datasets.entry(dataset.to_string()).or_default() += 1;
        }
        let dataset = datasets
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(d, _)| d)
            .unwrap_or_default();
        let stem = base
            .nodes
            .first()
            // a rollup of a table (`orders#grouped_…`) goes by the table
            .and_then(|n| last_part(&n.table).split('#').next())
            .map(str::to_lowercase)
            .unwrap_or_default();
        let name = |n: usize| {
            let suffix = if n > 1 {
                format!("_{n}")
            } else {
                String::new()
            };
            let last = format!("{stem}_core{suffix}");
            if dataset.is_empty() {
                last
            } else {
                format!("{dataset}.{last}")
            }
        };
        (1..)
            .map(name)
            .find(|k| !self.pipeline.models.contains_key(k))
            .unwrap_or_default()
    }
}

fn fits_use(fits: &BTreeMap<usize, Result<Fit, BTreeSet<String>>>, node: usize) -> bool {
    fits.values()
        .filter_map(|f| f.as_ref().ok())
        .any(|f| f.places(node))
}

/// `table@role.column` as `table.column`.
fn without_roles(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skip = false;
    for c in text.chars() {
        match c {
            '@' => skip = true,
            '.' if skip => {
                skip = false;
                out.push(c);
            }
            _ if skip => {}
            _ => out.push(c),
        }
    }
    out
}

/// The base columns a rewrite reads.
fn core_columns(q: &Query) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut copy = q.clone();
    kumosql_sql::ast::walk_query_exprs_mut(&mut copy, &mut |e| {
        if let Expr::CompoundIdentifier(parts) = e {
            if parts.len() > 1 && parts[0].value == plan::CORE {
                out.insert(parts[1].value.clone());
            }
        }
    });
    out
}

/// Find the models that repeat one core. See the module documentation.
pub fn find_shared_cores(pipeline: &Pipeline, options: &SharedCoreOptions<'_>) -> SharedCoreReport {
    let mut report = SharedCoreReport::default();
    let (renamed, unresolved) = name_unresolved(pipeline);
    let wrappers = detect_thin_wrappers(pipeline);
    let eq = EquivalenceMap::new(options.stand_in_equivalences, pipeline);
    let canonical = |key: &str| canonicalize_source(key, &wrappers, &eq);
    let mut tracer = Tracer::new(pipeline, options.schema, &wrappers, &canonical);
    let mut models: Vec<Traced<'_>> = Vec::new();
    let mut order: Vec<&String> = pipeline.topological_order().iter().collect();
    let listed: BTreeSet<&String> = order.iter().copied().collect();
    order.extend(pipeline.models.keys().filter(|k| !listed.contains(k)));
    for key in order {
        let Some(model) = pipeline.models.get(key) else {
            continue;
        };
        let built = matches!(
            model.kind,
            ModelKind::Table
                | ModelKind::View
                | ModelKind::Incremental
                | ModelKind::MaterializedView
                | ModelKind::Sql
        );
        if !built {
            continue;
        }
        let skip = |report: &mut SharedCoreReport, why: &str| {
            *report.skipped.entry(why.to_string()).or_default() += 1;
        };
        if deadline_passed(options.deadline) {
            report.timed_out = true;
            skip(&mut report, "deadline");
            continue;
        }
        let Some(query) = renamed.get(key).or_else(|| pipeline.model_query(key)) else {
            skip(&mut report, "no_single_query");
            continue;
        };
        let (rel, mut own) = tracer.model(key, query);
        if model.disabled {
            skip(&mut report, "disabled");
            continue;
        }
        for (cte, source) in own.pass_through.drain(..) {
            report.pass_through_ctes.push(PassThroughCte {
                model: key.clone(),
                cte,
                source,
            });
        }
        models.push(Traced {
            key: key.clone(),
            query,
            kind: model.kind,
            rel,
            own,
        });
    }
    models.sort_by(|a, b| a.key.cmp(&b.key));
    report.models_analyzed = models.len();
    report
        .pass_through_ctes
        .sort_by(|a, b| (&a.model, &a.cte).cmp(&(&b.model, &b.cte)));
    report.pass_through_ctes.truncate(MAX_PASS_THROUGH);

    let groups = cluster(&models);
    let preferred = options
        .stand_in_equivalences
        .iter()
        .map(|(_, kept)| {
            let kept = resolve_key(pipeline, kept);
            (canonical(&kept), kept)
        })
        .collect();
    let engine = Engine {
        pipeline,
        wrappers: &wrappers,
        joins: models.iter().map(|_| OnceCell::new()).collect(),
        readers: OnceCell::new(),
        models,
        preferred,
        tracer: RefCell::new(tracer),
        unresolved,
    };
    for members in groups {
        if members.len() < options.min_models.max(2) {
            continue;
        }
        if deadline_passed(options.deadline) {
            report.timed_out = true;
            *report.skipped.entry("cluster_deadline".into()).or_default() += 1;
            continue;
        }
        match engine.plan(&members) {
            Ok(cluster) => report.clusters.extend(cluster),
            Err(why) => *report.skipped.entry(why.to_string()).or_default() += 1,
        }
    }
    rank(&mut report.clusters);
    report
}

/// The queries of models with unresolved Dataform expressions, the name standing for each made the
/// same in every model that writes it and different from every other's: a model numbers its own
/// from zero. A `js` block may give one text another value, so a model with one keeps to itself.
fn name_unresolved(pipeline: &Pipeline) -> (BTreeMap<String, Query>, BTreeMap<String, String>) {
    let mut queries = BTreeMap::new();
    let mut names = BTreeMap::new();
    for (key, model) in &pipeline.models {
        let pairs = model.masked_tokens_pairs();
        let Some(query) = pipeline.model_query(key).filter(|_| !pairs.is_empty()) else {
            continue;
        };
        let own = if model.raw_text.contains("js {") {
            key.as_str()
        } else {
            ""
        };
        let mut sql = query_to_sql(query);
        let mut named = Vec::new();
        for (token, text) in pairs {
            let digest = kumosql_pipeline::sqlutil::digest(&format!("{own}\n{text}"), 8);
            let name = format!("__sqlx_token_{digest}__");
            sql = sql.replace(&token, &name);
            named.push((name, text));
        }
        if let Ok(query) = kumosql_sql::parse_query(&sql) {
            queries.insert(key.clone(), query);
            names.extend(named);
        }
    }
    (queries, names)
}

/// Whether there is something to do with a cluster: an existing model to read, a new base that
/// can be written, or a rewrite that drops joins.
fn is_actionable(cluster: &SharedCoreCluster) -> bool {
    cluster.base.kind == "existing"
        || cluster.base.sql.is_some()
        || cluster.consumers.iter().any(|c| {
            let by_table = |n: &String| n.starts_with(per_table::BY_TABLE);
            c.rewrite_sql.is_some() && !c.notes.iter().any(by_table)
        })
}

/// Actionable clusters first, then most logic removed, then by id.
fn rank(clusters: &mut [SharedCoreCluster]) {
    clusters.sort_by(|a, b| {
        is_actionable(b)
            .cmp(&is_actionable(a))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
mod mirror_tests;
#[cfg(test)]
mod tests;
