//! A decomposable untangling score for a pipeline, a before/after diff, and upstream usage rollup.
//!
//! [`score_pipeline`] turns a [`Pipeline`] into an [`UntangleReport`]: one number to drive down
//! (`total_score`, lower is better) while refactoring a large warehouse into small core units and
//! generated reporting cubes, together with every component it is made of, a per-model breakdown,
//! the largest offenders, the highest-leverage consolidation targets and every model that could
//! not be scored, with the reason. [`diff_untangle`] compares two reports and says whether a
//! change improved, kept or regressed the score. `docs/untangle-score.md` explains the model in
//! full; in short, every model `m` (a table, view, incremental table, materialized view or plain
//! SQL file) costs
//!
//! ```text
//! cost(m) = multiplier(m) * (curve(c_m) + overhead + duplicated_logic(m) + wrapper_tax(m) + unknown(m))
//!         + tangle(m)
//! curve(c) = c + max(0, c - clean_ceiling) ^ exponent
//! ```
//!
//! * `c_m` is the structural complexity of the model's query ([`kumosql_sql::complexity`]). The
//!   curve is convex with `curve(0) = 0`, so it is superadditive: folding two medium models into
//!   one query costs more than keeping them apart, while the fixed per-table `overhead` makes a
//!   trivial table that could be folded away cost more than folding it.
//! * `duplicated_logic` charges redundant copies, found by the existing detectors: exact and near
//!   duplicate SELECTs ([`crate::duplicates`]), the same CASE ladder or crosswalk mapping in
//!   several models ([`crate::expression_search`]), the same set of tables joined in several
//!   models, and the same source table scanned directly by many models
//!   ([`crate::repeated_work`]). Each finding's mass is shared by the models that hold a copy, so
//!   extracting it into one shared core model removes it.
//! * `wrapper_tax` is charged to a `reshape_only` model
//!   ([`kumosql_pipeline::transform_summary`]) that wraps another model: a rename/cast layer
//!   between core tables and their consumers. A reshape-only model directly over sources is the
//!   usual staging layer and is not taxed.
//! * `multiplier` is `hand_maintained_multiplier` (default `1.0`), or `generated_multiplier`
//!   (default `0.05`) for models the options mark as generated or declarative (by path pattern,
//!   Dataform tag or table), so moving a bespoke report into a generated cube lowers the score.
//! * `tangle` (not scaled by the multiplier: the shape of the graph does not get cheaper when a
//!   model is generated) charges layer violations (a mart reading a mart, or any backward edge
//!   such as staging reading core), chains deeper than `max_clean_depth`, and diamonds: an
//!   upstream table that reaches the model along several paths, charged more when the paths
//!   filter rows differently.
//! * `unknown` is a declared charge for a model whose SQL could not be read, so a hillclimb cannot
//!   lower the score by making a model unreadable. Every such model is listed with its reason.
//!
//! **Usage.** [`UsageTable`] holds flat, caller-supplied per-table usage ([`parse_usage_csv`],
//! [`parse_usage_json`]); [`propagate_usage`] rolls each table's direct usage up to every table
//! upstream of it, counting every distinct downstream consumer once however many paths reach it
//! (or, with [`Attribution::SplitAmongParents`], splitting a consumer's usage evenly over the
//! tables it reads). Cycles are safe in both modes. With usage in the options the report carries
//! the rollup, a `usage_weighted_score` and the models nothing downstream uses.
//!
//! Everything is offline, read-only and deterministic: maps are ordered, lists are sorted and
//! every number is rounded to three decimals. Reports carry table keys, counts and fingerprints,
//! never SQL text or literal values, and errors name rows and columns, never cell contents.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kumosql_pipeline::sqlutil::{digest16, select_sites, SelectSite};
use kumosql_pipeline::{transform_summary, Model, ModelKind, Pipeline};
use kumosql_sql::ast::TableFactor;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::duplicates;
use crate::expression_search;
use crate::repeated_work::{self, RepeatOptions};
use crate::shared_logic::{self, SharedLogicOptions};

/// The report format tag.
pub const FORMAT: &str = "kumosql.untangle/1";
/// The diff format tag.
pub const DIFF_FORMAT: &str = "kumosql.untangle-diff/1";

fn round3(x: f64) -> f64 {
    let r = (x * 1000.0).round() / 1000.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn clean(x: f64, fallback: f64) -> f64 {
    if x.is_finite() && x >= 0.0 {
        x
    } else {
        fallback
    }
}

// ============================================================================ options

/// The superlinear per-model complexity curve: `c + max(0, c - clean_ceiling) ^ exponent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComplexityCurve {
    /// Applied above `clean_ceiling`; values below `1.0` are read as `1.0` (the curve must stay
    /// convex). Default `1.5`.
    pub exponent: f64,
    /// The complexity a clean unit may have before the superlinear part starts. Default `10.0`
    /// (the end of the `low` band of [`kumosql_sql::complexity`]).
    pub clean_ceiling: f64,
}

impl Default for ComplexityCurve {
    fn default() -> Self {
        ComplexityCurve {
            exponent: 1.5,
            clean_ceiling: 10.0,
        }
    }
}

impl ComplexityCurve {
    /// The cost of a model of structural complexity `c`.
    pub fn cost(&self, c: f64) -> f64 {
        let c = clean(c, 0.0);
        let exponent = if self.exponent.is_finite() {
            self.exponent.max(1.0)
        } else {
            1.5
        };
        let excess = (c - clean(self.clean_ceiling, 10.0)).max(0.0);
        c + excess.powf(exponent)
    }
}

/// Weights of the duplicated-logic component (points per unit of redundant logic).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DuplicationWeights {
    /// SELECTs smaller than this many syntax nodes are not compared. Default `12`.
    pub min_nodes: usize,
    /// Near-duplicate similarity threshold. Default `0.7`.
    pub near_threshold: f64,
    /// Per syntax node of each redundant exact copy. Default `0.25`.
    pub exact_node_weight: f64,
    /// Per syntax node (times similarity) of each near-duplicate variant beyond the first.
    /// Default `0.15`.
    pub near_node_weight: f64,
    /// Per branch (the default counts as one) of a CASE ladder repeated in another model.
    /// Default `1.0`.
    pub ladder_branch_weight: f64,
    /// Per joined table beyond the first, for each further model that joins the same tables.
    /// Default `2.0` (a join's weight in the complexity score).
    pub join_shape_weight: f64,
    /// Per further model that scans the same source table directly. Default `0.5`.
    pub source_scan_weight: f64,
    /// A source scanned directly by at least this many models is charged. Default `3`.
    pub min_scan_readers: usize,
    /// Look up how many downstream consumers each SELECT consolidation affects
    /// ([`crate::shared_logic`], unverified). Default `true`.
    pub shared_logic_consumers: bool,
}

impl Default for DuplicationWeights {
    fn default() -> Self {
        DuplicationWeights {
            min_nodes: 12,
            near_threshold: 0.7,
            exact_node_weight: 0.25,
            near_node_weight: 0.15,
            ladder_branch_weight: 1.0,
            join_shape_weight: 2.0,
            source_scan_weight: 0.5,
            min_scan_readers: 3,
            shared_logic_consumers: true,
        }
    }
}

/// Weights of the DAG tangle component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TangleWeights {
    /// Per layer violation (a mart reading a mart, or a backward edge). Default `4.0`.
    pub layer_violation: f64,
    /// Chains of models up to this long are clean (source -> staging -> core -> mart is 3 models;
    /// the default `4` leaves room for one intermediate model).
    pub max_clean_depth: usize,
    /// Per level of a model beyond `max_clean_depth`. Default `2.0`.
    pub excess_depth: f64,
    /// Per diamond whose paths filter rows alike. Default `1.0`.
    pub diamond: f64,
    /// Per diamond whose paths filter rows differently. Default `3.0`.
    pub filtered_diamond: f64,
}

impl Default for TangleWeights {
    fn default() -> Self {
        TangleWeights {
            layer_violation: 4.0,
            max_clean_depth: 4,
            excess_depth: 2.0,
            diamond: 1.0,
            filtered_diamond: 3.0,
        }
    }
}

/// Which models are generated or declarative (a reporting cube built from a spec rather than
/// hand-written SQL). A model matching any rule is generated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneratedModels {
    /// Patterns matched against the project-relative file path (forward slashes). A pattern
    /// without `*` matches as a prefix (`definitions/cubes/`); with `*` it must match the whole
    /// path, `*` matching within one folder and `**` across folders.
    pub path_patterns: Vec<String>,
    /// Dataform tags (exact match).
    pub tags: Vec<String>,
    /// Tables, by key or any name [`Pipeline::resolve`] accepts.
    pub tables: Vec<String>,
}

/// A model's layer in a staging -> core -> mart architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    /// A table the project reads but does not build.
    Source,
    Staging,
    Core,
    Mart,
    /// No rule matched: no layer rule is checked for it.
    Unclassified,
}

impl Layer {
    fn rank(self) -> Option<u8> {
        match self {
            Layer::Source => Some(0),
            Layer::Staging => Some(1),
            Layer::Core => Some(2),
            Layer::Mart => Some(3),
            Layer::Unclassified => None,
        }
    }
}

/// How models are placed in layers. The first rule that matches wins, in field order; with
/// `conventions` on, common name prefixes and folder or dataset names are tried last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerRules {
    /// Tables, by key or any name [`Pipeline::resolve`] accepts.
    pub tables: BTreeMap<String, Layer>,
    /// Dataform tags.
    pub tags: BTreeMap<String, Layer>,
    /// File path patterns (as in [`GeneratedModels::path_patterns`]).
    pub path_patterns: BTreeMap<String, Layer>,
    /// Lower-case table name prefixes (`rpt_`).
    pub name_prefixes: BTreeMap<String, Layer>,
    /// Datasets (schemas), lower case.
    pub schemas: BTreeMap<String, Layer>,
    /// Try the built-in conventions (`stg_`, `int_`/`dim_`/`fct_`, `mart_`/`rpt_`/`agg_`, and
    /// folders or datasets named `staging`, `core`, `intermediate`, `marts`, `reporting`).
    /// Default `true`.
    pub conventions: bool,
}

impl Default for LayerRules {
    fn default() -> Self {
        LayerRules {
            tables: BTreeMap::new(),
            tags: BTreeMap::new(),
            path_patterns: BTreeMap::new(),
            name_prefixes: BTreeMap::new(),
            schemas: BTreeMap::new(),
            conventions: true,
        }
    }
}

/// How downstream usage is credited to upstream tables.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    /// Every table is credited the full direct usage of each distinct table downstream of it,
    /// once, however many paths lead there (diamond-safe; totals overlap between tables).
    #[default]
    DistinctConsumers,
    /// A table's usage (direct plus what it was credited) is split evenly over the tables it
    /// reads, so each consumer's usage is shared out rather than repeated (conserved down every
    /// level). Reads inside a cycle are ignored.
    SplitAmongParents,
}

/// Weights that turn usage counts into one demand number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageWeights {
    pub query_count: f64,
    pub report_views: f64,
    pub dashboard_views: f64,
}

impl Default for UsageWeights {
    fn default() -> Self {
        UsageWeights {
            query_count: 1.0,
            report_views: 1.0,
            dashboard_views: 1.0,
        }
    }
}

/// Options of [`propagate_usage`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageOptions {
    pub attribution: Attribution,
    pub weights: UsageWeights,
}

/// Options of [`score_pipeline`]. Every field has a default; negative or non-finite weights read
/// as their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UntangleOptions {
    pub complexity: ComplexityCurve,
    /// Fixed cost of every scored table. Default `2.0`.
    pub table_overhead: f64,
    /// Complexity charged for a model whose SQL could not be read. Default `10.0`.
    pub unknown_complexity: f64,
    pub duplication: DuplicationWeights,
    /// Charged to a reshape-only model that wraps another model. Default `3.0`.
    pub wrapper_tax: f64,
    pub generated: GeneratedModels,
    /// Maintenance multiplier of generated models. Default `0.05`.
    pub generated_multiplier: f64,
    /// Maintenance multiplier of hand-maintained models. Default `1.0`.
    pub hand_maintained_multiplier: f64,
    pub layers: LayerRules,
    pub tangle: TangleWeights,
    /// Caller-supplied usage; when set the report carries the rollup and a usage-weighted score.
    pub usage: Option<UsageTable>,
    pub usage_options: UsageOptions,
    /// Length of `top_offenders` and `consolidation_targets`. Default `20`.
    pub top_n: usize,
}

impl Default for UntangleOptions {
    fn default() -> Self {
        UntangleOptions {
            complexity: ComplexityCurve::default(),
            table_overhead: 2.0,
            unknown_complexity: 10.0,
            duplication: DuplicationWeights::default(),
            wrapper_tax: 3.0,
            generated: GeneratedModels::default(),
            generated_multiplier: 0.05,
            hand_maintained_multiplier: 1.0,
            layers: LayerRules::default(),
            tangle: TangleWeights::default(),
            usage: None,
            usage_options: UsageOptions::default(),
            top_n: 20,
        }
    }
}

// ============================================================================ report

/// Whether a model is maintained by hand or generated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Maintenance {
    HandMaintained,
    Generated,
}

/// The score split into its components (each already scaled by the maintenance multiplier,
/// except `tangle`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComponentScores {
    pub complexity: f64,
    pub table_overhead: f64,
    pub duplicated_logic: f64,
    pub wrapper_tax: f64,
    pub tangle: f64,
    pub unknown: f64,
}

impl ComponentScores {
    fn total(&self) -> f64 {
        self.complexity
            + self.table_overhead
            + self.duplicated_logic
            + self.wrapper_tax
            + self.tangle
            + self.unknown
    }

    fn add(&mut self, other: &ComponentScores) {
        self.complexity += other.complexity;
        self.table_overhead += other.table_overhead;
        self.duplicated_logic += other.duplicated_logic;
        self.wrapper_tax += other.wrapper_tax;
        self.tangle += other.tangle;
        self.unknown += other.unknown;
    }

    fn rounded(&self) -> ComponentScores {
        ComponentScores {
            complexity: round3(self.complexity),
            table_overhead: round3(self.table_overhead),
            duplicated_logic: round3(self.duplicated_logic),
            wrapper_tax: round3(self.wrapper_tax),
            tangle: round3(self.tangle),
            unknown: round3(self.unknown),
        }
    }

    fn named(&self) -> [(&'static str, f64); 6] {
        [
            ("complexity", self.complexity),
            ("table_overhead", self.table_overhead),
            ("duplicated_logic", self.duplicated_logic),
            ("wrapper_tax", self.wrapper_tax),
            ("tangle", self.tangle),
            ("unknown", self.unknown),
        ]
    }
}

/// The duplicated-logic component by detector (scaled by the maintenance multiplier).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DuplicationBreakdown {
    pub exact_duplicates: f64,
    pub near_duplicates: f64,
    pub repeated_case_ladders: f64,
    pub repeated_join_shapes: f64,
    pub repeated_source_scans: f64,
}

impl DuplicationBreakdown {
    fn total(&self) -> f64 {
        self.exact_duplicates
            + self.near_duplicates
            + self.repeated_case_ladders
            + self.repeated_join_shapes
            + self.repeated_source_scans
    }

    fn add(&mut self, other: &DuplicationBreakdown) {
        self.exact_duplicates += other.exact_duplicates;
        self.near_duplicates += other.near_duplicates;
        self.repeated_case_ladders += other.repeated_case_ladders;
        self.repeated_join_shapes += other.repeated_join_shapes;
        self.repeated_source_scans += other.repeated_source_scans;
    }

    fn scaled(&self, k: f64) -> DuplicationBreakdown {
        DuplicationBreakdown {
            exact_duplicates: self.exact_duplicates * k,
            near_duplicates: self.near_duplicates * k,
            repeated_case_ladders: self.repeated_case_ladders * k,
            repeated_join_shapes: self.repeated_join_shapes * k,
            repeated_source_scans: self.repeated_source_scans * k,
        }
    }

    fn rounded(&self) -> DuplicationBreakdown {
        self.scaled(1.0).map(round3)
    }

    fn map(self, f: fn(f64) -> f64) -> DuplicationBreakdown {
        DuplicationBreakdown {
            exact_duplicates: f(self.exact_duplicates),
            near_duplicates: f(self.near_duplicates),
            repeated_case_ladders: f(self.repeated_case_ladders),
            repeated_join_shapes: f(self.repeated_join_shapes),
            repeated_source_scans: f(self.repeated_source_scans),
        }
    }

    fn named(&self) -> [(&'static str, f64); 5] {
        [
            ("exact_duplicates", self.exact_duplicates),
            ("near_duplicates", self.near_duplicates),
            ("repeated_case_ladders", self.repeated_case_ladders),
            ("repeated_join_shapes", self.repeated_join_shapes),
            ("repeated_source_scans", self.repeated_source_scans),
        ]
    }
}

/// The tangle component by cause.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TangleBreakdown {
    pub layer_violations: f64,
    pub excess_depth: f64,
    pub diamonds: f64,
}

impl TangleBreakdown {
    fn total(&self) -> f64 {
        self.layer_violations + self.excess_depth + self.diamonds
    }

    fn add(&mut self, other: &TangleBreakdown) {
        self.layer_violations += other.layer_violations;
        self.excess_depth += other.excess_depth;
        self.diamonds += other.diamonds;
    }

    fn rounded(&self) -> TangleBreakdown {
        TangleBreakdown {
            layer_violations: round3(self.layer_violations),
            excess_depth: round3(self.excess_depth),
            diamonds: round3(self.diamonds),
        }
    }

    fn named(&self) -> [(&'static str, f64); 3] {
        [
            ("layer_violations", self.layer_violations),
            ("excess_depth", self.excess_depth),
            ("diamonds", self.diamonds),
        ]
    }
}

/// Counts behind the score (unweighted).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RawMetrics {
    pub models_scored: usize,
    pub hand_maintained_models: usize,
    pub generated_models: usize,
    pub unknown_models: usize,
    /// The sum of every readable model's structural complexity.
    pub structural_complexity: f64,
    /// The largest single model complexity.
    pub max_model_complexity: f64,
    /// Models above the clean ceiling.
    pub models_above_ceiling: usize,
    pub exact_duplicate_groups: usize,
    pub near_duplicate_clusters: usize,
    pub repeated_case_ladders: usize,
    pub repeated_join_shapes: usize,
    pub repeated_source_scans: usize,
    pub reshape_only_wrappers: usize,
    pub layer_violations: usize,
    pub diamonds: usize,
    pub filtered_diamonds: usize,
    pub max_depth: usize,
    pub models_on_cycles: usize,
}

/// One model's score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelScore {
    pub model: String,
    pub kind: String,
    pub layer: Layer,
    pub maintenance: Maintenance,
    /// Why the model counts as generated: `path`, `tag` or `table`.
    pub generated_by: Option<String>,
    pub multiplier: f64,
    /// Structural complexity ([`kumosql_sql::complexity`]); `None` when unreadable.
    pub structural_complexity: Option<f64>,
    /// Complexity above the clean ceiling.
    pub excess_complexity: f64,
    pub reshape_only: bool,
    pub wraps_model: bool,
    /// Longest chain of models ending here (a model reading only sources is 1).
    pub depth: usize,
    pub components: ComponentScores,
    pub duplication: DuplicationBreakdown,
    pub tangle: TangleBreakdown,
    pub total: f64,
    /// `1 + ln(1 + demand)` when usage was supplied.
    pub usage_weight: Option<f64>,
}

/// A model with a high score, and what dominates it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offender {
    pub model: String,
    pub total: f64,
    pub dominant_component: String,
    pub dominant_value: f64,
}

/// A piece of redundant logic and how much the score drops if it is consolidated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationTarget {
    /// `exact_duplicate`, `near_duplicate`, `case_ladder`, `join_shape` or `source_scan`.
    pub kind: String,
    /// A stable fingerprint (or the table set / source for joins and scans).
    pub id: String,
    pub models: Vec<String>,
    /// Copies (occurrences, variants or models) found.
    pub copies: usize,
    /// Syntax nodes of one copy, CASE branches, or joined tables, by kind.
    pub size: usize,
    /// The duplicated-logic score this finding adds (removing it lowers `total_score` by this).
    pub reducible_score: f64,
    /// Models downstream of the copies (from [`crate::shared_logic`]) for SELECT duplicates.
    pub affected_consumers: Option<usize>,
    /// The near-duplicate kind (`literal_parameters`, `extra_filters`, ...).
    pub detail: Option<String>,
}

/// A read that breaks the layer order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LayerViolation {
    pub model: String,
    pub layer: Layer,
    pub upstream: String,
    pub upstream_layer: Layer,
    /// `mart_on_mart` or `backward_edge`.
    pub kind: String,
}

/// An upstream table reaching a model along several of its inputs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Diamond {
    pub model: String,
    pub ancestor: String,
    /// The model's direct inputs through which the ancestor arrives.
    pub arms: Vec<String>,
    /// The arms filter rows differently.
    pub filtered: bool,
}

/// A model that could not be scored in full.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnknownModel {
    pub model: String,
    /// `unparsed_model`, `empty_sql`, `complexity_unreadable`, `on_cycle` or
    /// `transform_unknown`.
    pub reason: String,
}

/// The untangling scorecard of a pipeline (see the module text).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntangleReport {
    pub format: String,
    /// Lower is better.
    pub total_score: f64,
    /// Each model's cost times its usage weight, when usage was supplied.
    pub usage_weighted_score: Option<f64>,
    pub components: ComponentScores,
    pub duplication: DuplicationBreakdown,
    pub tangle: TangleBreakdown,
    pub metrics: RawMetrics,
    /// Every scored model, by key.
    pub models: Vec<ModelScore>,
    pub top_offenders: Vec<Offender>,
    pub consolidation_targets: Vec<ConsolidationTarget>,
    pub layer_violations: Vec<LayerViolation>,
    pub diamonds: Vec<Diamond>,
    pub usage: Option<UsageRollup>,
    /// Scored models with no direct usage and none downstream (only with usage).
    pub zero_usage_candidates: Vec<String>,
    pub unknown: Vec<UnknownModel>,
    /// A digest of the scoring options (usage excluded): reports are comparable when equal.
    pub options_digest: String,
}

// ============================================================================ scoring

fn scored_kind(kind: &ModelKind) -> bool {
    matches!(
        kind,
        ModelKind::Table
            | ModelKind::View
            | ModelKind::Incremental
            | ModelKind::MaterializedView
            | ModelKind::Sql
            | ModelKind::Unknown
    )
}

fn kind_name(kind: &ModelKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{kind:?}").to_lowercase())
}

/// A glob where `**` matches anything, `*` anything but `/`, other characters themselves. A
/// pattern without `*` matches as a prefix.
fn path_matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim().trim_start_matches("./");
    if pattern.is_empty() {
        return false;
    }
    if !pattern.contains('*') {
        return path.starts_with(pattern);
    }
    fn go(p: &[u8], s: &[u8]) -> bool {
        if p.is_empty() {
            return s.is_empty();
        }
        if p.starts_with(b"**") {
            let rest = &p[2..];
            return (0..=s.len()).any(|i| go(rest, &s[i..]));
        }
        if p[0] == b'*' {
            let rest = &p[1..];
            for i in 0..=s.len() {
                if go(rest, &s[i..]) {
                    return true;
                }
                if i < s.len() && s[i] == b'/' {
                    break;
                }
            }
            return false;
        }
        !s.is_empty() && p[0] == s[0] && go(&p[1..], &s[1..])
    }
    go(pattern.as_bytes(), path.as_bytes())
}

fn resolve_all(pipeline: &Pipeline, names: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    names
        .into_iter()
        .filter_map(|n| resolve_name(pipeline, &n))
        .collect()
}

fn resolve_name(pipeline: &Pipeline, name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if pipeline.models.contains_key(name) || pipeline.sources.contains_key(name) {
        return Some(name.to_string());
    }
    pipeline.resolve(name)
}

fn generated_by(
    model: &Model,
    key: &str,
    rules: &GeneratedModels,
    tables: &BTreeSet<String>,
) -> Option<String> {
    if tables.contains(key) {
        return Some("table".into());
    }
    if model.tags.iter().any(|t| rules.tags.contains(t)) {
        return Some("tag".into());
    }
    if let Some(path) = &model.path {
        if rules.path_patterns.iter().any(|p| path_matches(p, path)) {
            return Some("path".into());
        }
    }
    None
}

const CONVENTION_PREFIXES: &[(&str, Layer)] = &[
    ("stg_", Layer::Staging),
    ("staging_", Layer::Staging),
    ("base_", Layer::Staging),
    ("int_", Layer::Core),
    ("core_", Layer::Core),
    ("dim_", Layer::Core),
    ("fct_", Layer::Core),
    ("fact_", Layer::Core),
    ("mart_", Layer::Mart),
    ("rpt_", Layer::Mart),
    ("report_", Layer::Mart),
    ("agg_", Layer::Mart),
    ("cube_", Layer::Mart),
];

const CONVENTION_SEGMENTS: &[(&str, Layer)] = &[
    ("staging", Layer::Staging),
    ("stg", Layer::Staging),
    ("core", Layer::Core),
    ("intermediate", Layer::Core),
    ("mart", Layer::Mart),
    ("marts", Layer::Mart),
    ("reporting", Layer::Mart),
    ("reports", Layer::Mart),
];

fn layer_of(
    model: &Model,
    key: &str,
    rules: &LayerRules,
    tables: &BTreeMap<String, Layer>,
) -> Layer {
    if let Some(layer) = tables.get(key) {
        return *layer;
    }
    for tag in &model.tags {
        if let Some(layer) = rules.tags.get(tag) {
            return *layer;
        }
    }
    if let Some(path) = &model.path {
        for (pattern, layer) in &rules.path_patterns {
            if path_matches(pattern, path) {
                return *layer;
            }
        }
    }
    let name = model.target.name.to_lowercase();
    for (prefix, layer) in &rules.name_prefixes {
        if name.starts_with(&prefix.to_lowercase()) {
            return *layer;
        }
    }
    let schema = model.target.schema.to_lowercase();
    for (s, layer) in &rules.schemas {
        if s.to_lowercase() == schema {
            return *layer;
        }
    }
    if rules.conventions {
        for (prefix, layer) in CONVENTION_PREFIXES {
            if name.starts_with(prefix) {
                return *layer;
            }
        }
        let mut segments: Vec<String> = vec![schema];
        if let Some(path) = &model.path {
            let parts: Vec<&str> = path.split('/').collect();
            segments.extend(
                parts[..parts.len().saturating_sub(1)]
                    .iter()
                    .map(|p| p.to_lowercase()),
            );
        }
        for segment in segments.iter().rev() {
            for (name, layer) in CONVENTION_SEGMENTS {
                if segment == name {
                    return *layer;
                }
            }
        }
    }
    Layer::Unclassified
}

/// The node graph: every model and every table a model reads.
struct Graph {
    parents: BTreeMap<String, BTreeSet<String>>,
    children: BTreeMap<String, BTreeSet<String>>,
}

impl Graph {
    fn of(pipeline: &Pipeline) -> Graph {
        let mut parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for key in pipeline.models.keys().chain(pipeline.sources.keys()) {
            parents.entry(key.clone()).or_default();
            children.entry(key.clone()).or_default();
        }
        // Declared parents, and tables the statements read that the project does not declare.
        let mut reads: BTreeMap<String, BTreeSet<String>> = pipeline.upstream().clone();
        for (child, tables) in pipeline.table_reads() {
            reads.entry(child).or_default().extend(tables);
        }
        for (child, ps) in &reads {
            parents.entry(child.clone()).or_default();
            children.entry(child.clone()).or_default();
            for p in ps {
                if p == child {
                    continue;
                }
                parents.entry(child.clone()).or_default().insert(p.clone());
                parents.entry(p.clone()).or_default();
                children.entry(p.clone()).or_default().insert(child.clone());
            }
        }
        Graph { parents, children }
    }

    fn reach(map: &BTreeMap<String, BTreeSet<String>>, start: &str) -> BTreeSet<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(start);
        while let Some(current) = queue.pop_front() {
            for next in map.get(current).into_iter().flatten() {
                if next != start && seen.insert(next.clone()) {
                    queue.push_back(next);
                }
            }
        }
        seen
    }

    fn ancestors(&self, node: &str) -> BTreeSet<String> {
        Self::reach(&self.parents, node)
    }

    fn descendants(&self, node: &str) -> BTreeSet<String> {
        Self::reach(&self.children, node)
    }
}

struct Finding {
    kind: &'static str,
    id: String,
    /// Mass per holding model (unscaled), the models' shares summing to the finding's mass.
    shares: BTreeMap<String, f64>,
    copies: usize,
    size: usize,
    affected: Option<usize>,
    detail: Option<String>,
}

fn share_equally(models: &BTreeSet<String>, mass: f64) -> BTreeMap<String, f64> {
    let n = models.len().max(1) as f64;
    models.iter().map(|m| (m.clone(), mass / n)).collect()
}

/// Tables read directly by one select (CTE references excluded), resolved where possible.
fn site_tables(pipeline: &Pipeline, site: &SelectSite<'_>) -> BTreeSet<String> {
    fn walk(f: &TableFactor, site: &SelectSite<'_>, out: &mut Vec<String>) {
        match f {
            TableFactor::Table { name, .. } => {
                let parts = name.parts();
                if parts.len() == 1 && site.cte_bodies.contains_key(&parts[0].to_lowercase()) {
                    return;
                }
                out.push(parts.join("."));
            }
            TableFactor::NestedJoin { table, .. } => {
                walk(&table.relation, site, out);
                for j in &table.joins {
                    walk(&j.relation, site, out);
                }
            }
            _ => {}
        }
    }
    let mut written = Vec::new();
    for t in &site.select.from {
        walk(&t.relation, site, &mut written);
        for j in &t.joins {
            walk(&j.relation, site, &mut written);
        }
    }
    written
        .into_iter()
        .map(|w| pipeline.resolve(&w).unwrap_or_else(|| w.to_lowercase()))
        .collect()
}

fn duplication_findings(
    pipeline: &Pipeline,
    scored: &BTreeSet<String>,
    options: &UntangleOptions,
) -> Vec<Finding> {
    let weights = &options.duplication;
    let exact_w = clean(weights.exact_node_weight, 0.25);
    let near_w = clean(weights.near_node_weight, 0.15);
    let ladder_w = clean(weights.ladder_branch_weight, 1.0);
    let join_w = clean(weights.join_shape_weight, 2.0);
    let scan_w = clean(weights.source_scan_weight, 0.5);
    let threshold = if weights.near_threshold.is_finite() {
        weights.near_threshold.clamp(0.0, 1.0)
    } else {
        0.7
    };
    let min_nodes = weights.min_nodes.max(1);
    let mut findings = Vec::new();

    // SELECT consolidations affect these many downstream models (unverified proposals).
    let mut consumers_of: BTreeMap<String, usize> = BTreeMap::new();
    if weights.shared_logic_consumers {
        let proposals = shared_logic::propose_shared_logic(
            pipeline,
            &[],
            &SharedLogicOptions {
                min_nodes,
                threshold,
                verify: false,
                verify_limit: 0,
            },
        );
        for p in proposals {
            let downstream = p
                .consumers
                .iter()
                .filter(|c| c.role == "downstream")
                .count();
            consumers_of.insert(p.id.clone(), downstream);
        }
    }

    // Exact duplicate SELECTs: every copy beyond the first is redundant.
    for group in duplicates::duplicate_selects(pipeline, min_nodes) {
        let occurrences: Vec<&duplicates::DuplicateOccurrence> = group
            .occurrences
            .iter()
            .filter(|o| scored.contains(&o.model))
            .collect();
        if occurrences.len() < 2 {
            continue;
        }
        let mass = (occurrences.len() - 1) as f64 * group.node_count as f64 * exact_w;
        let mut shares: BTreeMap<String, f64> = BTreeMap::new();
        for o in &occurrences {
            *shares.entry(o.model.clone()).or_default() += mass / occurrences.len() as f64;
        }
        findings.push(Finding {
            kind: "exact_duplicate",
            id: group.fingerprint.clone(),
            shares,
            copies: occurrences.len(),
            size: group.node_count,
            affected: consumers_of
                .get(&format!("shared-{}", group.fingerprint))
                .copied(),
            detail: None,
        });
    }

    // Near duplicates: every distinct variant beyond the representative.
    for cluster in duplicates::near_duplicate_selects(pipeline, min_nodes, threshold) {
        let mut all = vec![&cluster.representative];
        all.extend(
            cluster
                .variants
                .iter()
                .filter(|v| v.fingerprint != cluster.representative.fingerprint),
        );
        let in_scope: Vec<&duplicates::NearDuplicateVariant> = all
            .into_iter()
            .filter(|v| v.occurrences.iter().any(|(m, _)| scored.contains(m)))
            .collect();
        if in_scope.len() < 2 {
            continue;
        }
        let mut shares: BTreeMap<String, f64> = BTreeMap::new();
        let mut mass_total = 0.0;
        for variant in in_scope.iter().skip(1) {
            let mass = variant.node_count as f64 * clean(variant.similarity, 0.0).min(1.0) * near_w;
            mass_total += mass;
            // Shared between the representative's copies and this variant's copies.
            let holders: BTreeSet<String> = cluster
                .representative
                .occurrences
                .iter()
                .chain(variant.occurrences.iter())
                .map(|(m, _)| m.clone())
                .filter(|m| scored.contains(m))
                .collect();
            for (m, s) in share_equally(&holders, mass) {
                *shares.entry(m).or_default() += s;
            }
        }
        if mass_total <= 0.0 {
            continue;
        }
        let mut fps: Vec<String> = cluster
            .variants
            .iter()
            .map(|v| v.fingerprint.clone())
            .collect();
        fps.sort();
        fps.dedup();
        let id = digest16(&fps.join("|"));
        findings.push(Finding {
            kind: "near_duplicate",
            affected: consumers_of.get(&format!("shared-{id}")).copied(),
            id,
            shares,
            copies: in_scope.len(),
            size: cluster.representative.node_count,
            detail: Some(cluster.kind.clone()),
        });
    }

    // The same CASE ladder (same conditions, results and default) in several models.
    let index = expression_search::build_index(pipeline, None);
    let mut ladders: BTreeMap<String, (BTreeSet<String>, usize)> = BTreeMap::new();
    for occurrence in &index.ladders {
        let Some(ladder) = &occurrence.ladder else {
            continue;
        };
        if !scored.contains(&occurrence.model) {
            continue;
        }
        let entry = ladders
            .entry(ladder.signature.clone())
            .or_insert_with(|| (BTreeSet::new(), ladder.branches.len() + 1));
        entry.0.insert(occurrence.model.clone());
    }
    for (signature, (models, branches)) in ladders {
        if models.len() < 2 {
            continue;
        }
        let mass = (models.len() - 1) as f64 * branches as f64 * ladder_w;
        findings.push(Finding {
            kind: "case_ladder",
            id: signature,
            shares: share_equally(&models, mass),
            copies: models.len(),
            size: branches,
            affected: None,
            detail: None,
        });
    }

    // The same set of tables joined in several models (only the largest shared sets count).
    let mut shapes: BTreeMap<BTreeSet<String>, BTreeSet<String>> = BTreeMap::new();
    for (model, query) in pipeline.parsed_queries() {
        if !scored.contains(model) {
            continue;
        }
        for site in select_sites(query) {
            let tables = site_tables(pipeline, &site);
            if tables.len() >= 2 {
                shapes.entry(tables).or_default().insert(model.clone());
            }
        }
    }
    let shared: Vec<(&BTreeSet<String>, &BTreeSet<String>)> =
        shapes.iter().filter(|(_, m)| m.len() >= 2).collect();
    for (tables, models) in &shared {
        let covered = shared
            .iter()
            .any(|(t, m)| t.len() > tables.len() && tables.is_subset(t) && models.is_subset(m));
        if covered {
            continue;
        }
        let mass = (models.len() - 1) as f64 * (tables.len() - 1) as f64 * join_w;
        findings.push(Finding {
            kind: "join_shape",
            id: tables.iter().cloned().collect::<Vec<_>>().join(" + "),
            shares: share_equally(models, mass),
            copies: models.len(),
            size: tables.len(),
            affected: None,
            detail: None,
        });
    }

    // A source scanned directly by many models (a missing staging model).
    let min_readers = weights.min_scan_readers.max(2);
    let repeats = repeated_work::find_repeated_work(
        pipeline,
        &RepeatOptions {
            min_nodes,
            similarity: threshold,
            min_readers,
        },
    );
    for item in repeats.iter().filter(|r| r.kind == "repeated_scan") {
        let Some(table) = item.tables.first() else {
            continue;
        };
        if pipeline.models.contains_key(table) {
            continue;
        }
        let readers: BTreeSet<String> = item
            .models()
            .into_iter()
            .filter(|m| scored.contains(m))
            .collect();
        if readers.len() < min_readers {
            continue;
        }
        let mass = (readers.len() - 1) as f64 * scan_w;
        findings.push(Finding {
            kind: "source_scan",
            id: table.clone(),
            shares: share_equally(&readers, mass),
            copies: readers.len(),
            size: 1,
            affected: None,
            detail: None,
        });
    }
    findings
}

fn row_filter_signatures(
    pipeline: &Pipeline,
) -> (
    BTreeMap<String, BTreeSet<String>>,
    BTreeMap<String, bool>,
    BTreeSet<String>,
) {
    let summary = transform_summary(pipeline, None);
    let mut filters: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reshape: BTreeMap<String, bool> = BTreeMap::new();
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    for table in summary.tables {
        let sig: BTreeSet<String> = table
            .row_filters
            .conditions
            .iter()
            .filter(|c| !c.incremental_only)
            .map(|c| digest16(&format!("{}|{}", c.kind, c.condition)))
            .collect();
        let mut sig = sig;
        if !table.row_filters.complete {
            sig.insert("incomplete".into());
        }
        if !table.unknown.is_empty() {
            unknown.insert(table.table.clone());
        }
        filters.insert(table.table.clone(), sig);
        reshape.insert(table.table, table.reshape_only);
    }
    (filters, reshape, unknown)
}

/// Score a pipeline (see the module text). The result depends only on the pipeline and options.
pub fn score_pipeline(pipeline: &Pipeline, options: &UntangleOptions) -> UntangleReport {
    let graph = Graph::of(pipeline);
    let scored: BTreeSet<String> = pipeline
        .models
        .iter()
        .filter(|(_, m)| scored_kind(&m.kind))
        .map(|(k, _)| k.clone())
        .collect();
    let generated_tables = resolve_all(pipeline, options.generated.tables.iter().cloned());
    let layer_tables: BTreeMap<String, Layer> = options
        .layers
        .tables
        .iter()
        .filter_map(|(n, l)| resolve_name(pipeline, n).map(|k| (k, *l)))
        .collect();
    let hand_mult = clean(options.hand_maintained_multiplier, 1.0);
    let gen_mult = clean(options.generated_multiplier, 0.05);
    let overhead = clean(options.table_overhead, 2.0);
    let unknown_c = clean(options.unknown_complexity, 10.0);
    let wrapper = clean(options.wrapper_tax, 3.0);
    let tw = &options.tangle;
    let ceiling = clean(options.complexity.clean_ceiling, 10.0);

    let layer_of_node = |node: &str| -> Layer {
        match pipeline.models.get(node) {
            Some(m) => layer_of(m, node, &options.layers, &layer_tables),
            None => Layer::Source,
        }
    };

    // Depth: longest chain of models, in dependency order (cyclic models last).
    let mut depth: BTreeMap<String, usize> = BTreeMap::new();
    for key in pipeline.topological_order() {
        let d = graph
            .parents
            .get(key)
            .into_iter()
            .flatten()
            .filter(|p| pipeline.models.contains_key(*p))
            .map(|p| depth.get(p).copied().unwrap_or(0))
            .max()
            .unwrap_or(0)
            + 1;
        depth.insert(key.clone(), d);
    }
    let cyclic: BTreeSet<String> = pipeline.cyclic_models().into_iter().collect();
    let (filters, reshape, transform_unknown) = row_filter_signatures(pipeline);

    let mut unknown: BTreeSet<UnknownModel> = BTreeSet::new();
    let mut models: BTreeMap<String, ModelScore> = BTreeMap::new();
    let mut metrics = RawMetrics::default();
    let mut violations: Vec<LayerViolation> = Vec::new();
    let mut diamonds: Vec<Diamond> = Vec::new();
    let parsed = pipeline.parsed_queries();

    for key in &scored {
        let model = &pipeline.models[key];
        let gen = generated_by(model, key, &options.generated, &generated_tables);
        let maintenance = if gen.is_some() {
            Maintenance::Generated
        } else {
            Maintenance::HandMaintained
        };
        let multiplier = if gen.is_some() { gen_mult } else { hand_mult };
        let layer = layer_of(model, key, &options.layers, &layer_tables);

        let mut structural = None;
        if model.sql.trim().is_empty() {
            unknown.insert(UnknownModel {
                model: key.clone(),
                reason: "empty_sql".into(),
            });
        } else if !parsed.contains_key(key) {
            unknown.insert(UnknownModel {
                model: key.clone(),
                reason: "unparsed_model".into(),
            });
        } else {
            match kumosql_sql::complexity(&model.sql) {
                Ok(c) => structural = Some(c.score),
                Err(_) => {
                    unknown.insert(UnknownModel {
                        model: key.clone(),
                        reason: "complexity_unreadable".into(),
                    });
                }
            }
        }
        if cyclic.contains(key) {
            unknown.insert(UnknownModel {
                model: key.clone(),
                reason: "on_cycle".into(),
            });
        }
        // An unparsed or empty model is already listed with its own reason.
        if transform_unknown.contains(key)
            && parsed.contains_key(key)
            && !model.sql.trim().is_empty()
        {
            unknown.insert(UnknownModel {
                model: key.clone(),
                reason: "transform_unknown".into(),
            });
        }

        let model_parents: BTreeSet<&String> = graph
            .parents
            .get(key)
            .into_iter()
            .flatten()
            .filter(|p| pipeline.models.contains_key(*p))
            .collect();
        let reshape_only = reshape.get(key).copied().unwrap_or(false);
        let wraps_model = reshape_only && !model_parents.is_empty();

        let mut components = ComponentScores {
            table_overhead: overhead * multiplier,
            ..ComponentScores::default()
        };
        match structural {
            Some(c) => components.complexity = options.complexity.cost(c) * multiplier,
            None => components.unknown = options.complexity.cost(unknown_c) * multiplier,
        }
        if wraps_model {
            components.wrapper_tax = wrapper * multiplier;
        }

        // Tangle: layer violations, excess depth and diamonds.
        let mut tangle = TangleBreakdown::default();
        for parent in graph.parents.get(key).into_iter().flatten() {
            let upstream_layer = layer_of_node(parent);
            let kind = match (layer.rank(), upstream_layer.rank()) {
                (Some(3), Some(3)) => Some("mart_on_mart"),
                (Some(mine), Some(theirs)) if theirs > mine => Some("backward_edge"),
                _ => None,
            };
            if let Some(kind) = kind {
                tangle.layer_violations += clean(tw.layer_violation, 4.0);
                violations.push(LayerViolation {
                    model: key.clone(),
                    layer,
                    upstream: parent.clone(),
                    upstream_layer,
                    kind: kind.into(),
                });
            }
        }
        let d = depth.get(key).copied().unwrap_or(1);
        tangle.excess_depth =
            d.saturating_sub(tw.max_clean_depth) as f64 * clean(tw.excess_depth, 2.0);
        for diamond in diamonds_of(&graph, key, &filters) {
            tangle.diamonds += if diamond.filtered {
                clean(tw.filtered_diamond, 3.0)
            } else {
                clean(tw.diamond, 1.0)
            };
            diamonds.push(diamond);
        }
        components.tangle = tangle.total();

        metrics.models_scored += 1;
        match maintenance {
            Maintenance::Generated => metrics.generated_models += 1,
            Maintenance::HandMaintained => metrics.hand_maintained_models += 1,
        }
        if let Some(c) = structural {
            metrics.structural_complexity += c;
            metrics.max_model_complexity = metrics.max_model_complexity.max(c);
            if c > ceiling {
                metrics.models_above_ceiling += 1;
            }
        }
        if wraps_model {
            metrics.reshape_only_wrappers += 1;
        }
        metrics.max_depth = metrics.max_depth.max(d);

        models.insert(
            key.clone(),
            ModelScore {
                model: key.clone(),
                kind: kind_name(&model.kind),
                layer,
                maintenance,
                generated_by: gen,
                multiplier,
                structural_complexity: structural.map(round3),
                excess_complexity: round3(
                    structural.map(|c| (c - ceiling).max(0.0)).unwrap_or(0.0),
                ),
                reshape_only,
                wraps_model,
                depth: d,
                components,
                duplication: DuplicationBreakdown::default(),
                tangle,
                total: 0.0,
                usage_weight: None,
            },
        );
    }

    // Duplicated logic, shared among the models that hold copies and scaled by their multiplier.
    let findings = duplication_findings(pipeline, &scored, options);
    let mut targets: Vec<ConsolidationTarget> = Vec::new();
    for f in &findings {
        let mut reducible = 0.0;
        for (model, share) in &f.shares {
            let Some(score) = models.get_mut(model) else {
                continue;
            };
            let scaled = share * score.multiplier;
            reducible += scaled;
            let slot = match f.kind {
                "exact_duplicate" => &mut score.duplication.exact_duplicates,
                "near_duplicate" => &mut score.duplication.near_duplicates,
                "case_ladder" => &mut score.duplication.repeated_case_ladders,
                "join_shape" => &mut score.duplication.repeated_join_shapes,
                _ => &mut score.duplication.repeated_source_scans,
            };
            *slot += scaled;
        }
        match f.kind {
            "exact_duplicate" => metrics.exact_duplicate_groups += 1,
            "near_duplicate" => metrics.near_duplicate_clusters += 1,
            "case_ladder" => metrics.repeated_case_ladders += 1,
            "join_shape" => metrics.repeated_join_shapes += 1,
            _ => metrics.repeated_source_scans += 1,
        }
        targets.push(ConsolidationTarget {
            kind: f.kind.into(),
            id: f.id.clone(),
            models: f.shares.keys().cloned().collect(),
            copies: f.copies,
            size: f.size,
            reducible_score: round3(reducible),
            affected_consumers: f.affected,
            detail: f.detail.clone(),
        });
    }

    // Usage.
    let usage = options
        .usage
        .as_ref()
        .map(|u| propagate_usage(pipeline, u, &options.usage_options));
    let demand_of: BTreeMap<String, f64> = usage
        .as_ref()
        .map(|u| {
            u.tables
                .iter()
                .map(|t| (t.table.clone(), t.demand))
                .collect()
        })
        .unwrap_or_default();
    let mut zero_usage = Vec::new();

    let mut components = ComponentScores::default();
    let mut duplication = DuplicationBreakdown::default();
    let mut tangle = TangleBreakdown::default();
    let mut weighted = 0.0;
    for (key, score) in models.iter_mut() {
        score.components.duplicated_logic = score.duplication.total();
        let total = score.components.total();
        components.add(&score.components);
        duplication.add(&score.duplication);
        tangle.add(&score.tangle);
        if usage.is_some() {
            let demand = demand_of.get(key).copied().unwrap_or(0.0);
            let w = 1.0 + demand.max(0.0).ln_1p();
            weighted += total * w;
            score.usage_weight = Some(round3(w));
            if demand <= 0.0 {
                zero_usage.push(key.clone());
            }
        }
        score.total = round3(total);
        score.components = score.components.rounded();
        score.duplication = score.duplication.rounded();
        score.tangle = score.tangle.rounded();
        score.multiplier = round3(score.multiplier);
    }
    let total_score = round3(components.total());

    let mut offenders: Vec<Offender> = models
        .values()
        .filter(|m| m.total > 0.0)
        .map(|m| {
            let (name, value) =
                m.components
                    .named()
                    .into_iter()
                    .fold(("complexity", f64::MIN), |best, (n, v)| {
                        if v > best.1 {
                            (n, v)
                        } else {
                            best
                        }
                    });
            Offender {
                model: m.model.clone(),
                total: m.total,
                dominant_component: name.into(),
                dominant_value: value,
            }
        })
        .collect();
    offenders.sort_by(|a, b| {
        b.total
            .total_cmp(&a.total)
            .then_with(|| a.model.cmp(&b.model))
    });
    offenders.truncate(options.top_n);
    targets.sort_by(|a, b| {
        b.reducible_score
            .total_cmp(&a.reducible_score)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });
    targets.truncate(options.top_n);

    violations.sort();
    diamonds.sort();
    metrics.layer_violations = violations.len();
    metrics.diamonds = diamonds.len();
    metrics.filtered_diamonds = diamonds.iter().filter(|d| d.filtered).count();
    metrics.models_on_cycles = cyclic.iter().filter(|m| scored.contains(*m)).count();
    metrics.unknown_models = unknown
        .iter()
        .filter(|u| u.reason != "transform_unknown")
        .map(|u| &u.model)
        .collect::<BTreeSet<_>>()
        .len();
    metrics.structural_complexity = round3(metrics.structural_complexity);
    metrics.max_model_complexity = round3(metrics.max_model_complexity);

    UntangleReport {
        format: FORMAT.into(),
        total_score,
        usage_weighted_score: usage.as_ref().map(|_| round3(weighted)),
        components: components.rounded(),
        duplication: duplication.rounded(),
        tangle: tangle.rounded(),
        metrics,
        models: models.into_values().collect(),
        top_offenders: offenders,
        consolidation_targets: targets,
        layer_violations: violations,
        diamonds,
        usage,
        zero_usage_candidates: zero_usage,
        unknown: unknown.into_iter().collect(),
        options_digest: options_digest(options),
    }
}

fn options_digest(options: &UntangleOptions) -> String {
    let mut scoring = options.clone();
    scoring.usage = None;
    let text = serde_json::to_string(&scoring).unwrap_or_default();
    digest16(&text)
}

/// Diamonds of one model: nearest upstream tables reached through two or more of its inputs.
fn diamonds_of(
    graph: &Graph,
    model: &str,
    filters: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Diamond> {
    let parents: Vec<&String> = graph.parents.get(model).into_iter().flatten().collect();
    if parents.len() < 2 {
        return Vec::new();
    }
    // Each input's own reach: itself and its ancestors.
    let reach: Vec<BTreeSet<String>> = parents
        .iter()
        .map(|p| {
            let mut r = graph.ancestors(p);
            r.insert((*p).clone());
            r.remove(model);
            r
        })
        .collect();
    let mut arms_of: BTreeMap<&String, Vec<usize>> = BTreeMap::new();
    for (i, r) in reach.iter().enumerate() {
        for node in r {
            arms_of.entry(node).or_default().push(i);
        }
    }
    let shared: BTreeSet<&String> = arms_of
        .iter()
        .filter(|(_, arms)| arms.len() >= 2)
        .map(|(n, _)| *n)
        .collect();
    // Keep only the nearest: drop a shared node that is an ancestor of another shared node.
    let mut nearest: Vec<&String> = Vec::new();
    let ancestor_sets: BTreeMap<&String, BTreeSet<String>> =
        shared.iter().map(|n| (*n, graph.ancestors(n))).collect();
    for node in &shared {
        let below = shared
            .iter()
            .any(|other| other != node && ancestor_sets[other].contains(*node));
        if !below {
            nearest.push(node);
        }
    }
    let mut out = Vec::new();
    for ancestor in nearest {
        let arms = &arms_of[ancestor];
        let descendants_of_ancestor = graph.descendants(ancestor);
        let signatures: BTreeSet<BTreeSet<String>> = arms
            .iter()
            .map(|&i| {
                // Models strictly between the ancestor and this model along this arm.
                reach[i]
                    .iter()
                    .filter(|n| descendants_of_ancestor.contains(*n))
                    .flat_map(|n| filters.get(n).into_iter().flatten().cloned())
                    .collect()
            })
            .collect();
        out.push(Diamond {
            model: model.to_string(),
            ancestor: ancestor.clone(),
            arms: arms.iter().map(|&i| parents[i].clone()).collect(),
            filtered: signatures.len() > 1,
        });
    }
    out
}

// ============================================================================ diff

/// Whether the score went down, stayed or went up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Improved,
    Unchanged,
    Regressed,
}

/// A before/after pair and its change (`after - before`; negative is better).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub before: f64,
    pub after: f64,
    pub delta: f64,
}

impl Delta {
    fn of(before: f64, after: f64) -> Delta {
        Delta {
            before: round3(before),
            after: round3(after),
            delta: round3(after - before),
        }
    }
}

/// One model's change in score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelDelta {
    pub model: String,
    pub before: Option<f64>,
    pub after: Option<f64>,
    pub delta: f64,
    /// Components whose value changed, by name.
    pub changed_components: BTreeMap<String, f64>,
}

/// The difference between two [`UntangleReport`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntangleDiff {
    pub format: String,
    pub verdict: Verdict,
    pub total: Delta,
    pub usage_weighted: Option<Delta>,
    /// Per component, by name.
    pub components: BTreeMap<String, Delta>,
    pub duplication: BTreeMap<String, Delta>,
    pub tangle: BTreeMap<String, Delta>,
    /// Models in both reports whose score went down, largest drop first.
    pub improved_models: Vec<ModelDelta>,
    /// Models in both reports whose score went up, largest rise first.
    pub regressed_models: Vec<ModelDelta>,
    pub added_models: Vec<ModelDelta>,
    pub removed_models: Vec<ModelDelta>,
    /// The reports were scored with different options: the totals are not comparable.
    pub options_changed: bool,
}

fn deltas<const N: usize>(
    before: [(&'static str, f64); N],
    after: [(&'static str, f64); N],
) -> BTreeMap<String, Delta> {
    before
        .iter()
        .zip(after.iter())
        .map(|((name, b), (_, a))| (name.to_string(), Delta::of(*b, *a)))
        .collect()
}

/// Compare two reports (see [`UntangleDiff`]). The verdict follows the rounded total.
pub fn diff_untangle(before: &UntangleReport, after: &UntangleReport) -> UntangleDiff {
    let total = Delta::of(before.total_score, after.total_score);
    let verdict = if total.delta < 0.0 {
        Verdict::Improved
    } else if total.delta > 0.0 {
        Verdict::Regressed
    } else {
        Verdict::Unchanged
    };
    let usage_weighted = match (before.usage_weighted_score, after.usage_weighted_score) {
        (Some(b), Some(a)) => Some(Delta::of(b, a)),
        _ => None,
    };
    let old: BTreeMap<&str, &ModelScore> = before
        .models
        .iter()
        .map(|m| (m.model.as_str(), m))
        .collect();
    let new: BTreeMap<&str, &ModelScore> =
        after.models.iter().map(|m| (m.model.as_str(), m)).collect();
    let mut improved = Vec::new();
    let mut regressed = Vec::new();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let keys: BTreeSet<&str> = old.keys().chain(new.keys()).copied().collect();
    for key in keys {
        let b = old.get(key);
        let a = new.get(key);
        let named = |m: Option<&&ModelScore>| -> BTreeMap<&'static str, f64> {
            m.map(|m| m.components.named().into_iter().collect())
                .unwrap_or_default()
        };
        let (nb, na) = (named(b), named(a));
        let changed: BTreeMap<String, f64> = nb
            .keys()
            .chain(na.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|n| {
                let d =
                    round3(na.get(n).copied().unwrap_or(0.0) - nb.get(n).copied().unwrap_or(0.0));
                (d != 0.0).then(|| (n.to_string(), d))
            })
            .collect();
        let delta = ModelDelta {
            model: key.to_string(),
            before: b.map(|m| m.total),
            after: a.map(|m| m.total),
            delta: round3(a.map_or(0.0, |m| m.total) - b.map_or(0.0, |m| m.total)),
            changed_components: changed,
        };
        match (b, a) {
            (Some(_), Some(_)) if delta.delta < 0.0 => improved.push(delta),
            (Some(_), Some(_)) if delta.delta > 0.0 => regressed.push(delta),
            (Some(_), Some(_)) => {}
            (None, Some(_)) => added.push(delta),
            (Some(_), None) => removed.push(delta),
            (None, None) => {}
        }
    }
    improved.sort_by(|x, y| {
        x.delta
            .total_cmp(&y.delta)
            .then_with(|| x.model.cmp(&y.model))
    });
    regressed.sort_by(|x, y| {
        y.delta
            .total_cmp(&x.delta)
            .then_with(|| x.model.cmp(&y.model))
    });
    UntangleDiff {
        format: DIFF_FORMAT.into(),
        verdict,
        total,
        usage_weighted,
        components: deltas(before.components.named(), after.components.named()),
        duplication: deltas(before.duplication.named(), after.duplication.named()),
        tangle: deltas(before.tangle.named(), after.tangle.named()),
        improved_models: improved,
        regressed_models: regressed,
        added_models: added,
        removed_models: removed,
        options_changed: before.options_digest != after.options_digest,
    }
}

// ============================================================================ usage

/// Usage counts of one table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCounts {
    pub query_count: u64,
    pub report_views: u64,
    pub dashboard_views: u64,
}

impl UsageCounts {
    fn add(&mut self, other: &UsageCounts) {
        self.query_count = self.query_count.saturating_add(other.query_count);
        self.report_views = self.report_views.saturating_add(other.report_views);
        self.dashboard_views = self.dashboard_views.saturating_add(other.dashboard_views);
    }

    fn amounts(&self) -> UsageAmounts {
        UsageAmounts {
            query_count: self.query_count as f64,
            report_views: self.report_views as f64,
            dashboard_views: self.dashboard_views as f64,
        }
    }

    fn is_zero(&self) -> bool {
        self.query_count == 0 && self.report_views == 0 && self.dashboard_views == 0
    }
}

/// Usage amounts credited from downstream (fractional under [`Attribution::SplitAmongParents`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageAmounts {
    pub query_count: f64,
    pub report_views: f64,
    pub dashboard_views: f64,
}

impl UsageAmounts {
    fn add(&mut self, other: &UsageAmounts, k: f64) {
        self.query_count += other.query_count * k;
        self.report_views += other.report_views * k;
        self.dashboard_views += other.dashboard_views * k;
    }

    fn rounded(&self) -> UsageAmounts {
        UsageAmounts {
            query_count: round3(self.query_count),
            report_views: round3(self.report_views),
            dashboard_views: round3(self.dashboard_views),
        }
    }

    fn demand(&self, w: &UsageWeights) -> f64 {
        self.query_count * clean(w.query_count, 1.0)
            + self.report_views * clean(w.report_views, 1.0)
            + self.dashboard_views * clean(w.dashboard_views, 1.0)
    }
}

/// One table's caller-supplied usage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub table_name: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
    pub refresh_cadence: Option<String>,
    /// Sorted, without duplicates.
    pub tags: Vec<String>,
}

/// Flat per-table usage, keyed by the table name as written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTable {
    pub records: BTreeMap<String, UsageRecord>,
}

impl UsageTable {
    /// Build a table, merging records that name the same table (see [`parse_usage_csv`]).
    pub fn from_records(
        records: impl IntoIterator<Item = UsageRecord>,
    ) -> Result<UsageTable, UsageError> {
        let mut table = UsageTable::default();
        for (i, record) in records.into_iter().enumerate() {
            table.insert(record, i + 1)?;
        }
        Ok(table)
    }

    fn insert(&mut self, mut record: UsageRecord, row: usize) -> Result<(), UsageError> {
        record.table_name = record.table_name.trim().to_string();
        if record.table_name.is_empty() {
            return Err(UsageError::MissingTableName { row });
        }
        record.tags.sort();
        record.tags.dedup();
        match self.records.get_mut(&record.table_name) {
            None => {
                self.records.insert(record.table_name.clone(), record);
            }
            Some(existing) => {
                match (&existing.refresh_cadence, &record.refresh_cadence) {
                    (Some(a), Some(b)) if a != b => {
                        return Err(UsageError::ConflictingCadence { row });
                    }
                    (None, Some(_)) => existing.refresh_cadence = record.refresh_cadence.clone(),
                    _ => {}
                }
                existing.counts.add(&record.counts);
                existing.tags.extend(record.tags);
                existing.tags.sort();
                existing.tags.dedup();
            }
        }
        Ok(())
    }
}

/// Why usage input could not be read. Messages name rows and columns only, never cell values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UsageError {
    #[error("usage CSV has no `table_name` column")]
    MissingTableColumn,
    #[error("usage row {row}: the table name is empty")]
    MissingTableName { row: usize },
    #[error("usage row {row}: column `{column}` must be a non-negative integer")]
    BadCount { row: usize, column: String },
    #[error("usage row {row}: column `{column}` has the wrong type")]
    BadType { row: usize, column: String },
    #[error("usage row {row}: the refresh cadence differs from an earlier row for the same table")]
    ConflictingCadence { row: usize },
    #[error("usage CSV could not be read near row {row}")]
    Csv { row: usize },
    #[error("usage JSON could not be parsed (line {line}, column {column})")]
    Json { line: usize, column: usize },
    #[error("usage JSON must be an array of rows or an object keyed by table name")]
    JsonShape,
}

fn split_tags(text: &str) -> Vec<String> {
    let mut tags: Vec<String> = text
        .split([';', '|', ','])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

fn column_key(header: &str) -> Option<&'static str> {
    match header
        .trim()
        .trim_start_matches('\u{feff}')
        .to_ascii_lowercase()
        .as_str()
    {
        "table_name" | "table" => Some("table_name"),
        "query_count" | "queries" => Some("query_count"),
        "report_views" => Some("report_views"),
        "dashboard_views" => Some("dashboard_views"),
        "refresh_cadence" | "cadence" => Some("refresh_cadence"),
        "tags" => Some("tags"),
        _ => None,
    }
}

fn parse_count(text: &str, row: usize, column: &str) -> Result<u64, UsageError> {
    let t = text.trim().replace('_', "");
    if t.is_empty() {
        return Ok(0);
    }
    t.parse::<u64>().map_err(|_| UsageError::BadCount {
        row,
        column: column.into(),
    })
}

/// Read usage from CSV with a header row. Columns (case-insensitive, unknown ones ignored):
/// `table_name` (or `table`, required), `query_count` (or `queries`), `report_views`,
/// `dashboard_views`, `refresh_cadence` (or `cadence`) and `tags` (separated by `;`, `|` or `,`).
/// Empty counts are `0`. Rows naming the same table are merged: counts add up, tags join, and
/// two different cadences are an error. Rows are numbered from 1 after the header.
pub fn parse_usage_csv(text: &str) -> Result<UsageTable, UsageError> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let headers = reader
        .headers()
        .map_err(|_| UsageError::Csv { row: 0 })?
        .clone();
    let columns: Vec<Option<&'static str>> = headers.iter().map(column_key).collect();
    if !columns.contains(&Some("table_name")) {
        return Err(UsageError::MissingTableColumn);
    }
    let mut table = UsageTable::default();
    for (i, result) in reader.records().enumerate() {
        let row = i + 1;
        let record = result.map_err(|_| UsageError::Csv { row })?;
        if record.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let mut usage = UsageRecord::default();
        for (cell, column) in record.iter().zip(columns.iter()) {
            match column {
                Some("table_name") => usage.table_name = cell.to_string(),
                Some("query_count") => {
                    usage.counts.query_count = parse_count(cell, row, "query_count")?
                }
                Some("report_views") => {
                    usage.counts.report_views = parse_count(cell, row, "report_views")?
                }
                Some("dashboard_views") => {
                    usage.counts.dashboard_views = parse_count(cell, row, "dashboard_views")?
                }
                Some("refresh_cadence") => {
                    let c = cell.trim();
                    usage.refresh_cadence = (!c.is_empty()).then(|| c.to_string());
                }
                Some("tags") => usage.tags = split_tags(cell),
                _ => {}
            }
        }
        table.insert(usage, row)?;
    }
    Ok(table)
}

fn json_count(value: &Value, row: usize, column: &str) -> Result<u64, UsageError> {
    match value {
        Value::Null => Ok(0),
        Value::Number(n) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0 && *f < 9.0e15)
                    .map(|f| f as u64)
            })
            .ok_or_else(|| UsageError::BadCount {
                row,
                column: column.into(),
            }),
        Value::String(s) => parse_count(s, row, column),
        _ => Err(UsageError::BadType {
            row,
            column: column.into(),
        }),
    }
}

fn json_record(name: Option<&str>, value: &Value, row: usize) -> Result<UsageRecord, UsageError> {
    let Some(object) = value.as_object() else {
        return Err(UsageError::BadType {
            row,
            column: "row".into(),
        });
    };
    let mut usage = UsageRecord {
        table_name: name.unwrap_or_default().to_string(),
        ..UsageRecord::default()
    };
    for (field, v) in object {
        match column_key(field) {
            Some("table_name") => match v {
                Value::String(s) => usage.table_name = s.clone(),
                _ => {
                    return Err(UsageError::BadType {
                        row,
                        column: "table_name".into(),
                    })
                }
            },
            Some("query_count") => usage.counts.query_count = json_count(v, row, "query_count")?,
            Some("report_views") => usage.counts.report_views = json_count(v, row, "report_views")?,
            Some("dashboard_views") => {
                usage.counts.dashboard_views = json_count(v, row, "dashboard_views")?
            }
            Some("refresh_cadence") => match v {
                Value::Null => {}
                Value::String(s) => {
                    let c = s.trim();
                    usage.refresh_cadence = (!c.is_empty()).then(|| c.to_string());
                }
                _ => {
                    return Err(UsageError::BadType {
                        row,
                        column: "refresh_cadence".into(),
                    })
                }
            },
            Some("tags") => match v {
                Value::Null => {}
                Value::String(s) => usage.tags = split_tags(s),
                Value::Array(items) => {
                    let mut tags = Vec::new();
                    for item in items {
                        match item.as_str() {
                            Some(s) => tags.extend(split_tags(s)),
                            None => {
                                return Err(UsageError::BadType {
                                    row,
                                    column: "tags".into(),
                                })
                            }
                        }
                    }
                    usage.tags = tags;
                }
                _ => {
                    return Err(UsageError::BadType {
                        row,
                        column: "tags".into(),
                    })
                }
            },
            _ => {}
        }
    }
    Ok(usage)
}

/// Read usage from JSON: an array of row objects (fields as the CSV columns), an object keyed by
/// table name whose values are row objects (a `table_name` inside wins), or `{"tables": [...]}`.
/// Counts may be integers, integral numbers, numeric strings or `null`. Rows are numbered from 1
/// in document order and merged as in [`parse_usage_csv`].
pub fn parse_usage_json(text: &str) -> Result<UsageTable, UsageError> {
    let value: Value = serde_json::from_str(text).map_err(|e| UsageError::Json {
        line: e.line(),
        column: e.column(),
    })?;
    let mut table = UsageTable::default();
    let rows: Vec<(Option<&str>, &Value)> = match &value {
        Value::Array(items) => items.iter().map(|v| (None, v)).collect(),
        Value::Object(map) => match map.get("tables") {
            Some(Value::Array(items)) if map.len() == 1 => {
                items.iter().map(|v| (None, v)).collect()
            }
            _ => map.iter().map(|(k, v)| (Some(k.as_str()), v)).collect(),
        },
        _ => return Err(UsageError::JsonShape),
    };
    for (i, (name, v)) in rows.into_iter().enumerate() {
        let record = json_record(name, v, i + 1)?;
        table.insert(record, i + 1)?;
    }
    Ok(table)
}

/// The usage rolled up to one table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableUsage {
    pub table: String,
    /// `model` or `source`.
    pub node: String,
    pub direct: UsageCounts,
    /// What tables downstream add (see [`Attribution`]).
    pub transitive_downstream: UsageAmounts,
    /// `direct` plus `transitive_downstream`, weighted into one number.
    pub demand: f64,
    /// Distinct tables downstream.
    pub downstream_consumers: usize,
    /// Distinct tables downstream with direct usage.
    pub used_downstream_consumers: usize,
    pub refresh_cadences: Vec<String>,
    pub tags: Vec<String>,
}

/// Usage of every table, propagated upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRollup {
    pub attribution: Attribution,
    /// Every node of the pipeline graph, by key.
    pub tables: Vec<TableUsage>,
    /// Usage names that match no table of the pipeline, sorted.
    pub unmatched: Vec<String>,
    /// Nodes on a read cycle (their reads among themselves are ignored when splitting).
    pub cyclic: Vec<String>,
}

/// Roll caller-supplied usage up the pipeline graph (see [`Attribution`]).
///
/// A usage name is matched to a model or source by key or any name [`Pipeline::resolve`]
/// accepts, or else to a table some model reads, by its lower-case name. Names that match
/// nothing are listed in `unmatched` and contribute nothing.
pub fn propagate_usage(
    pipeline: &Pipeline,
    usage: &UsageTable,
    options: &UsageOptions,
) -> UsageRollup {
    let graph = Graph::of(pipeline);
    let mut direct: BTreeMap<String, UsageCounts> = BTreeMap::new();
    let mut cadences: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut tags: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut unmatched = Vec::new();
    let lower: BTreeMap<String, String> = graph
        .parents
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    for (name, record) in &usage.records {
        let key = resolve_name(pipeline, name)
            .filter(|k| graph.parents.contains_key(k))
            .or_else(|| lower.get(&name.to_lowercase()).cloned());
        let Some(key) = key else {
            unmatched.push(name.clone());
            continue;
        };
        direct.entry(key.clone()).or_default().add(&record.counts);
        if let Some(c) = &record.refresh_cadence {
            cadences.entry(key.clone()).or_default().insert(c.clone());
        }
        tags.entry(key)
            .or_default()
            .extend(record.tags.iter().cloned());
    }

    let sccs = strongly_connected(&graph);
    let cyclic: BTreeSet<String> = sccs
        .iter()
        .filter(|c| c.len() > 1)
        .flatten()
        .cloned()
        .collect();
    let component: BTreeMap<&String, usize> = sccs
        .iter()
        .enumerate()
        .flat_map(|(i, c)| c.iter().map(move |n| (n, i)))
        .collect();

    let mut transitive: BTreeMap<String, UsageAmounts> = BTreeMap::new();
    let mut consumers: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for node in graph.parents.keys() {
        let below = graph.descendants(node);
        let used = below
            .iter()
            .filter(|d| direct.get(*d).is_some_and(|u| !u.is_zero()))
            .count();
        consumers.insert(node.clone(), (below.len(), used));
        if options.attribution == Attribution::DistinctConsumers {
            let mut amounts = UsageAmounts::default();
            for d in &below {
                if let Some(u) = direct.get(d) {
                    amounts.add(&u.amounts(), 1.0);
                }
            }
            transitive.insert(node.clone(), amounts);
        }
    }
    if options.attribution == Attribution::SplitAmongParents {
        // Kept edges: reads between different strongly connected components.
        let kept_parents = |n: &String| -> Vec<String> {
            graph
                .parents
                .get(n)
                .into_iter()
                .flatten()
                .filter(|p| component.get(p) != component.get(n))
                .cloned()
                .collect()
        };
        // Children first: Kahn's algorithm over the reversed, acyclic kept graph.
        let mut pending: BTreeMap<String, usize> = graph
            .parents
            .keys()
            .map(|n| {
                let kids = graph
                    .children
                    .get(n)
                    .into_iter()
                    .flatten()
                    .filter(|c| component.get(*c) != component.get(n))
                    .count();
                (n.clone(), kids)
            })
            .collect();
        let mut ready: BTreeSet<String> = pending
            .iter()
            .filter(|(_, k)| **k == 0)
            .map(|(n, _)| n.clone())
            .collect();
        let mut credited: BTreeMap<String, UsageAmounts> = BTreeMap::new();
        while let Some(node) = ready.pop_first() {
            let mut inflow = credited.get(&node).copied().unwrap_or_default();
            transitive.insert(node.clone(), inflow);
            if let Some(u) = direct.get(&node) {
                inflow.add(&u.amounts(), 1.0);
            }
            let parents = kept_parents(&node);
            let share = if parents.is_empty() {
                0.0
            } else {
                1.0 / parents.len() as f64
            };
            for p in parents {
                credited.entry(p.clone()).or_default().add(&inflow, share);
                if let Some(k) = pending.get_mut(&p) {
                    *k -= 1;
                    if *k == 0 {
                        ready.insert(p);
                    }
                }
            }
        }
    }

    let tables = graph
        .parents
        .keys()
        .map(|node| {
            let d = direct.get(node).copied().unwrap_or_default();
            let t = transitive.get(node).copied().unwrap_or_default();
            let mut all = d.amounts();
            all.add(&t, 1.0);
            let (below, used) = consumers.get(node).copied().unwrap_or((0, 0));
            TableUsage {
                table: node.clone(),
                node: if pipeline.models.contains_key(node) {
                    "model".into()
                } else {
                    "source".into()
                },
                direct: d,
                transitive_downstream: t.rounded(),
                demand: round3(all.demand(&options.weights)),
                downstream_consumers: below,
                used_downstream_consumers: used,
                refresh_cadences: cadences
                    .get(node)
                    .map(|c| c.iter().cloned().collect())
                    .unwrap_or_default(),
                tags: tags
                    .get(node)
                    .map(|c| c.iter().cloned().collect())
                    .unwrap_or_default(),
            }
        })
        .collect();
    unmatched.sort();
    UsageRollup {
        attribution: options.attribution,
        tables,
        unmatched,
        cyclic: cyclic.into_iter().collect(),
    }
}

/// Strongly connected components (iterative Tarjan), each sorted, in a deterministic order.
fn strongly_connected(graph: &Graph) -> Vec<Vec<String>> {
    let nodes: Vec<&String> = graph.parents.keys().collect();
    let position: BTreeMap<&String, usize> =
        nodes.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let edges: Vec<Vec<usize>> = nodes
        .iter()
        .map(|n| {
            graph
                .children
                .get(*n)
                .into_iter()
                .flatten()
                .filter_map(|c| position.get(c).copied())
                .collect()
        })
        .collect();
    let n = nodes.len();
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut next = 0usize;
    let mut out: Vec<Vec<String>> = Vec::new();
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(top) = work.last_mut() {
            let v = top.0;
            if top.1 < edges[v].len() {
                let w = edges[v][top.1];
                top.1 += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    work.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if low[v] == index[v] {
                    let mut members = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        members.push(nodes[w].clone());
                        if w == v {
                            break;
                        }
                    }
                    members.sort();
                    out.push(members);
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve_is_superadditive_above_the_ceiling() {
        let curve = ComplexityCurve::default();
        assert_eq!(curve.cost(0.0), 0.0);
        assert_eq!(curve.cost(8.0), 8.0);
        assert!(curve.cost(24.0) > curve.cost(12.0) * 2.0);
        assert!(curve.cost(-3.0) == 0.0 && curve.cost(f64::NAN) == 0.0);
        let flat = ComplexityCurve {
            exponent: 0.2,
            clean_ceiling: 0.0,
        };
        assert_eq!(flat.cost(5.0), 10.0, "exponents below 1 read as 1");
    }

    #[test]
    fn path_patterns() {
        assert!(path_matches(
            "definitions/cubes/",
            "definitions/cubes/a.sqlx"
        ));
        assert!(!path_matches(
            "definitions/cubes/",
            "definitions/core/a.sqlx"
        ));
        assert!(path_matches(
            "definitions/*/cube_*.sqlx",
            "definitions/x/cube_a.sqlx"
        ));
        assert!(!path_matches(
            "definitions/*/cube_*.sqlx",
            "definitions/x/y/cube_a.sqlx"
        ));
        assert!(path_matches(
            "**/cube_*.sqlx",
            "definitions/x/y/cube_a.sqlx"
        ));
        assert!(!path_matches("", "anything"));
    }

    #[test]
    fn errors_never_echo_values() {
        let err = parse_usage_csv("table_name,query_count\norders,secret-value\n").unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("secret"), "{text}");
        assert_eq!(
            err,
            UsageError::BadCount {
                row: 1,
                column: "query_count".into()
            }
        );
        let err =
            parse_usage_json(r#"[{"table_name": "t", "report_views": "hunter2"}]"#).unwrap_err();
        assert!(!err.to_string().contains("hunter2"));
        let err = parse_usage_json(r#"{"t": {"query_count": -4}}"#).unwrap_err();
        assert!(!err.to_string().contains("-4"));
    }

    #[test]
    fn tarjan_finds_cycles() {
        let mut parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (c, p) in [("a", "b"), ("b", "a"), ("c", "a")] {
            parents.entry(c.into()).or_default().insert(p.into());
            parents.entry(p.into()).or_default();
            children.entry(p.into()).or_default().insert(c.into());
            children.entry(c.into()).or_default();
        }
        let sccs = strongly_connected(&Graph { parents, children });
        assert!(sccs.contains(&vec!["a".to_string(), "b".to_string()]));
        assert!(sccs.contains(&vec!["c".to_string()]));
    }
}
