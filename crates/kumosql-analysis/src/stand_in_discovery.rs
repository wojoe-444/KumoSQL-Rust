//! Stand-in discovery: root tables that look like copies of each other.
//!
//! Two external tables (Dataform declarations, sources, or tables read but never written) can
//! hold the same rows while sharing no upstream lineage in the project: a legacy copy and its
//! curated replacement, a raw export and the table it was exported from. Lineage-based analyses
//! cannot link them. [`discover_stand_ins`] proposes such pairs from three kinds of evidence:
//!
//! * **names**: the same table name in another dataset, or the same core name tokens once noise
//!   words (`legacy`, `raw`, `stg`, `v2`, ...) are removed;
//! * **columns**: shared column names weighted by rarity (a column most roots have, such as
//!   `id`, says little), with type families compared when a schema gives types;
//! * **modulo-swap twins**: readers of the two tables that become the same query, the same `WITH`
//!   table or a near-duplicate query once one table is substituted for the other.
//!
//! Every candidate is an **unverified hypothesis**. A draft `kumosql/stand-in/v1` contract
//! ([`draft_stand_in_contract`]) is only a document to review: its description says it is
//! unverified, and nothing here admits it into a proof or a plan. Nothing reads a file, runs a
//! query or opens a connection; equal inputs give equal output.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use kumosql_contracts::stand_in::{
    ColumnMapping, KeyColumn, KeyCoverage, StandInContract, StandInMode, STAND_IN_SCHEMA,
};
use kumosql_core::parallel::{par_map_balanced, par_map_ordered};
use kumosql_pipeline::{ModelKind, Pipeline, SchemaFile};
use kumosql_sql::ast::{Ident, ObjectName, Query, TableFactor};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::duplicates::{
    build_raw_near_variant, collect_query_sites, filtered_unwrapped, jaccard as shingle_jaccard,
    Fingerprinted, ShingleInterner,
};

/// Bounded batch size for parallel per-root preprocessing chunks so deadlines are honored promptly.
const ROOT_CHUNK: usize = 64;
/// Bounded batch size for parallel candidate-pair evaluation chunks so deadlines are honored promptly.
const PAIR_CHUNK: usize = 64;
/// Minimum items per parallel chunk passed to `kumosql_core::parallel`.
const MIN_PAR_CHUNK: usize = 4;

/// The sentence every draft contract's description starts with.
pub const UNVERIFIED_NOTE: &str =
    "Unverified suggestion from kumosql suggest-tests: run check_sql before saving.";

/// The table name readers are rewritten to while their fingerprints are compared.
const SWAP: &str = "__kumo_swap__";

/// Options of [`discover_stand_ins`].
#[derive(Debug, Clone)]
pub struct DiscoveryOptions<'a> {
    /// The least confidence a candidate needs (default 0.5).
    pub min_confidence: f64,
    /// Most candidate pairs compared after blocking (default 2000).
    pub max_pairs: usize,
    /// Most partners one root is compared with (default 20).
    pub max_partners_per_root: usize,
    /// Most readers of one root fingerprinted for twins (default 50).
    pub max_readers_per_root: usize,
    /// The least similarity of a near twin (default 0.6: a twin only adds evidence, weighted
    /// by its similarity; names or columns must still link the tables).
    pub near_threshold: f64,
    /// The smallest query (in AST nodes) compared for twins (default 8).
    pub min_nodes: usize,
    /// Stop comparing pairs once this passes; the report is then `timed_out`.
    pub deadline: Option<Instant>,
    /// Typed columns beyond the pipeline's declared schema.
    pub schema: Option<&'a SchemaFile>,
    /// Pairs already covered by a supplied contract, as `(min, max)` of the two keys: reported
    /// with `already_declared` and never scored again.
    pub known_pairs: BTreeSet<(String, String)>,
}

impl Default for DiscoveryOptions<'_> {
    fn default() -> Self {
        DiscoveryOptions {
            min_confidence: 0.5,
            max_pairs: 2_000,
            max_partners_per_root: 20,
            max_readers_per_root: 50,
            near_threshold: 0.6,
            min_nodes: 8,
            deadline: None,
            schema: None,
            known_pairs: BTreeSet::new(),
        }
    }
}

/// A column of a root table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootColumn {
    /// Lower case.
    pub name: String,
    /// The declared or snapshot type, upper case; `None` when only readers show the column.
    pub data_type: Option<String>,
    /// Known only from what readers read.
    pub inferred: bool,
}

/// A table the project reads and never writes: a declaration, a source, or an external table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootTable {
    /// The resolved pipeline key.
    pub key: String,
    pub columns: Vec<RootColumn>,
    /// Models that read it directly, sorted.
    pub readers: Vec<String>,
    /// Declared unique keys.
    pub unique_keys: Vec<Vec<String>>,
}

impl RootTable {
    fn column(&self, name: &str) -> Option<&RootColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    fn all_inferred(&self) -> bool {
        !self.columns.is_empty() && self.columns.iter().all(|c| c.inferred)
    }
}

/// The key columns a draft contract joins on, and where they came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyChoice {
    pub columns: Vec<String>,
    /// `declared_key` or `id_convention`.
    pub source: &'static str,
}

/// One column matched across the two tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnPair {
    pub stand_in: String,
    pub canonical: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_stand_in: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_canonical: Option<String>,
    pub compatible: bool,
}

/// Two readers that match once one table is substituted for the other.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TwinPair {
    pub stand_in_model: String,
    pub canonical_model: String,
    /// Where the match is: `query`, `cte:<name>`, `subquery:<alias>`.
    pub location: String,
    /// `congruent` (the whole query), `exact_cte` (a part of it) or `near`.
    pub kind: &'static str,
    pub similarity: f64,
}

/// How strongly the evidence links the two tables, each in `[0, 1]`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StandInEvidence {
    pub name: f64,
    pub columns: f64,
    pub twins: f64,
    pub matched_columns: usize,
    /// Columns both tables have under incompatible types.
    pub type_conflicts: Vec<String>,
    /// A side's columns are known only from what its readers read.
    pub columns_inferred: bool,
}

/// A pair of root tables that may hold the same rows. Always a hypothesis.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StandInCandidate {
    /// `si-` and 16 hex digits of the pair.
    pub id: String,
    /// The table proposed for retirement.
    pub stand_in: String,
    pub canonical: String,
    /// What decided which table is the stand-in: `name_tokens`, `readers`, `columns` or
    /// `lexical`.
    pub direction_basis: &'static str,
    pub confidence: f64,
    pub evidence: StandInEvidence,
    pub keys: Option<KeyChoice>,
    pub column_map: Vec<ColumnPair>,
    pub twins: Vec<TwinPair>,
    /// The readers of the stand-in, sorted.
    pub stand_in_readers: Vec<String>,
    /// A supplied contract already covers the pair.
    pub already_declared: bool,
}

/// The result of [`discover_stand_ins`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DiscoveryReport {
    /// Most confident first, then by id.
    pub candidates: Vec<StandInCandidate>,
    /// Root tables with at least one reader.
    pub roots: usize,
    pub pairs_compared: usize,
    /// Why pairs or roots were left out, by reason.
    pub skipped: BTreeMap<String, usize>,
    /// The deadline passed before every pair was compared.
    pub timed_out: bool,
}

// ---------------------------------------------------------------------------------- roots

/// Every table the project reads and never writes, with at least one reader: declarations,
/// sources and external tables, sorted by key.
pub fn root_tables(pipeline: &Pipeline, schema: Option<&SchemaFile>) -> Vec<RootTable> {
    let reads = pipeline.table_reads();
    let written: BTreeSet<String> = pipeline
        .table_writes()
        .values()
        .flatten()
        .map(|t| t.to_lowercase())
        .collect();
    let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model, tables) in &reads {
        if !pipeline.models.contains_key(model) {
            continue;
        }
        for table in tables {
            let key = pipeline
                .resolve(table)
                .unwrap_or_else(|| table.to_lowercase());
            if &key != model {
                readers.entry(key).or_default().insert(model.clone());
            }
        }
    }
    let is_root = |key: &str| match pipeline.models.get(key) {
        Some(model) => model.kind == ModelKind::Declaration,
        None => true,
    };
    let consumed = pipeline.consumed_columns();
    let mut out = Vec::new();
    for (key, models) in readers {
        if !is_root(&key) || written.contains(&key.to_lowercase()) || models.is_empty() {
            continue;
        }
        let mut columns: Vec<RootColumn> = Vec::new();
        let mut push = |name: &str, data_type: Option<String>, inferred: bool| {
            let name = name.to_lowercase();
            if !name.is_empty() && name != "*" && !columns.iter().any(|c| c.name == name) {
                columns.push(RootColumn {
                    name,
                    data_type: data_type
                        .map(|t| t.trim().to_uppercase())
                        .filter(|t| !t.is_empty()),
                    inferred,
                });
            }
        };
        if let Some(declared) = pipeline.source_schema.get(&key) {
            for (name, data_type) in declared {
                push(name, Some(data_type.clone()), false);
            }
        }
        if let Some(fields) = schema.and_then(|s| s.fields(&key)) {
            for field in fields {
                push(&field.name, field.field_type.clone(), false);
            }
        }
        for model in &models {
            for column in consumed.get(model).into_iter().flatten() {
                let table = pipeline
                    .resolve(&column.table)
                    .unwrap_or_else(|| column.table.to_lowercase());
                if table == key {
                    push(&column.column, None, true);
                }
            }
        }
        columns.sort_by(|a, b| a.name.cmp(&b.name));
        out.push(RootTable {
            unique_keys: pipeline
                .source_unique_keys
                .get(&key)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.into_iter().map(|c| c.to_lowercase()).collect())
                .collect(),
            key,
            columns,
            readers: models.into_iter().collect(),
        });
    }
    out
}

// ---------------------------------------------------------------------------------- similarity

const NOISE: &[&str] = &[
    "raw",
    "stg",
    "staging",
    "src",
    "source",
    "ext",
    "external",
    "legacy",
    "old",
    "new",
    "tmp",
    "temp",
    "bak",
    "backup",
    "copy",
    "curated",
    "clean",
    "cleaned",
    "prod",
    "dev",
    "final",
    "latest",
    "deprecated",
    "archive",
    "canonical",
];
const RETIRE: &[&str] = &[
    "legacy",
    "old",
    "tmp",
    "temp",
    "bak",
    "backup",
    "copy",
    "deprecated",
    "archive",
    "v1",
];
const KEEP: &[&str] = &["curated", "clean", "cleaned", "prod", "canonical", "latest"];

/// Lower-case tokens of `name`: split on `_`, `-`, digit runs and case changes; version tokens
/// (`v2`) stay whole.
fn tokens(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in name.split(['_', '-', ' ', '.']) {
        let mut current = String::new();
        let mut prev: Option<char> = None;
        for c in part.chars() {
            let boundary = match prev {
                Some(p) => {
                    (p.is_ascii_lowercase() && c.is_ascii_uppercase())
                        || (p.is_ascii_digit() != c.is_ascii_digit()
                            && !(current.eq_ignore_ascii_case("v") && c.is_ascii_digit()))
                }
                None => false,
            };
            if boundary && !current.is_empty() {
                out.push(current.to_lowercase());
                current.clear();
            }
            current.push(c);
            prev = Some(c);
        }
        if !current.is_empty() {
            out.push(current.to_lowercase());
        }
    }
    out
}

fn is_version(token: &str) -> bool {
    token.len() > 1 && token.starts_with('v') && token[1..].chars().all(|c| c.is_ascii_digit())
}

fn last_part(key: &str) -> &str {
    key.rsplit('.').next().unwrap_or(key)
}

/// The tokens of a table's own name, noise and versions removed.
fn core_tokens(key: &str) -> BTreeSet<String> {
    tokens(last_part(key))
        .into_iter()
        .filter(|t| {
            !NOISE.contains(&t.as_str()) && !is_version(t) && !t.chars().all(|c| c.is_ascii_digit())
        })
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let current = row[j];
            row[j] = (row[j] + 1)
                .min(row[j - 1] + 1)
                .min(prev + usize::from(a[i - 1] != b[j - 1]));
            prev = current;
        }
    }
    row[b.len()]
}

/// How alike two table names are, in `[0, 1]`.
pub fn name_similarity(a: &str, b: &str) -> f64 {
    if a.eq_ignore_ascii_case(b) {
        return 0.0;
    }
    if last_part(a).eq_ignore_ascii_case(last_part(b)) {
        return 1.0;
    }
    let (ta, tb) = (core_tokens(a), core_tokens(b));
    if !ta.is_empty() && ta == tb {
        return 0.9;
    }
    let j = jaccard(&ta, &tb);
    if j > 0.0 {
        return round3(0.8 * j);
    }
    let ca: String = ta.iter().cloned().collect::<Vec<_>>().join("_");
    let cb: String = tb.iter().cloned().collect::<Vec<_>>().join("_");
    let longest = ca.chars().count().max(cb.chars().count());
    if longest == 0 {
        return 0.0;
    }
    let score = 0.7 * (1.0 - levenshtein(&ca, &cb) as f64 / longest as f64);
    if score >= 0.5 {
        round3(score)
    } else {
        0.0
    }
}

/// The family of a BigQuery type: matched columns of one family are compatible.
fn type_family(data_type: &str) -> String {
    let base = data_type
        .split(['(', '<'])
        .next()
        .unwrap_or(data_type)
        .trim()
        .to_uppercase();
    match base.as_str() {
        "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" | "NUMERIC"
        | "BIGNUMERIC" | "DECIMAL" | "BIGDECIMAL" | "FLOAT64" | "FLOAT" => "numeric".into(),
        "STRING" => "string".into(),
        "BYTES" => "bytes".into(),
        "DATE" | "DATETIME" | "TIMESTAMP" | "TIME" => "temporal".into(),
        "BOOL" | "BOOLEAN" => "bool".into(),
        "JSON" => "json".into(),
        _ => data_type.trim().to_uppercase(),
    }
}

fn compatible(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => type_family(a) == type_family(b),
        _ => true,
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Column weights: a smoothed inverse document frequency over the roots, so a column every root
/// has (`id`, `updated_at`) weighs less than one few roots have.
struct ColumnWeights {
    roots: usize,
    frequency: BTreeMap<String, usize>,
}

impl ColumnWeights {
    fn new(roots: &[RootTable]) -> Self {
        let mut frequency: BTreeMap<String, usize> = BTreeMap::new();
        for root in roots {
            for column in &root.columns {
                *frequency.entry(column.name.clone()).or_default() += 1;
            }
        }
        ColumnWeights {
            roots: roots.len().max(1),
            frequency,
        }
    }

    fn weight(&self, column: &str) -> f64 {
        let df = self.frequency.get(column).copied().unwrap_or(1).max(1);
        (1.0 + self.roots as f64 / df as f64).ln()
    }

    /// Too common to link two roots: more than half of them have it (only with four or more
    /// roots, where that says something).
    fn common(&self, column: &str) -> bool {
        self.roots >= 4 && self.frequency.get(column).copied().unwrap_or(0) * 2 > self.roots
    }
}

/// `(score, matched, type conflicts, inferred)` of the columns of `a` and `b`.
///
/// Both `a.columns` and `b.columns` must be sorted by `name` (guaranteed by [`root_tables`]).
fn column_similarity(
    a: &RootTable,
    b: &RootTable,
    weights: &ColumnWeights,
) -> (f64, usize, Vec<String>, bool) {
    let mut matched = 0usize;
    let mut conflicts = Vec::new();
    let mut gained = 0.0;
    let mut total_union = 0.0;
    let mut total_a = 0.0;
    let mut total_b = 0.0;
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.columns.len() && ib < b.columns.len() {
        let ca = &a.columns[ia];
        let cb = &b.columns[ib];
        match ca.name.cmp(&cb.name) {
            std::cmp::Ordering::Less => {
                let w = weights.weight(&ca.name);
                total_a += w;
                total_union += w;
                ia += 1;
            }
            std::cmp::Ordering::Greater => {
                let w = weights.weight(&cb.name);
                total_b += w;
                total_union += w;
                ib += 1;
            }
            std::cmp::Ordering::Equal => {
                let w = weights.weight(&ca.name);
                total_a += w;
                total_b += w;
                total_union += w;
                matched += 1;
                if compatible(ca.data_type.as_deref(), cb.data_type.as_deref()) {
                    gained += w;
                } else {
                    gained += 0.5 * w;
                    conflicts.push(ca.name.clone());
                }
                ia += 1;
                ib += 1;
            }
        }
    }
    while ia < a.columns.len() {
        let w = weights.weight(&a.columns[ia].name);
        total_a += w;
        total_union += w;
        ia += 1;
    }
    while ib < b.columns.len() {
        let w = weights.weight(&b.columns[ib].name);
        total_b += w;
        total_union += w;
        ib += 1;
    }
    let inferred = a.all_inferred() || b.all_inferred();
    let total: f64 = if inferred {
        // containment over the side known only from its readers (the smaller when both are)
        match (a.all_inferred(), b.all_inferred()) {
            (true, false) => total_a,
            (false, true) => total_b,
            _ if a.columns.len() <= b.columns.len() => total_a,
            _ => total_b,
        }
    } else {
        total_union
    };
    let score = if total > 0.0 { gained / total } else { 0.0 };
    (round3(score.min(1.0)), matched, conflicts, inferred)
}

// ---------------------------------------------------------------------------------- twins

/// `query` with every read of `root` renamed to the swap placeholder, keeping the alias the
/// columns are qualified with. `None` when it does not read `root` or reads it under a name the
/// pipeline does not resolve.
fn swapped(pipeline: &Pipeline, query: &Query, root: &str) -> Option<Query> {
    let mut out = query.clone();
    let mut hit = false;
    out.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        if let TableFactor::Table { name, alias, .. } = factor {
            let written = name.parts().join(".");
            let key = pipeline
                .resolve(&written)
                .unwrap_or_else(|| written.to_lowercase());
            if key == root {
                let kept = alias.clone().unwrap_or_else(|| {
                    Ident::new(name.parts().last().cloned().unwrap_or_default())
                });
                *name = ObjectName::new([SWAP]);
                *alias = Some(kept);
                hit = true;
            }
        }
    });
    hit.then_some(out)
}

/// The readers of `root` eligible for modulo-swap twin comparison, rewritten to read the
/// placeholder, by model.
///
/// Stable-per-query clock calls (`CURRENT_DATE`, `CURRENT_TIMESTAMP`, `CURRENT_DATETIME`,
/// `CURRENT_TIME`, etc.) are allowed so reporting models that filter on today's date stay
/// eligible for structural twin comparison. Only per-row volatile and sampling calls (`RAND`,
/// `GENERATE_UUID`, `TABLESAMPLE`, etc.) are skipped here; prover soundness checks are unchanged.
fn swapped_readers(pipeline: &Pipeline, root: &RootTable, limit: usize) -> BTreeMap<String, Query> {
    let mut out = BTreeMap::new();
    for reader in root.readers.iter().take(limit) {
        let Some(query) = pipeline.model_query(reader) else {
            continue;
        };
        let nondet = kumosql_prover::volatile::scan_query(query);
        if !nondet.per_row.is_empty() || nondet.sampling {
            continue;
        }
        if let Some(q) = swapped(pipeline, query, &root.key) {
            out.insert(reader.clone(), q);
        }
    }
    out
}

/// A precomputed exact SELECT site for one reader of a root table.
struct ExactSite {
    model: String,
    location: String,
    fp_id: u32,
    /// Sorted, deduplicated fingerprint IDs of enclosing SELECT sites in the same reader.
    ancestor_fp_ids: Vec<u32>,
}

/// A precomputed near-duplicate SELECT site referencing a deduplicated [`InternedVariant`].
struct NearSite {
    model: String,
    location: String,
    fp_id: u32,
    variant_idx: usize,
}

/// A unique SELECT fingerprint's canonicalized, interned near-duplicate signature.
struct InternedVariant {
    layer_id: u32,
    shingles: Vec<u32>,
}

/// Precomputed exact and near-duplicate reader signatures for one root table.
#[derive(Default)]
struct RootSignature {
    models: BTreeSet<String>,
    exact_sites: Vec<ExactSite>,
    /// Indices into `exact_sites`, grouped and sorted by `fp_id`.
    exact_by_fp: Vec<(u32, Vec<usize>)>,
    /// Near-duplicate sites grouped and sorted by `source_id`.
    near_by_source: Vec<(u32, Vec<NearSite>)>,
    /// Distinct `fp_id`s seen on this root (for fast blocking).
    blocking_fps: Vec<u32>,
}

/// Compare two precomputed root signatures directly without AST cloning or re-fingerprinting,
/// keeping each stand-in reader once at its best 1-to-1 match (`congruent`, `exact_cte`, `near`).
fn twins_precomputed(
    stand_in: &RootSignature,
    canonical: &RootSignature,
    variants: &[InternedVariant],
    threshold: f64,
) -> Vec<TwinPair> {
    if stand_in.models.is_empty() || canonical.models.is_empty() {
        return Vec::new();
    }
    // a reader of both tables is not a twin of anything
    let shared_models: BTreeSet<&str> = stand_in
        .models
        .iter()
        .filter(|m| canonical.models.contains(*m))
        .map(String::as_str)
        .collect();
    let is_excluded = |m: &str| !shared_models.is_empty() && shared_models.contains(m);

    let mut found: Vec<TwinPair> = Vec::new();
    let push = |out: &mut Vec<TwinPair>,
                a_model: &str,
                a_loc: &str,
                b_model: &str,
                b_loc: &str,
                kind: &'static str,
                sim: f64| {
        let location = if a_loc == b_loc {
            a_loc.to_string()
        } else {
            format!("{a_loc} / {b_loc}")
        };
        out.push(TwinPair {
            stand_in_model: a_model.to_string(),
            canonical_model: b_model.to_string(),
            location,
            kind,
            similarity: round3(sim),
        });
    };

    // 1. Exact matches via sorted two-pointer merge on `fp_id`.
    let (mut ia, mut ib) = (0usize, 0usize);
    let mut fp_counts_cache: Option<HashMap<u32, usize>> = None;
    while ia < stand_in.exact_by_fp.len() && ib < canonical.exact_by_fp.len() {
        let (fpa, ref idxs_a) = stand_in.exact_by_fp[ia];
        let (fpb, ref idxs_b) = canonical.exact_by_fp[ib];
        match fpa.cmp(&fpb) {
            std::cmp::Ordering::Less => ia += 1,
            std::cmp::Ordering::Greater => ib += 1,
            std::cmp::Ordering::Equal => {
                let left: Vec<&ExactSite> = idxs_a
                    .iter()
                    .map(|&idx| &stand_in.exact_sites[idx])
                    .filter(|s| !is_excluded(&s.model))
                    .collect();
                let right: Vec<&ExactSite> = idxs_b
                    .iter()
                    .map(|&idx| &canonical.exact_sites[idx])
                    .filter(|s| !is_excluded(&s.model))
                    .collect();
                if !left.is_empty() && !right.is_empty() {
                    let mut maximal = true;
                    let first_anc = &left[0].ancestor_fp_ids;
                    if !first_anc.is_empty() {
                        let counts = fp_counts_cache.get_or_insert_with(|| {
                            let mut counts: HashMap<u32, usize> = HashMap::new();
                            for s in &stand_in.exact_sites {
                                if !is_excluded(&s.model) {
                                    *counts.entry(s.fp_id).or_default() += 1;
                                }
                            }
                            for s in &canonical.exact_sites {
                                if !is_excluded(&s.model) {
                                    *counts.entry(s.fp_id).or_default() += 1;
                                }
                            }
                            counts
                        });
                        if first_anc.iter().any(|anc| {
                            counts.get(anc).copied().unwrap_or(0) > 1
                                && left
                                    .iter()
                                    .chain(right.iter())
                                    .all(|m| m.ancestor_fp_ids.binary_search(anc).is_ok())
                        }) {
                            maximal = false;
                        }
                    }
                    if maximal {
                        for a in &left {
                            for b in &right {
                                let kind = if a.location == "query" && b.location == "query" {
                                    "congruent"
                                } else {
                                    "exact_cte"
                                };
                                push(
                                    &mut found,
                                    &a.model,
                                    &a.location,
                                    &b.model,
                                    &b.location,
                                    kind,
                                    1.0,
                                );
                            }
                        }
                    }
                }
                ia += 1;
                ib += 1;
            }
        }
    }

    // 2. Near matches via sorted two-pointer merge on `source_id` and direct shingle Jaccard.
    // Because models in `shared_models` are excluded, every cross-side pair comes from distinct
    // models, so neither site can be nested inside the other.
    let (mut sa, mut sb) = (0usize, 0usize);
    while sa < stand_in.near_by_source.len() && sb < canonical.near_by_source.len() {
        let (src_a, ref list_a) = stand_in.near_by_source[sa];
        let (src_b, ref list_b) = canonical.near_by_source[sb];
        match src_a.cmp(&src_b) {
            std::cmp::Ordering::Less => sa += 1,
            std::cmp::Ordering::Greater => sb += 1,
            std::cmp::Ordering::Equal => {
                for a in list_a {
                    if is_excluded(&a.model) {
                        continue;
                    }
                    let va = &variants[a.variant_idx];
                    for b in list_b {
                        if is_excluded(&b.model) || a.fp_id == b.fp_id {
                            continue;
                        }
                        let vb = &variants[b.variant_idx];
                        if va.layer_id == vb.layer_id {
                            continue;
                        }
                        let (small, large) = if va.shingles.len() <= vb.shingles.len() {
                            (va.shingles.len(), vb.shingles.len())
                        } else {
                            (vb.shingles.len(), va.shingles.len())
                        };
                        if (small as f64) < threshold * large as f64 {
                            continue;
                        }
                        let sim = shingle_jaccard(&va.shingles, &vb.shingles);
                        if sim >= threshold {
                            push(
                                &mut found,
                                &a.model,
                                &a.location,
                                &b.model,
                                &b.location,
                                "near",
                                sim,
                            );
                        }
                    }
                }
                sa += 1;
                sb += 1;
            }
        }
    }

    select_best_twins(found)
}

fn select_best_twins(mut found: Vec<TwinPair>) -> Vec<TwinPair> {
    // each stand-in reader once, at its best match (congruent, then exact, then near)
    let rank = |t: &TwinPair| match t.kind {
        "congruent" => 0,
        "exact_cte" => 1,
        _ => 2,
    };
    found.sort_by(|x, y| {
        x.stand_in_model
            .cmp(&y.stand_in_model)
            .then(rank(x).cmp(&rank(y)))
            .then(y.similarity.total_cmp(&x.similarity))
            .then(x.canonical_model.cmp(&y.canonical_model))
            .then(x.location.cmp(&y.location))
    });
    let mut seen_a: BTreeSet<String> = BTreeSet::new();
    let mut seen_b: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for twin in found {
        if seen_a.contains(&twin.stand_in_model) || seen_b.contains(&twin.canonical_model) {
            continue;
        }
        seen_a.insert(twin.stand_in_model.clone());
        seen_b.insert(twin.canonical_model.clone());
        out.push(twin);
    }
    out
}

fn twin_weight(t: &TwinPair) -> f64 {
    match t.kind {
        "congruent" => 1.0,
        "exact_cte" => 0.9,
        _ => t.similarity,
    }
}

// ---------------------------------------------------------------------------------- pairs

fn pair_id(stand_in: &str, canonical: &str) -> String {
    let digest = Sha256::digest(format!("{stand_in}\0{canonical}").as_bytes());
    format!("si-{}", &hex::encode(digest)[..16])
}

fn ordered(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Retire-class minus keep-class tokens of the whole key (dataset and name).
fn retire_score(key: &str) -> i32 {
    tokens(key)
        .iter()
        .map(|t| {
            if RETIRE.contains(&t.as_str()) {
                1
            } else if KEEP.contains(&t.as_str())
                || (is_version(t) && t[1..].parse::<u32>().is_ok_and(|v| v >= 2))
            {
                -1
            } else {
                0
            }
        })
        .sum()
}

/// `(stand_in, canonical, basis)`.
fn direction<'r>(
    a: &'r RootTable,
    b: &'r RootTable,
) -> (&'r RootTable, &'r RootTable, &'static str) {
    let (sa, sb) = (retire_score(&a.key), retire_score(&b.key));
    if sa != sb {
        return if sa > sb {
            (a, b, "name_tokens")
        } else {
            (b, a, "name_tokens")
        };
    }
    if a.readers.len() != b.readers.len() {
        return if a.readers.len() < b.readers.len() {
            (a, b, "readers")
        } else {
            (b, a, "readers")
        };
    }
    if a.columns.len() != b.columns.len() {
        return if a.columns.len() < b.columns.len() {
            (a, b, "columns")
        } else {
            (b, a, "columns")
        };
    }
    if a.key > b.key {
        (a, b, "lexical")
    } else {
        (b, a, "lexical")
    }
}

fn singular(word: &str) -> String {
    if let Some(stem) = word.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = word.strip_suffix('s').filter(|s| !s.ends_with('s')) {
        stem.to_string()
    } else {
        word.to_string()
    }
}

fn key_choice(stand_in: &RootTable, canonical: &RootTable) -> Option<KeyChoice> {
    let on_both = |cols: &[String]| {
        !cols.is_empty()
            && cols
                .iter()
                .all(|c| stand_in.column(c).is_some() && canonical.column(c).is_some())
    };
    for keys in canonical.unique_keys.iter().chain(&stand_in.unique_keys) {
        if on_both(keys) {
            return Some(KeyChoice {
                columns: keys.clone(),
                source: "declared_key",
            });
        }
    }
    let name = last_part(&canonical.key).to_lowercase();
    let core: Vec<String> = core_tokens(&canonical.key).into_iter().collect();
    let mut names = vec!["id".to_string(), format!("{}_id", singular(&name))];
    if !core.is_empty() {
        names.push(format!("{}_id", singular(&core.join("_"))));
    }
    names
        .into_iter()
        .find(|c| on_both(std::slice::from_ref(c)))
        .map(|c| KeyChoice {
            columns: vec![c],
            source: "id_convention",
        })
}

fn deadline_passed(options: &DiscoveryOptions<'_>) -> bool {
    options.deadline.is_some_and(|d| Instant::now() >= d)
}

struct ScoredPair {
    i: usize,
    j: usize,
    shared_count: usize,
    priority: f64,
    s_name: f64,
    s_cols: f64,
    matched: usize,
    conflicts: Vec<String>,
    inferred: bool,
}

enum PairOutcome {
    Candidate(Box<StandInCandidate>),
    Skipped(&'static str),
}

struct RootSites<'a> {
    readers: Vec<(&'a String, Vec<Fingerprinted<'a>>)>,
    text_cache: HashMap<String, (String, Option<String>)>,
}

/// Propose stand-in pairs among the root tables of `pipeline`. See the module documentation.
pub fn discover_stand_ins(pipeline: &Pipeline, options: &DiscoveryOptions<'_>) -> DiscoveryReport {
    let roots = root_tables(pipeline, options.schema);
    let mut report = DiscoveryReport {
        roots: roots.len(),
        ..DiscoveryReport::default()
    };
    let weights = ColumnWeights::new(&roots);
    let skip = |reason: &str, n: usize, report: &mut DiscoveryReport| {
        if n > 0 {
            *report.skipped.entry(reason.to_string()).or_default() += n;
        }
    };

    if roots.is_empty() {
        return report;
    }

    // Phase 1: swapped readers, once per root, in bounded parallel chunks.
    let mut swapped_by_root: Vec<BTreeMap<String, Query>> = Vec::with_capacity(roots.len());
    for chunk in roots.chunks(ROOT_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", roots.len() - swapped_by_root.len(), &mut report);
            return report;
        }
        let part = par_map_balanced(chunk, MIN_PAR_CHUNK, |root| {
            swapped_readers(pipeline, root, options.max_readers_per_root)
        });
        swapped_by_root.extend(part);
    }

    // Phase 2: extract fingerprinted SELECT sites once per root in bounded parallel chunks.
    let mut sites_by_root: Vec<RootSites<'_>> = Vec::with_capacity(roots.len());
    for chunk in swapped_by_root.chunks(ROOT_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", roots.len() - sites_by_root.len(), &mut report);
            return report;
        }
        let chunk_refs: Vec<&BTreeMap<String, Query>> = chunk.iter().collect();
        let part = par_map_balanced(&chunk_refs, MIN_PAR_CHUNK, |reader_map| {
            let mut cte_plain_cache: HashMap<usize, String> = HashMap::new();
            let mut text_cache: HashMap<String, (String, Option<String>)> = HashMap::new();
            let readers: Vec<(&String, Vec<Fingerprinted<'_>>)> = reader_map
                .iter()
                .map(|(model, query)| {
                    let found = collect_query_sites(
                        query,
                        options.min_nodes,
                        &mut cte_plain_cache,
                        &mut text_cache,
                    );
                    (model, found)
                })
                .collect();
            RootSites {
                readers,
                text_cache,
            }
        });
        sites_by_root.extend(part);
    }

    // Phase 3: collect unique fingerprints in deterministic order and assign `fp_id`.
    let mut fp_meta: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();
    for (ri, root_sites) in sites_by_root.iter().enumerate() {
        for (mi, (_, raw_sites)) in root_sites.readers.iter().enumerate() {
            for (si, f) in raw_sites.iter().enumerate() {
                if f.size >= options.min_nodes {
                    fp_meta
                        .entry(f.fingerprint.as_str())
                        .or_insert((ri, mi, si));
                }
            }
        }
    }
    let mut fp_to_id: HashMap<&str, u32> = HashMap::with_capacity(fp_meta.len());
    let mut unique_sites: Vec<(
        &Fingerprinted<'_>,
        &HashMap<String, (String, Option<String>)>,
    )> = Vec::with_capacity(fp_meta.len());
    for (id, (fp, (ri, mi, si))) in fp_meta.into_iter().enumerate() {
        fp_to_id.insert(fp, id as u32);
        let rs = &sites_by_root[ri];
        unique_sites.push((&rs.readers[mi].1[si], &rs.text_cache));
    }

    // Compute raw near-duplicate variants once per unique fingerprint in bounded parallel chunks.
    let mut raw_variants = Vec::with_capacity(unique_sites.len());
    for chunk in unique_sites.chunks(ROOT_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", roots.len(), &mut report);
            return report;
        }
        let part = par_map_balanced(chunk, MIN_PAR_CHUNK, |(f, text_cache)| {
            let mut local_fp_cache: HashMap<String, String> = HashMap::new();
            build_raw_near_variant(f, text_cache, &mut local_fp_cache, options.min_nodes)
        });
        raw_variants.extend(part);
    }

    // Phase 4: intern shingles, sources, and layer keys sequentially in deterministic `fp_id` order.
    let mut interner = ShingleInterner::new();
    let mut source_ids: HashMap<(BTreeSet<String>, String), u32> = HashMap::new();
    let mut layer_ids: HashMap<String, u32> = HashMap::new();
    let mut variants: Vec<InternedVariant> = Vec::new();
    let mut fp_to_near: Vec<Option<(u32, usize)>> = Vec::with_capacity(raw_variants.len());
    for raw_opt in raw_variants {
        let Some(raw) = raw_opt else {
            fp_to_near.push(None);
            continue;
        };
        let next_src = source_ids.len() as u32;
        let source_id = *source_ids.entry(raw.sources).or_insert(next_src);
        let next_layer = layer_ids.len() as u32;
        let layer_id = *layer_ids.entry(raw.layer_key).or_insert(next_layer);
        let shingles = interner.intern_sorted(raw.raw_shingles);
        let variant_idx = variants.len();
        variants.push(InternedVariant { layer_id, shingles });
        fp_to_near.push(Some((source_id, variant_idx)));
    }

    // Build per-root precomputed signatures.
    let mut root_sigs: Vec<RootSignature> = Vec::with_capacity(roots.len());
    for (ri, root_sites) in sites_by_root.iter().enumerate() {
        let mut sig = RootSignature::default();
        let mut exact_map: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        let mut near_map: BTreeMap<u32, Vec<NearSite>> = BTreeMap::new();
        let mut block_set: BTreeSet<u32> = BTreeSet::new();
        for model in swapped_by_root[ri].keys() {
            sig.models.insert(model.clone());
        }
        for (model, raw_sites) in &root_sites.readers {
            let active = filtered_unwrapped(raw_sites, options.min_nodes);
            let fp_of_addr: HashMap<usize, u32> = active
                .iter()
                .map(|f| {
                    (
                        f.site.select as *const _ as usize,
                        fp_to_id[f.fingerprint.as_str()],
                    )
                })
                .collect();
            for f in active {
                let fp_id = fp_to_id[f.fingerprint.as_str()];
                block_set.insert(fp_id);
                let mut ancestor_fp_ids: Vec<u32> = f
                    .site
                    .ancestors
                    .iter()
                    .filter_map(|anc| fp_of_addr.get(anc).copied())
                    .collect();
                ancestor_fp_ids.sort_unstable();
                ancestor_fp_ids.dedup();
                let site_idx = sig.exact_sites.len();
                sig.exact_sites.push(ExactSite {
                    model: (*model).clone(),
                    location: f.site.location.clone(),
                    fp_id,
                    ancestor_fp_ids,
                });
                exact_map.entry(fp_id).or_default().push(site_idx);
                if let Some((source_id, variant_idx)) = fp_to_near[fp_id as usize] {
                    near_map.entry(source_id).or_default().push(NearSite {
                        model: (*model).clone(),
                        location: f.site.location.clone(),
                        fp_id,
                        variant_idx,
                    });
                }
            }
        }
        sig.exact_by_fp = exact_map.into_iter().collect();
        sig.near_by_source = near_map.into_iter().collect();
        sig.blocking_fps = block_set.into_iter().collect();
        root_sigs.push(sig);
    }

    // Phase 5: blocking by shared name tokens, rarer shared columns, and canonical reader fingerprints.
    let mut index: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let push_block = |index: &mut BTreeMap<String, Vec<usize>>, key: String, root_idx: usize| {
        let list = index.entry(key).or_default();
        if list.last() != Some(&root_idx) {
            list.push(root_idx);
        }
    };
    for (i, root) in roots.iter().enumerate() {
        let core = core_tokens(&root.key);
        for token in &core {
            push_block(&mut index, format!("n:{token}"), i);
        }
        if !core.is_empty() {
            let joined = core.iter().cloned().collect::<Vec<_>>().join("_");
            push_block(&mut index, format!("j:{joined}"), i);
        }
        for column in &root.columns {
            if !weights.common(&column.name) {
                push_block(&mut index, format!("c:{}", column.name), i);
            }
        }
        for &fp_id in &root_sigs[i].blocking_fps {
            push_block(&mut index, format!("f:{fp_id}"), i);
        }
    }
    let mut shared: BTreeMap<(usize, usize), (usize, bool)> = BTreeMap::new();
    for (block_key, members) in &index {
        let is_fp = block_key.starts_with("f:");
        for x in 0..members.len() {
            for y in x + 1..members.len() {
                let entry = shared.entry((members[x], members[y])).or_default();
                entry.0 += 1;
                entry.1 |= is_fp;
            }
        }
    }

    // Score all blocked pairs BEFORE capping so high table-name / rare-column matches are never
    // dropped behind weak generic-column pairs.
    let blocked: Vec<((usize, usize), (usize, bool))> = shared.into_iter().collect();
    let scored_pairs: Vec<ScoredPair> =
        par_map_ordered(&blocked, 64, |&((i, j), (shared_count, has_shared_fp))| {
            let (a, b) = (&roots[i], &roots[j]);
            let s_name = name_similarity(&a.key, &b.key);
            let (s_cols, matched, conflicts, inferred) = column_similarity(a, b, &weights);
            let priority = round3(s_name + s_cols + if has_shared_fp { 0.5 } else { 0.0 });
            ScoredPair {
                i,
                j,
                shared_count,
                priority,
                s_name,
                s_cols,
                matched,
                conflicts,
                inferred,
            }
        });

    // Apply `max_partners_per_root` after priority ordering.
    let mut partners: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, sp) in scored_pairs.iter().enumerate() {
        partners.entry(sp.i).or_default().push(idx);
        partners.entry(sp.j).or_default().push(idx);
    }
    let mut kept_indices: BTreeSet<usize> = BTreeSet::new();
    let mut capped = 0usize;
    for (root, mut list) in partners {
        list.sort_by(|&ix, &iy| {
            let sx = &scored_pairs[ix];
            let sy = &scored_pairs[iy];
            let other_x = if sx.i == root { sx.j } else { sx.i };
            let other_y = if sy.i == root { sy.j } else { sy.i };
            sy.priority
                .total_cmp(&sx.priority)
                .then(sy.shared_count.cmp(&sx.shared_count))
                .then(sy.s_name.total_cmp(&sx.s_name))
                .then(sy.s_cols.total_cmp(&sx.s_cols))
                .then(roots[other_x].key.cmp(&roots[other_y].key))
        });
        capped += list.len().saturating_sub(options.max_partners_per_root);
        for idx in list.into_iter().take(options.max_partners_per_root) {
            kept_indices.insert(idx);
        }
    }
    skip("partner_cap", capped, &mut report);

    // Globally sort surviving pairs by priority descending BEFORE applying `max_pairs`.
    let mut candidate_order: Vec<usize> = kept_indices.into_iter().collect();
    candidate_order.sort_by(|&ix, &iy| {
        let sx = &scored_pairs[ix];
        let sy = &scored_pairs[iy];
        sy.priority
            .total_cmp(&sx.priority)
            .then(sy.s_name.total_cmp(&sx.s_name))
            .then(sy.s_cols.total_cmp(&sx.s_cols))
            .then(roots[sx.i].key.cmp(&roots[sy.i].key))
            .then(roots[sx.j].key.cmp(&roots[sy.j].key))
    });
    if candidate_order.len() > options.max_pairs {
        skip(
            "pair_cap",
            candidate_order.len() - options.max_pairs,
            &mut report,
        );
        candidate_order.truncate(options.max_pairs);
    }

    // Phase 6: evaluate candidate pairs in bounded parallel chunks, folding results in input order.
    let total = candidate_order.len();
    let mut done = 0usize;
    for chunk in candidate_order.chunks(PAIR_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", total - done, &mut report);
            break;
        }
        let outcomes = par_map_ordered(chunk, MIN_PAR_CHUNK, |&idx| {
            let sp = &scored_pairs[idx];
            let (a, b) = (&roots[sp.i], &roots[sp.j]);
            if a.columns.is_empty() || b.columns.is_empty() {
                return PairOutcome::Skipped("no_columns");
            }
            let (stand_in, canonical, basis) = direction(a, b);
            let (rs, rc) = if stand_in.key == a.key {
                (&root_sigs[sp.i], &root_sigs[sp.j])
            } else {
                (&root_sigs[sp.j], &root_sigs[sp.i])
            };
            let twin_pairs = twins_precomputed(rs, rc, &variants, options.near_threshold);
            let denominator = stand_in.readers.len().min(canonical.readers.len()).max(1);
            let s_twin = round3(
                (twin_pairs.iter().map(twin_weight).sum::<f64>() / denominator as f64).min(1.0),
            );
            // a name alone never makes a candidate
            if sp.s_cols < 0.5 && s_twin <= 0.0 {
                return PairOutcome::Skipped("weak_evidence");
            }
            // a single inferred column alone (without corroborating name or twin evidence) is
            // too weak to pass on column overlap alone
            if sp.inferred && sp.matched < 2 && sp.s_name <= 0.0 && s_twin <= 0.0 {
                return PairOutcome::Skipped("weak_evidence");
            }
            let confidence = round3(
                1.0 - (1.0 - 0.35 * sp.s_name) * (1.0 - 0.5 * sp.s_cols) * (1.0 - 0.7 * s_twin),
            );
            if confidence < options.min_confidence {
                return PairOutcome::Skipped("below_min_confidence");
            }
            let keys = key_choice(stand_in, canonical);
            let key_columns: BTreeSet<&String> = keys.iter().flat_map(|k| &k.columns).collect();
            let column_map: Vec<ColumnPair> = stand_in
                .columns
                .iter()
                .filter(|c| !key_columns.contains(&c.name))
                .filter_map(|c| {
                    let other = canonical.column(&c.name)?;
                    Some(ColumnPair {
                        stand_in: c.name.clone(),
                        canonical: other.name.clone(),
                        type_stand_in: c.data_type.clone(),
                        type_canonical: other.data_type.clone(),
                        compatible: compatible(c.data_type.as_deref(), other.data_type.as_deref()),
                    })
                })
                .collect();
            PairOutcome::Candidate(Box::new(StandInCandidate {
                id: pair_id(&stand_in.key, &canonical.key),
                stand_in: stand_in.key.clone(),
                canonical: canonical.key.clone(),
                direction_basis: basis,
                confidence,
                evidence: StandInEvidence {
                    name: sp.s_name,
                    columns: sp.s_cols,
                    twins: s_twin,
                    matched_columns: sp.matched,
                    type_conflicts: sp.conflicts.clone(),
                    columns_inferred: sp.inferred,
                },
                keys,
                column_map,
                twins: twin_pairs,
                stand_in_readers: stand_in.readers.clone(),
                already_declared: options
                    .known_pairs
                    .contains(&ordered(&stand_in.key, &canonical.key)),
            }))
        });
        for outcome in outcomes {
            report.pairs_compared += 1;
            match outcome {
                PairOutcome::Candidate(candidate) => report.candidates.push(*candidate),
                PairOutcome::Skipped(reason) => skip(reason, 1, &mut report),
            }
        }
        done += chunk.len();
    }
    report
        .candidates
        .sort_by(|x, y| y.confidence.total_cmp(&x.confidence).then(x.id.cmp(&y.id)));
    report
}

// ---------------------------------------------------------------------------------- drafts

fn sanitize(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// The id of a draft contract: `suggested-<stand_in>-to-<canonical>`, at most 128 characters.
pub fn draft_id(stand_in: &str, canonical: &str) -> String {
    let id = format!(
        "suggested-{}-to-{}",
        sanitize(stand_in),
        sanitize(canonical)
    );
    if id.len() <= 128 {
        return id;
    }
    let digest = hex::encode(Sha256::digest(id.as_bytes()));
    format!("{}-{}", &id[..111], &digest[..16])
}

/// A `kumosql/stand-in/v1` draft for `candidate` (`equivalent`, `exact`, the type-compatible
/// shared columns), or `None` without keys or a mapped column, or when it does not validate. The
/// description says it is unverified. Never admitted anywhere: a document to review.
pub fn draft_stand_in_contract(candidate: &StandInCandidate) -> Option<StandInContract> {
    let keys = candidate.keys.as_ref()?;
    let column_map: Vec<ColumnMapping> = candidate
        .column_map
        .iter()
        .filter(|c| c.compatible)
        .map(|c| ColumnMapping {
            stand_in: c.stand_in.clone(),
            canonical: c.canonical.clone(),
            ..ColumnMapping::default()
        })
        .collect();
    if column_map.is_empty() {
        return None;
    }
    let contract = StandInContract {
        schema: STAND_IN_SCHEMA.to_string(),
        id: draft_id(&candidate.stand_in, &candidate.canonical),
        stand_in: candidate.stand_in.clone(),
        canonical: candidate.canonical.clone(),
        mode: StandInMode::Equivalent,
        key_coverage: KeyCoverage::Exact,
        keys: keys
            .columns
            .iter()
            .map(|k| KeyColumn::Same(k.clone()))
            .collect(),
        column_map,
        description: Some(format!(
            "{UNVERIFIED_NOTE} {} may hold the same rows as {}.",
            candidate.stand_in, candidate.canonical
        )),
        ..StandInContract::default()
    };
    contract.validate().ok()?;
    Some(contract)
}

fn quote_path(key: &str) -> Option<String> {
    let ok = key.split('.').count() <= 3
        && key.split('.').all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    ok.then(|| format!("`{key}`"))
}

fn quote_column(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let first = chars.next()?;
    ((first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then(|| format!("`{name}`"))
}

/// A read-only query counting the rows either table has that the other lacks, over the columns
/// both share (zero when they hold the same distinct rows), for a candidate with no keys. `None`
/// when a name is not a plain identifier or no column is shared.
pub fn symmetric_difference_sql(candidate: &StandInCandidate) -> Option<String> {
    let a = quote_path(&candidate.stand_in)?;
    let b = quote_path(&candidate.canonical)?;
    let mut columns: Vec<String> = candidate
        .keys
        .iter()
        .flat_map(|k| k.columns.iter().cloned())
        .collect();
    columns.extend(
        candidate
            .column_map
            .iter()
            .filter(|c| c.compatible)
            .map(|c| c.stand_in.clone()),
    );
    if columns.is_empty() {
        return None;
    }
    let cols: Option<Vec<String>> = columns.iter().map(|c| quote_column(c)).collect();
    let cols = cols?.join(", ");
    let sql = format!(
        "SELECT COUNT(*) AS violations FROM ((SELECT {cols} FROM {a} EXCEPT DISTINCT SELECT {cols} FROM {b}) UNION ALL (SELECT {cols} FROM {b} EXCEPT DISTINCT SELECT {cols} FROM {a})) AS differences"
    );
    kumosql_sql::validate_generated_readonly_query(&sql).ok()?;
    Some(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(key: &str, cols: &[(&str, &str)], readers: usize) -> RootTable {
        let mut columns: Vec<RootColumn> = cols
            .iter()
            .map(|(n, t)| RootColumn {
                name: n.to_string(),
                data_type: (!t.is_empty()).then(|| t.to_string()),
                inferred: t.is_empty(),
            })
            .collect();
        columns.sort_by(|a, b| a.name.cmp(&b.name));
        RootTable {
            key: key.into(),
            columns,
            readers: (0..readers).map(|i| format!("m{i}")).collect(),
            unique_keys: Vec::new(),
        }
    }

    #[test]
    fn the_same_name_in_another_dataset_is_a_full_name_match() {
        assert_eq!(
            name_similarity("p.legacy_raw.routes", "p.curated_raw.routes"),
            1.0
        );
        assert_eq!(name_similarity("p.a.orders_v1", "p.b.orders_v2"), 0.9);
        assert_eq!(name_similarity("p.a.legacy_orders", "p.a.orders"), 0.9);
        assert_eq!(name_similarity("p.a.orders", "p.a.customers"), 0.0);
        assert!(name_similarity("p.a.order_lines", "p.a.order_items") > 0.0);
    }

    #[test]
    fn noise_tokens_are_removed() {
        let core = core_tokens("p.d.stg_legacy_customer_events_v2");
        assert_eq!(
            core.into_iter().collect::<Vec<_>>(),
            vec!["customer".to_string(), "events".to_string()]
        );
        assert_eq!(tokens("routeStats2024"), vec!["route", "stats", "2024"]);
    }

    #[test]
    fn common_columns_alone_do_not_link_two_tables() {
        let roots = vec![
            root(
                "p.a.orders",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("amount", "NUMERIC"),
                ],
                1,
            ),
            root(
                "p.a.customers",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("name", "STRING"),
                ],
                1,
            ),
            root(
                "p.a.events",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("kind", "STRING"),
                ],
                1,
            ),
            root(
                "p.a.stores",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("city", "STRING"),
                ],
                1,
            ),
        ];
        let weights = ColumnWeights::new(&roots);
        assert!(weights.common("id"));
        let (score, matched, _, _) = column_similarity(&roots[0], &roots[1], &weights);
        assert_eq!(matched, 2);
        assert!(score < 0.5, "{score}");
    }

    #[test]
    fn type_families_decide_compatibility() {
        assert!(compatible(Some("INT64"), Some("NUMERIC")));
        assert!(compatible(Some("DATE"), Some("TIMESTAMP")));
        assert!(!compatible(Some("STRING"), Some("INT64")));
        assert!(compatible(None, Some("INT64")));
        let roots = vec![
            root("p.a.x", &[("k", "INT64"), ("v", "STRING")], 1),
            root("p.b.x", &[("k", "INT64"), ("v", "INT64")], 1),
        ];
        let weights = ColumnWeights::new(&roots);
        let (score, _, conflicts, _) = column_similarity(&roots[0], &roots[1], &weights);
        assert_eq!(conflicts, vec!["v".to_string()]);
        assert!(score < 1.0 && score > 0.5);
    }

    #[test]
    fn direction_prefers_retiring_legacy_names() {
        let a = root("p.legacy_raw.routes", &[("k", "")], 3);
        let b = root("p.curated_raw.routes", &[("k", "")], 1);
        let (s, c, basis) = direction(&a, &b);
        assert_eq!(
            (s.key.as_str(), c.key.as_str(), basis),
            ("p.legacy_raw.routes", "p.curated_raw.routes", "name_tokens")
        );
        let a = root("p.x.routes", &[("k", "")], 3);
        let b = root("p.y.routes", &[("k", "")], 1);
        assert_eq!(direction(&a, &b).2, "readers");
        assert_eq!(direction(&a, &b).0.key, "p.y.routes");
    }

    #[test]
    fn draft_ids_are_bounded() {
        assert_eq!(draft_id("p.a.x", "p.b.x"), "suggested-p_a_x-to-p_b_x");
        let long = "p.d.".to_string() + &"x".repeat(200);
        assert!(draft_id(&long, "p.d.y").len() <= 128);
    }

    #[test]
    fn a_name_only_pair_has_no_draft_without_keys() {
        let candidate = StandInCandidate {
            id: pair_id("p.a.x", "p.b.x"),
            stand_in: "p.a.x".into(),
            canonical: "p.b.x".into(),
            direction_basis: "lexical",
            confidence: 0.6,
            evidence: StandInEvidence {
                name: 1.0,
                columns: 0.6,
                twins: 0.0,
                matched_columns: 1,
                type_conflicts: Vec::new(),
                columns_inferred: false,
            },
            keys: None,
            column_map: vec![ColumnPair {
                stand_in: "v".into(),
                canonical: "v".into(),
                type_stand_in: None,
                type_canonical: None,
                compatible: true,
            }],
            twins: Vec::new(),
            stand_in_readers: Vec::new(),
            already_declared: false,
        };
        assert!(draft_stand_in_contract(&candidate).is_none());
        let sql = symmetric_difference_sql(&candidate).unwrap();
        assert!(sql.contains("EXCEPT DISTINCT"));
        assert!(kumosql_sql::validate_generated_readonly_query(&sql).is_ok());
    }

    fn reference_twins(
        stand_in: &BTreeMap<String, Query>,
        canonical: &BTreeMap<String, Query>,
        options: &DiscoveryOptions<'_>,
    ) -> Vec<TwinPair> {
        use crate::duplicates::{find_duplicates, find_near_duplicates, NearOptions};

        let both: BTreeSet<&String> = stand_in
            .keys()
            .filter(|k| canonical.contains_key(*k))
            .collect();
        let mut parsed: BTreeMap<String, Query> = BTreeMap::new();
        for (model, query) in stand_in {
            if !both.contains(model) {
                parsed.insert(format!("A::{model}"), query.clone());
            }
        }
        for (model, query) in canonical {
            if !both.contains(model) {
                parsed.insert(format!("B::{model}"), query.clone());
            }
        }
        let side = |key: &str| -> Option<(bool, String)> {
            key.strip_prefix("A::")
                .map(|m| (true, m.to_string()))
                .or_else(|| key.strip_prefix("B::").map(|m| (false, m.to_string())))
        };
        let mut found: Vec<TwinPair> = Vec::new();
        let mut push = |a: (String, String), b: (String, String), kind: &'static str, sim: f64| {
            let location = if a.1 == b.1 {
                a.1.clone()
            } else {
                format!("{} / {}", a.1, b.1)
            };
            found.push(TwinPair {
                stand_in_model: a.0,
                canonical_model: b.0,
                location,
                kind,
                similarity: round3(sim),
            });
        };
        for group in find_duplicates(&parsed, options.min_nodes, &BTreeMap::new()) {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for occurrence in &group.occurrences {
                if let Some((is_a, model)) = side(&occurrence.model) {
                    let site = (model, occurrence.location.clone());
                    if is_a {
                        left.push(site);
                    } else {
                        right.push(site);
                    }
                }
            }
            for a in &left {
                for b in &right {
                    let kind = if a.1 == "query" && b.1 == "query" {
                        "congruent"
                    } else {
                        "exact_cte"
                    };
                    push(a.clone(), b.clone(), kind, 1.0);
                }
            }
        }
        let near = find_near_duplicates(
            &parsed,
            &NearOptions {
                min_nodes: options.min_nodes,
                threshold: options.near_threshold,
                exhaustive_limit: 200,
                seed: 1,
                ..NearOptions::default()
            },
        );
        for cluster in near {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for variant in &cluster.variants {
                for (model, location) in &variant.occurrences {
                    if let Some((is_a, model)) = side(model) {
                        let site = (model, location.clone(), variant.similarity);
                        if is_a {
                            left.push(site);
                        } else {
                            right.push(site);
                        }
                    }
                }
            }
            for a in &left {
                for b in &right {
                    let sim = a.2.min(b.2);
                    push(
                        (a.0.clone(), a.1.clone()),
                        (b.0.clone(), b.1.clone()),
                        "near",
                        sim,
                    );
                }
            }
        }
        select_best_twins(found)
    }

    #[test]
    fn precomputed_twins_match_reference_classification() {
        let models = vec![
            (
                "m_a_exact",
                "SELECT a.item_id, a.region, a.amount FROM p.legacy.items AS a WHERE a.active = TRUE",
            ),
            (
                "m_b_exact",
                "SELECT b.item_id, b.region, b.amount FROM p.curated.items AS b WHERE b.active = TRUE",
            ),
            (
                "m_a_cte",
                "WITH shared_part AS (SELECT x.item_id, x.region, x.amount FROM p.legacy.items AS x WHERE x.status = 'open') SELECT item_id, region FROM shared_part",
            ),
            (
                "m_b_cte",
                "WITH shared_part AS (SELECT y.item_id, y.region, y.amount FROM p.curated.items AS y WHERE y.status = 'open') SELECT item_id, amount FROM shared_part",
            ),
            (
                "m_a_near",
                "SELECT a.item_id, a.region, a.amount, a.created_at FROM p.legacy.items AS a WHERE a.amount > 10 AND a.active = TRUE",
            ),
            (
                "m_b_near",
                "SELECT b.item_id, b.region, b.amount, b.created_at FROM p.curated.items AS b WHERE b.amount > 10 AND b.active = TRUE AND b.region = 'west'",
            ),
            (
                "m_shared",
                "SELECT l.item_id FROM p.legacy.items AS l JOIN p.curated.items AS c ON l.item_id = c.item_id",
            ),
        ];
        let pipeline = Pipeline::from_queries(models, None);
        let options = DiscoveryOptions {
            min_nodes: 4,
            min_confidence: 0.0,
            ..DiscoveryOptions::default()
        };
        let roots = root_tables(&pipeline, None);
        assert_eq!(roots.len(), 2);
        let (stand_in, canonical, _) = direction(&roots[0], &roots[1]);
        let rs = swapped_readers(&pipeline, stand_in, options.max_readers_per_root);
        let rc = swapped_readers(&pipeline, canonical, options.max_readers_per_root);
        let expected = reference_twins(&rs, &rc, &options);

        let report = discover_stand_ins(&pipeline, &options);
        assert_eq!(report.candidates.len(), 1);
        let got = &report.candidates[0].twins;
        assert_eq!(got, &expected);
        let kinds: Vec<&str> = got.iter().map(|t| t.kind).collect();
        assert!(kinds.contains(&"congruent"), "{got:?}");
        assert!(kinds.contains(&"exact_cte"), "{got:?}");
        assert!(kinds.contains(&"near"), "{got:?}");
        assert!(
            got.iter()
                .all(|t| t.stand_in_model != "m_shared" && t.canonical_model != "m_shared"),
            "shared reader must be excluded: {got:?}"
        );
    }

    #[test]
    fn priority_sorting_preserves_exact_name_match_under_max_pairs() {
        // Put many weak generic-column pairs alphabetically before a zzz exact name match.
        let mut models: Vec<(String, String)> = Vec::new();
        for i in 0..10 {
            models.push((
                format!("read_aa_{i}"),
                format!(
                    "SELECT t.shared_col, t.uniq_a_{i} FROM p.alpha.table_{i} AS t WHERE t.shared_col IS NOT NULL"
                ),
            ));
        }
        models.push((
            "read_zz_1".into(),
            "SELECT t.record_id, t.metric_val FROM p.zz_legacy.accounts AS t WHERE t.metric_val > 0"
                .into(),
        ));
        models.push((
            "read_zz_2".into(),
            "SELECT t.record_id, t.metric_val FROM p.zz_curated.accounts AS t WHERE t.metric_val > 0"
                .into(),
        ));
        let pipeline = Pipeline::from_queries(models, None);
        let options = DiscoveryOptions {
            min_nodes: 4,
            max_pairs: 1,
            max_partners_per_root: 1,
            ..DiscoveryOptions::default()
        };
        let report = discover_stand_ins(&pipeline, &options);
        assert_eq!(report.pairs_compared, 1);
        assert!(report.skipped.get("pair_cap").copied().unwrap_or(0) > 0);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].stand_in, "p.zz_legacy.accounts");
        assert_eq!(report.candidates[0].canonical, "p.zz_curated.accounts");
    }

    #[test]
    fn parallel_discovery_is_deterministic_and_respects_deadline() {
        let mut models: Vec<(String, String)> = Vec::new();
        for i in 0..24 {
            let group = i / 2;
            let ds = if i % 2 == 0 { "legacy" } else { "curated" };
            models.push((
                format!("reader_{i:02}"),
                format!(
                    "SELECT t.entity_id, t.event_date, t.status, t.amount_{group} FROM p.{ds}.entity_{group:02} AS t WHERE t.status = 'ok'"
                ),
            ));
        }
        let pipeline = Pipeline::from_queries(models, None);
        let options = DiscoveryOptions {
            min_nodes: 4,
            ..DiscoveryOptions::default()
        };
        let run_a = serde_json::to_string(&discover_stand_ins(&pipeline, &options)).unwrap();
        let run_b = serde_json::to_string(&discover_stand_ins(&pipeline, &options)).unwrap();
        let run_c = serde_json::to_string(&discover_stand_ins(&pipeline, &options)).unwrap();
        assert_eq!(run_a, run_b);
        assert_eq!(run_b, run_c);

        let report: DiscoveryReport = discover_stand_ins(&pipeline, &options);
        assert!(
            report.pairs_compared > PAIR_CHUNK,
            "exercise multiple parallel chunks"
        );
        assert!(report.candidates.len() >= 12);
        // The 12 exact legacy/curated pairs must rank at the top.
        let top_12_exact = report.candidates.iter().take(12).all(|c| {
            c.evidence.name == 1.0
                && c.stand_in.contains("legacy")
                && c.canonical.contains("curated")
        });
        assert!(
            top_12_exact,
            "top 12 should be exact legacy/curated pairs: {:?}",
            &report.candidates[..12]
        );

        let expired = DiscoveryOptions {
            deadline: Some(Instant::now() - std::time::Duration::from_secs(1)),
            ..options
        };
        let timed_out = discover_stand_ins(&pipeline, &expired);
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.pairs_compared, 0);
        assert_eq!(timed_out.skipped.get("deadline"), Some(&report.roots));
    }

    #[test]
    fn single_inferred_column_requires_name_or_twin_corroboration() {
        // 1. Single inferred column, unrelated names, different reader queries -> suppressed.
        let unrelated = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.ds1.invoices AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, COUNT(*) AS n FROM p.ds2.shipments AS b GROUP BY b.account_id",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &unrelated,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert!(
            report.candidates.is_empty(),
            "single inferred column alone should not pass: {:?}",
            report.candidates
        );
        assert_eq!(report.skipped.get("weak_evidence"), Some(&1));

        // 2. Same single inferred column WITH matching table name -> preserved.
        let same_name = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.legacy.invoices AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, COUNT(*) AS n FROM p.curated.invoices AS b GROUP BY b.account_id",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &same_name,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].evidence.matched_columns, 1);
        assert!(report.candidates[0].evidence.columns_inferred);

        // 3. Single inferred column WITH congruent twin reader -> preserved.
        let twin_corroborated = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.ds1.alpha_feed AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id FROM p.ds2.beta_mirror AS b WHERE b.account_id IS NOT NULL",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &twin_corroborated,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert!(report.candidates[0].evidence.twins > 0.0);

        // 4. Two inferred columns with unrelated names -> preserved.
        let two_inferred = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id, a.invoice_code FROM p.ds1.alpha_feed AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, b.invoice_code, COUNT(*) AS n FROM p.ds2.beta_mirror AS b GROUP BY b.account_id, b.invoice_code",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &two_inferred,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].evidence.matched_columns, 2);

        // 5. Declared schema with 1 matched column -> preserved.
        let mut declared = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.ds1.alpha_feed AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, COUNT(*) AS n FROM p.ds2.beta_mirror AS b GROUP BY b.account_id",
                ),
            ],
            None,
        );
        declared.source_schema.insert(
            "p.ds1.alpha_feed".into(),
            indexmap::IndexMap::from([("account_id".into(), "INT64".into())]),
        );
        declared.source_schema.insert(
            "p.ds2.beta_mirror".into(),
            indexmap::IndexMap::from([("account_id".into(), "INT64".into())]),
        );
        let report = discover_stand_ins(
            &declared,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert!(!report.candidates[0].evidence.columns_inferred);
        assert_eq!(report.candidates[0].evidence.matched_columns, 1);
    }

    #[test]
    fn swapped_readers_allow_stable_clock_calls_and_skip_volatile_or_sampling() {
        let pipeline = Pipeline::from_queries(
            vec![
                (
                    "r_current_date",
                    "SELECT a.id, a.dt FROM p.src.events AS a WHERE a.dt >= CURRENT_DATE()",
                ),
                (
                    "r_current_timestamp",
                    "SELECT a.id, a.ts FROM p.src.events AS a WHERE a.ts >= CURRENT_TIMESTAMP()",
                ),
                (
                    "r_current_datetime",
                    "SELECT a.id, a.dtm FROM p.src.events AS a WHERE a.dtm >= CURRENT_DATETIME()",
                ),
                (
                    "r_current_time",
                    "SELECT a.id, a.tm FROM p.src.events AS a WHERE a.tm >= CURRENT_TIME()",
                ),
                (
                    "r_rand",
                    "SELECT a.id, RAND() AS r FROM p.src.events AS a WHERE a.id > 0",
                ),
                (
                    "r_uuid",
                    "SELECT a.id, GENERATE_UUID() AS u FROM p.src.events AS a WHERE a.id > 0",
                ),
                (
                    "r_sample",
                    "SELECT a.id FROM p.src.events AS a TABLESAMPLE SYSTEM (10 PERCENT)",
                ),
            ],
            None,
        );
        let roots = root_tables(&pipeline, None);
        assert_eq!(roots.len(), 1);
        let eligible = swapped_readers(&pipeline, &roots[0], 50);
        let names: Vec<&str> = eligible.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            vec![
                "r_current_date",
                "r_current_datetime",
                "r_current_time",
                "r_current_timestamp",
            ]
        );
        // Prover volatility classification remains strict and unchanged.
        let rand_q = pipeline.model_query("r_rand").unwrap();
        assert!(!kumosql_prover::volatile::scan_query(rand_q)
            .blocking()
            .is_empty());
        let date_q = pipeline.model_query("r_current_date").unwrap();
        assert!(!kumosql_prover::volatile::scan_query(date_q)
            .stable
            .is_empty());
    }
}
