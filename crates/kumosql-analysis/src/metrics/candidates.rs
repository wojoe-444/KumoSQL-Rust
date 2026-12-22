//! Candidate discovery: which metrics are probably trying to be the same metric.
//!
//! This is the step a person does by scanning names and descriptions. It reports *candidates*: it
//! never says two metrics have equal values or equal definitions. A pair is scored from four
//! signals and each signal's contribution and evidence is part of the output:
//!
//! * **name**: weighted word overlap of the names after abbreviation expansion, stemming and
//!   unit-family unification (`refund_rate`, `pct_refunded` and `refund_pct` are one name). Words
//!   that only say what kind of number it is (`count`, `total`, `rate`, `daily`, ...) weigh
//!   [`names::GENERIC_WEIGHT`], so `order_count` and `session_count` do not match on `count`.
//!   Names that say different kinds of number (a rate and a count) are halved.
//! * **description**: overlap of the content words of the column descriptions.
//! * **meaning**: from the [`MetricDefinition`]: shared source columns, the same aggregate family,
//!   and for ratios the shared numerator and denominator sources.
//! * **consumers**: shared readers (downstream models; dashboards or other assets of the caller).
//!
//! Only independently computed metrics are compared. A column that is a plain copy of an upstream
//! column (`passthrough_of`, followed transitively) is the same metric as its origin, so it is
//! excluded, reported with its origin, and its readers count as readers of the origin.
//!
//! Pairs are found by blocking, never all-pairs: two metrics are compared only when they share a
//! word of their names (not a generic one), the whole word set of their names, or a source table.
//!
//! See `docs/metric-consistency.md`.

mod cluster;
mod names;
mod signals;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use kumosql_pipeline::Pipeline;

use super::{metric_definitions, ColumnRef, MetricDefinition, MetricDefinitionOptions};

pub use names::{split_words, stem, BUILTIN_ABBREVIATIONS, GENERIC_WEIGHT};

/// A stable identifier for something that can be compared as a metric: a warehouse column, or a
/// field of another kind of asset (a BI calculated field, a semantic-layer measure).
///
/// Ordering and JSON are by kind, then fields, so output is the same whatever order the inputs
/// arrive in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MetricId {
    /// An output column of a model (`model` is the model key).
    Column { model: String, column: String },
    /// A field of a non-warehouse asset: the asset (a workbook, a dashboard file), the container
    /// inside it (a sheet, a data source, a table) and the field.
    External {
        asset: String,
        container: String,
        field: String,
    },
}

impl MetricId {
    pub fn column(model: impl Into<String>, column: impl Into<String>) -> Self {
        MetricId::Column {
            model: model.into(),
            column: column.into(),
        }
    }

    /// The place the metric lives in: a model, or `asset/container`. Two metrics of one place are
    /// not compared unless [`MetricCandidateOptions::compare_within_container`] is set.
    pub fn container(&self) -> String {
        match self {
            MetricId::Column { model, .. } => model.clone(),
            MetricId::External {
                asset, container, ..
            } => format!("{asset}/{container}"),
        }
    }

    /// A readable, unique text for the id.
    pub fn key(&self) -> String {
        match self {
            MetricId::Column { model, column } => format!("column:{model}.{column}"),
            MetricId::External {
                asset,
                container,
                field,
            } => format!("external:{asset}/{container}/{field}"),
        }
    }
}

impl From<&ColumnRef> for MetricId {
    fn from(r: &ColumnRef) -> Self {
        MetricId::column(&r.model, &r.column)
    }
}

/// One metric that can take part in clustering.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricCandidateInput {
    pub id: MetricId,
    /// The column name or the caption.
    pub name: String,
    pub description: Option<String>,
    /// What the metric is. For a metric that is not a warehouse column, a definition with only the
    /// known parts filled in (`aggregate`, `measure.sources`, `ratio`) is enough.
    pub definition: MetricDefinition,
    /// The ids of what reads the metric: downstream models, dashboards, assets. Any stable text.
    pub consumers: Vec<String>,
}

/// Which models' columns are candidates. Every non-empty list must match (so a model that is in a
/// folder and has a tag is selected by `--folder` plus `--tag` only if both hold); a list matches
/// when any of its entries does. An empty selection selects every model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricSelection {
    /// Globs (`*`, `?`, case-insensitive) matched against the model key (`project.schema.name`),
    /// `schema.name` and the name.
    #[serde(default)]
    pub models: Vec<String>,
    /// Model tags (case-insensitive).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Project-relative folders (forward slashes): a model whose file is inside any of them.
    #[serde(default)]
    pub folders: Vec<String>,
}

impl MetricSelection {
    /// Whether nothing narrows the selection: every model is in it.
    pub fn is_empty(&self) -> bool {
        let Self {
            models,
            tags,
            folders,
        } = self;
        models.is_empty() && tags.is_empty() && folders.is_empty()
    }

    /// Whether the selection includes the model with this key.
    pub fn selects(&self, key: &str, model: &kumosql_pipeline::Model) -> bool {
        selected(model, key, self)
    }
}

/// How much each signal counts toward a pair's score. The weights add to 1 by default, so a pair
/// matched by name alone reaches at most `name` (`0.40`): it can appear as a candidate pair at the
/// default `pair_threshold`, but needs at least one confirming signal to survive splitting inside a
/// multi-member cluster at the default `split_threshold` (`0.50`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SignalWeights {
    pub name: f64,
    pub description: f64,
    pub meaning: f64,
    pub consumers: f64,
}

impl Default for SignalWeights {
    fn default() -> Self {
        SignalWeights {
            name: 0.40,
            description: 0.15,
            meaning: 0.35,
            consumers: 0.10,
        }
    }
}

/// The default [`MetricCandidateOptions::pair_threshold`].
pub const DEFAULT_PAIR_THRESHOLD: f64 = 0.40;
/// The default [`MetricCandidateOptions::split_threshold`].
pub const DEFAULT_SPLIT_THRESHOLD: f64 = 0.50;

#[derive(Debug, Clone)]
pub struct MetricCandidateOptions {
    pub selection: MetricSelection,
    /// A pair at or above this score is a candidate pair.
    pub pair_threshold: f64,
    /// Within a group of candidate pairs of three or more metrics, a pair below this score is a
    /// weak link: see the clustering rule in `docs/metric-consistency.md`. At least
    /// `pair_threshold`.
    pub split_threshold: f64,
    pub weights: SignalWeights,
    /// Abbreviations merged over the built-in list (`cnt`, `amt`, `pct`, `qty`, `num`, `avg`,
    /// `cust`); an entry for a built-in key replaces it.
    pub abbreviations: BTreeMap<String, String>,
    /// A cluster larger than this is split further, at ever higher score cutoffs.
    pub max_cluster_size: usize,
    /// A block (metrics sharing a name word, name or source table) with more members than this is
    /// not compared pairwise; it is listed in `stats.oversized_blocks`, and its members are still
    /// compared through any other block they share.
    pub max_block_size: usize,
    /// A raw signal score (0 to 1) at or above this counts as evidence beyond the name.
    pub evidence_floor: f64,
    /// Compare two metrics of the same model (or asset container). Off by default: metrics next to
    /// each other in one model are rarely competing definitions.
    pub compare_within_container: bool,
    /// What the definitions may assume about keys (see [`MetricDefinitionOptions`]).
    pub definitions: MetricDefinitionOptions,
}

impl Default for MetricCandidateOptions {
    fn default() -> Self {
        MetricCandidateOptions {
            selection: MetricSelection::default(),
            pair_threshold: DEFAULT_PAIR_THRESHOLD,
            split_threshold: DEFAULT_SPLIT_THRESHOLD,
            weights: SignalWeights::default(),
            abbreviations: BTreeMap::new(),
            max_cluster_size: 25,
            max_block_size: 400,
            evidence_floor: 0.15,
            compare_within_container: false,
            definitions: MetricDefinitionOptions::default(),
        }
    }
}

impl MetricCandidateOptions {
    /// An error text when a threshold or weight is not a finite number in range.
    pub fn validate(&self) -> Result<(), String> {
        for (what, v) in [
            ("pair threshold", self.pair_threshold),
            ("split threshold", self.split_threshold),
            ("evidence floor", self.evidence_floor),
        ] {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                return Err(format!("the {what} must be a number from 0 to 1"));
            }
        }
        if self.split_threshold < self.pair_threshold {
            return Err("the split threshold must not be below the pair threshold".into());
        }
        let w = &self.weights;
        for (what, v) in [
            ("name", w.name),
            ("description", w.description),
            ("meaning", w.meaning),
            ("consumers", w.consumers),
        ] {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("the {what} weight must be a number not below 0"));
            }
        }
        for (k, v) in &self.abbreviations {
            if names::split_words(k).len() != 1 || names::split_words(v).is_empty() {
                return Err(format!(
                    "the abbreviation `{k}` must be one word and expand to words"
                ));
            }
        }
        Ok(())
    }
}

/// What kind of evidence backs a pair or a cluster. `NameOnly` ranks below `MeaningBacked`
/// everywhere. Neither label says the metrics are equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateLabel {
    /// Sorted first.
    MeaningBacked,
    /// The names are alike and nothing else (meaning, description, consumers) supports it.
    NameOnly,
}

/// One signal of a pair: its raw score (0 to 1), its weight and what it contributed to the score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Signal<E> {
    pub score: f64,
    pub weight: f64,
    pub contribution: f64,
    pub evidence: E,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NameEvidence {
    /// The canonical words of each name.
    pub words_a: Vec<String>,
    pub words_b: Vec<String>,
    /// The canonical words both names have.
    pub matched: Vec<String>,
    /// Both names carry a word of the unit family (`percent`, `pct`, `rate`, `ratio`).
    pub shared_unit_family: bool,
    /// The names say different kinds of number (`ratio`, `count`, `amount`, `average`): the name
    /// score was halved.
    pub kind_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DescriptionEvidence {
    /// Both metrics have a description.
    pub available: bool,
    /// The content words both descriptions have (at least two are needed for a score).
    pub matched: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeaningEvidence {
    /// The source columns both read (`col:...` meanings), in the aggregate or its condition.
    pub shared_source_columns: Vec<String>,
    /// The tables both read from (any column of the definition, row scope and grain included).
    pub shared_source_tables: Vec<String>,
    pub aggregate_family_a: Option<String>,
    pub aggregate_family_b: Option<String>,
    pub same_aggregate_family: bool,
    /// For two ratios: the source columns both numerators / both denominators read.
    pub shared_numerator_sources: Vec<String>,
    pub shared_denominator_sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsumerEvidence {
    pub shared: Vec<String>,
    pub consumers_a: usize,
    pub consumers_b: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalBreakdown {
    pub name: Signal<NameEvidence>,
    pub description: Signal<DescriptionEvidence>,
    pub meaning: Signal<MeaningEvidence>,
    pub consumers: Signal<ConsumerEvidence>,
}

/// Two metrics that are probably trying to be the same metric. Not a claim of equality.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidatePair {
    /// `a` sorts before `b`.
    pub a: MetricId,
    pub b: MetricId,
    /// The sum of the four contributions, from 0 to the sum of the weights (1 by default).
    pub score: f64,
    pub label: CandidateLabel,
    pub signals: SignalBreakdown,
}

/// A group of metrics that are probably the same metric, every member linked to the others by
/// candidate pairs. Not a claim of equality.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricCluster {
    /// `mc-` and the first 12 hex digits of the SHA-256 of the member keys: the same members give
    /// the same id.
    pub id: String,
    /// Sorted.
    pub members: Vec<MetricId>,
    /// Every candidate pair between members, best first.
    pub pairs: Vec<CandidatePair>,
    /// `meaning_backed` when at least one pair has evidence beyond the name.
    pub label: CandidateLabel,
    /// The mean score of the pairs.
    pub score: f64,
    /// The cluster is still larger than `max_cluster_size` after every split.
    pub oversized: bool,
}

/// A pass-through copy left out of the comparison, with the metric it copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedPassthrough {
    pub id: MetricId,
    /// Where the chain of copies ends.
    pub origin: MetricId,
    /// The origin is one of the compared metrics (it may be outside the selection, or not a
    /// metric).
    pub origin_compared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OversizedBlock {
    pub key: String,
    pub size: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateStats {
    /// Metrics given to the comparison (before pass-throughs are excluded).
    pub inputs: usize,
    /// Output columns skipped because they are not aggregated or divided (row-level values).
    pub not_metrics: usize,
    /// Metrics actually compared (inputs minus pass-throughs).
    pub compared_metrics: usize,
    /// Distinct pairs scored. Far below `compared_metrics` choose 2 on a real project.
    pub compared_pairs: usize,
    /// Blocks with at least two members.
    pub blocks: usize,
    pub oversized_blocks: Vec<OversizedBlock>,
    /// Pairs at or above the pair threshold.
    pub candidate_pairs: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricCandidates {
    /// `meaning_backed` clusters first, each group by score (best first), then id.
    pub clusters: Vec<MetricCluster>,
    /// Candidate pairs that ended up in no cluster because they only hang together through weak
    /// links (below the split threshold) to a stronger group. Same order as cluster pairs.
    pub weak_pairs: Vec<CandidatePair>,
    pub excluded_passthroughs: Vec<ExcludedPassthrough>,
    pub stats: CandidateStats,
}

/// The candidate clusters of every output column of the pipeline (or the selected models).
///
/// Builds a [`MetricCandidateInput`] for each aggregated or divided output column from its
/// [`MetricDefinition`], the declared column description (SQLX `columns:` blocks and docs) and
/// the models that read the column, then calls [`cluster_metrics`]. Readers are the models whose
/// queries read the column anywhere (select, filter, join, grouping), other than its own model.
pub fn metric_candidates(
    pipeline: &Pipeline,
    options: &MetricCandidateOptions,
) -> MetricCandidates {
    let (inputs, not_metrics) = metric_candidate_inputs(pipeline, options);
    let mut result = cluster_metrics(&inputs, options);
    result.stats.not_metrics = not_metrics;
    result
}

/// The metrics [`metric_candidates`] clusters: one input per aggregated or divided output column
/// of the selected models, with its description and readers, and the number of output columns
/// skipped because they are row-level values. Callers add metrics of other kinds (BI fields) and
/// call [`cluster_metrics`] on the union.
pub fn metric_candidate_inputs(
    pipeline: &Pipeline,
    options: &MetricCandidateOptions,
) -> (Vec<MetricCandidateInput>, usize) {
    let definitions = metric_definitions(pipeline, &options.definitions);
    let mut readers: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for (model, columns) in pipeline.consumed_columns() {
        for column in columns {
            if &column.table != model {
                readers
                    .entry((column.table.clone(), column.column.to_lowercase()))
                    .or_default()
                    .insert(model.clone());
            }
        }
    }
    let by_ref: BTreeMap<(String, String), usize> = definitions
        .iter()
        .enumerate()
        .map(|(i, d)| ((d.model.clone(), d.column.to_lowercase()), i))
        .collect();
    let is_metric = |d: &MetricDefinition| d.aggregate.is_some() || d.ratio.is_some();

    // The readers of a copy are readers of the metric it copies, wherever the copy lives.
    let mut copy_readers: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for (i, d) in definitions.iter().enumerate() {
        if d.passthrough_of.is_none() {
            continue;
        }
        let mut root = i;
        let mut seen = BTreeSet::from([i]);
        while let Some(up) = definitions[root].passthrough_of.as_ref() {
            let Some(&next) = by_ref.get(&(up.model.clone(), up.column.to_lowercase())) else {
                break;
            };
            if !seen.insert(next) {
                break;
            }
            root = next;
        }
        if root != i {
            if let Some(r) = readers.get(&(d.model.clone(), d.column.to_lowercase())) {
                copy_readers
                    .entry(root)
                    .or_default()
                    .extend(r.iter().cloned());
            }
        }
    }

    let mut inputs = Vec::new();
    let mut not_metrics = 0;
    for (i, d) in definitions.iter().enumerate() {
        let Some(model) = pipeline.models.get(&d.model) else {
            continue;
        };
        if !selected(model, &d.model, &options.selection) {
            continue;
        }
        if !is_metric(d) {
            not_metrics += 1;
            continue;
        }
        let mut consumers: BTreeSet<String> = readers
            .get(&(d.model.clone(), d.column.to_lowercase()))
            .cloned()
            .unwrap_or_default();
        if let Some(extra) = copy_readers.get(&i) {
            consumers.extend(extra.iter().cloned());
        }
        inputs.push(MetricCandidateInput {
            id: MetricId::column(&d.model, &d.column),
            name: d.column.clone(),
            description: column_description(pipeline, &d.model, &d.column),
            definition: d.clone(),
            consumers: consumers.into_iter().collect(),
        });
    }
    (inputs, not_metrics)
}

/// Cluster metrics given as inputs: see the module documentation. The result is the same for any
/// order of `inputs`. Options that are not valid (see [`MetricCandidateOptions::validate`]) are
/// replaced by their defaults.
pub fn cluster_metrics(
    inputs: &[MetricCandidateInput],
    options: &MetricCandidateOptions,
) -> MetricCandidates {
    cluster::run(inputs, options)
}

fn column_description(pipeline: &Pipeline, model: &str, column: &str) -> Option<String> {
    let find = |docs: &kumosql_pipeline::ColumnDocs| {
        docs.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(column))
            .and_then(|(_, attrs)| attrs.get("description"))
            .filter(|d| !d.trim().is_empty())
            .cloned()
    };
    pipeline.column_docs.get(model).and_then(find).or_else(|| {
        pipeline
            .models
            .get(model)
            .and_then(|m| find(&m.columns_doc))
    })
}

fn selected(model: &kumosql_pipeline::Model, key: &str, selection: &MetricSelection) -> bool {
    let globs_ok = selection.models.is_empty() || {
        let name = model.name.to_lowercase();
        let key = key.to_lowercase();
        let schema_name = key
            .rsplitn(3, '.')
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(".");
        selection.models.iter().any(|g| {
            let g = g.trim().to_lowercase();
            glob(&g, &key) || glob(&g, &schema_name) || glob(&g, &name)
        })
    };
    let tags_ok = selection.tags.is_empty()
        || selection
            .tags
            .iter()
            .any(|t| model.tags.iter().any(|m| m.eq_ignore_ascii_case(t.trim())));
    let folders_ok = selection.folders.is_empty()
        || model.path.as_deref().is_some_and(|p| {
            let p = p.replace('\\', "/").to_lowercase();
            selection.folders.iter().any(|f| {
                let f = f.trim().replace('\\', "/").trim_matches('/').to_lowercase();
                !f.is_empty() && (p == f || p.starts_with(&format!("{f}/")))
            })
        });
    globs_ok && tags_ok && folders_ok
}

/// `*` (any run) and `?` (one character), over lower-case text.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn globs() {
        assert!(glob("stg_*", "stg_orders"));
        assert!(glob("*orders", "stg_orders"));
        assert!(glob("a?c", "abc"));
        assert!(glob("*", ""));
        assert!(!glob("stg_*", "orders"));
        assert!(glob("proj.core.*", "proj.core.orders"));
    }
}
