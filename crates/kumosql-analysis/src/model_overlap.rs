//! Model-level overlap discovery: in-repo SQLX models that look like duplicate or overlapping
//! base tables despite diverging upstream wrappers, lookup tables, or extra joins.
//!
//! [`discover_model_overlaps`] compares non-declaration SQLX models (`Table`, `View`,
//! `Incremental`) using four signals:
//!
//! * **name**: noise-stripped, order-independent core token similarity (`ops.route_base` vs
//!   `rpt.base_route`);
//! * **transitive base sources**: IDF-weighted overlap of external root declarations after
//!   unwrapping in-repo thin wrappers ([`crate::stand_in_discovery::detect_thin_wrappers`]) and
//!   applying any supplied/discovered stand-in equivalences as normalization hints;
//! * **columns**: IDF-weighted overlap of schema, declared, inferred output, and consumed columns;
//! * **normalized structure**: exact and near-duplicate SELECT/CTE shingle similarity after
//!   rewriting thin-wrapper and stand-in table references to their canonical roots.
//!
//! Every candidate is strictly an **unverified hypothesis** (`evidence.hypothesis == true`),
//! never admitted into any proof. Direct ancestor/descendant DAG pairs and pairs already emitted
//! as stand-in candidates are excluded. Every emitted `check_sql` passes
//! [`kumosql_sql::validate_generated_readonly_query`]. Offline, zero telemetry, deterministic.

use kumosql_core::num::round_half_away;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use kumosql_core::parallel::{par_map_balanced, par_map_ordered};
use kumosql_pipeline::{ModelKind, Pipeline, SchemaFile};
use kumosql_sql::ast::{Ident, ObjectName, Query, TableFactor};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::duplicates::{
    build_raw_near_variant, collect_query_sites, filtered_unwrapped, jaccard as shingle_jaccard,
    Fingerprinted, ShingleInterner,
};
use crate::stand_in_discovery::{
    core_tokens, detect_thin_wrappers, last_part, name_similarity, ordered, quote_column,
    quote_path, singular, WrapperInfo,
};

const MODEL_CHUNK: usize = 64;
const PAIR_CHUNK: usize = 64;
const MIN_PAR_CHUNK: usize = 4;

/// Maximum near-duplicate SELECT sites compared directly per model pair when `source_id` differs
/// (e.g., models joining different legacy vs. curated lookup tables).
const MAX_NEAR_SITES_PER_MODEL: usize = 16;

/// Options of [`discover_model_overlaps`].
#[derive(Debug, Clone)]
pub struct ModelOverlapOptions<'a> {
    /// Minimum confidence required to emit a candidate (default 0.5).
    pub min_confidence: f64,
    /// Maximum candidate pairs compared after blocking (default 2000).
    pub max_pairs: usize,
    /// Maximum partners kept per model after priority sorting (default 20).
    pub max_partners_per_model: usize,
    /// Minimum AST node count for structural/CTE fingerprinting (default 8).
    pub min_nodes: usize,
    /// Minimum shingle Jaccard similarity for structural near-duplicate evidence (default 0.5).
    pub near_threshold: f64,
    /// Stop comparing pairs once this passes; the report is then `timed_out`.
    pub deadline: Option<Instant>,
    /// Typed columns beyond the pipeline's declared schema.
    pub schema: Option<&'a SchemaFile>,
    /// Stand-in equivalences `(a, b)` (from supplied contracts and/or discovered stand-ins) used
    /// strictly as normalization hints for source overlap and structural similarity. Never admitted
    /// into proofs.
    pub stand_in_equivalences: &'a [(String, String)],
    /// Pairs `(min, max)` already emitted as stand-in candidates to skip.
    pub excluded_pairs: &'a BTreeSet<(String, String)>,
}

impl Default for ModelOverlapOptions<'_> {
    fn default() -> Self {
        ModelOverlapOptions {
            min_confidence: 0.5,
            max_pairs: 2_000,
            max_partners_per_model: 20,
            min_nodes: 8,
            near_threshold: 0.5,
            deadline: None,
            schema: None,
            stand_in_equivalences: &[],
            excluded_pairs: empty_excluded(),
        }
    }
}

fn empty_excluded() -> &'static BTreeSet<(String, String)> {
    static EMPTY: BTreeSet<(String, String)> = BTreeSet::new();
    &EMPTY
}

/// Signal scores and lineage details for a [`ModelOverlapCandidate`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelOverlapEvidence {
    pub name: f64,
    pub sources: f64,
    pub columns: f64,
    pub structure: f64,
    pub shared_base_sources: Vec<String>,
    pub divergent_sources_a: Vec<String>,
    pub divergent_sources_b: Vec<String>,
    pub matched_columns: Vec<String>,
    pub matched_column_count: usize,
    pub keys: Vec<String>,
    /// Always `true`: a model overlap candidate is an unverified hypothesis.
    pub hypothesis: bool,
}

/// A pair of in-repo SQLX models that may compute overlapping base tables. Always a hypothesis.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelOverlapCandidate {
    /// `mo-` and 16 hex digits of the sorted pair.
    pub id: String,
    /// Sorted pair of model keys `[a, b]`.
    pub models: [String; 2],
    pub confidence: f64,
    pub evidence: ModelOverlapEvidence,
    /// Ready-to-run read-only BigQuery reconciliation / key-overlap check query.
    pub check_sql: String,
    /// Expected result for a passing check (`"violations = 0"`).
    pub expect: &'static str,
}

/// Result of [`discover_model_overlaps`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ModelOverlapReport {
    /// Highest confidence first, then by id.
    pub candidates: Vec<ModelOverlapCandidate>,
    pub models_analyzed: usize,
    pub pairs_compared: usize,
    pub skipped: BTreeMap<String, usize>,
    pub timed_out: bool,
}

// --------------------------------------------------------------------------- equivalence map

/// Deterministic union-find over table keys using lexicographically smallest representative.
pub(crate) struct EquivalenceMap {
    parent: BTreeMap<String, String>,
}

impl EquivalenceMap {
    pub(crate) fn new(pairs: &[(String, String)], pipeline: &Pipeline) -> Self {
        let mut eq = EquivalenceMap {
            parent: BTreeMap::new(),
        };
        for (a, b) in pairs {
            let ra = resolve_key(pipeline, a);
            let rb = resolve_key(pipeline, b);
            if ra != rb {
                eq.union(ra, rb);
            }
        }
        eq
    }

    fn find(&self, key: &str) -> String {
        let mut cur = key;
        while let Some(next) = self.parent.get(cur) {
            if next == cur {
                break;
            }
            cur = next;
        }
        cur.to_string()
    }

    fn union(&mut self, a: String, b: String) {
        let ra = self.find(&a);
        let rb = self.find(&b);
        if ra == rb {
            return;
        }
        let (keep, drop) = if ra <= rb { (ra, rb) } else { (rb, ra) };
        self.parent
            .entry(keep.clone())
            .or_insert_with(|| keep.clone());
        self.parent.insert(drop, keep);
    }

    fn canonical(&self, key: &str) -> String {
        if self.parent.contains_key(key) {
            self.find(key)
        } else {
            key.to_string()
        }
    }
}

pub(crate) fn resolve_key(pipeline: &Pipeline, name: &str) -> String {
    pipeline
        .resolve(name)
        .unwrap_or_else(|| name.to_lowercase())
}

pub(crate) fn canonicalize_source(
    key: &str,
    wrappers: &BTreeMap<String, WrapperInfo>,
    eq: &EquivalenceMap,
) -> String {
    let unwrapped = wrappers.get(key).map_or(key, |w| w.root.as_str());
    eq.canonical(unwrapped)
}

// --------------------------------------------------------------------------- model extraction

struct ModelEntry {
    key: String,
    /// Sorted unique column names (lower case).
    columns: Vec<String>,
    /// Canonicalized transitive external base sources (sorted, deduplicated).
    base_sources: Vec<String>,
    /// Unwrapped direct external/base sources before equivalence folding (for divergent reporting).
    direct_sources: BTreeSet<String>,
    /// Declared unique keys (lower case).
    unique_keys: Vec<Vec<String>>,
    /// Core name tokens (noise stripped).
    core_tokens: BTreeSet<String>,
}

fn gather_transitive_base_sources(
    model_key: &str,
    pipeline: &Pipeline,
    upstream: &BTreeMap<String, BTreeSet<String>>,
    wrappers: &BTreeMap<String, WrapperInfo>,
    eq: &EquivalenceMap,
) -> (Vec<String>, BTreeSet<String>) {
    let mut base: BTreeSet<String> = BTreeSet::new();
    let mut direct: BTreeSet<String> = BTreeSet::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    visited.insert(model_key.to_string());

    let table_reads = pipeline.table_reads();
    let mut queue: Vec<(String, bool)> = Vec::new();
    if let Some(tables) = table_reads.get(model_key) {
        for t in tables {
            let k = resolve_key(pipeline, t);
            if k != model_key {
                queue.push((k, true));
            }
        }
    }
    if let Some(ups) = upstream.get(model_key) {
        for u in ups {
            if u != model_key {
                queue.push((u.clone(), true));
            }
        }
    }

    while let Some((cur, is_direct)) = queue.pop() {
        let is_decl_or_ext = match pipeline.models.get(&cur) {
            Some(m) => m.kind == ModelKind::Declaration,
            None => true,
        };
        if is_decl_or_ext {
            let canon = eq.canonical(&cur);
            base.insert(canon);
            if is_direct {
                direct.insert(cur);
            }
            continue;
        }
        if let Some(w) = wrappers.get(&cur) {
            let canon = eq.canonical(&w.root);
            base.insert(canon);
            if is_direct {
                direct.insert(w.root.clone());
            }
            continue;
        }
        if !visited.insert(cur.clone()) {
            continue;
        }
        if let Some(tables) = table_reads.get(&cur) {
            for t in tables {
                let k = resolve_key(pipeline, t);
                queue.push((k, false));
            }
        }
        if let Some(ups) = upstream.get(&cur) {
            for u in ups {
                queue.push((u.clone(), false));
            }
        }
    }
    (base.into_iter().collect(), direct)
}

fn gather_models(
    pipeline: &Pipeline,
    schema: Option<&SchemaFile>,
    wrappers: &BTreeMap<String, WrapperInfo>,
    eq: &EquivalenceMap,
) -> Vec<ModelEntry> {
    let upstream = pipeline.upstream();
    let downstream = pipeline.downstream();
    let consumed = pipeline.consumed_columns();

    let mut out = Vec::new();
    for (key, model) in &pipeline.models {
        if !matches!(
            model.kind,
            ModelKind::Table | ModelKind::View | ModelKind::Incremental
        ) {
            continue;
        }
        if pipeline.model_query(key).is_none() {
            continue;
        }
        let mut cols: BTreeSet<String> = BTreeSet::new();
        let mut push_col = |name: &str| {
            let clean = name.trim().to_lowercase();
            if !clean.is_empty() && clean != "*" {
                cols.insert(clean);
            }
        };
        if let Some(declared) = pipeline.source_schema.get(key) {
            for name in declared.keys() {
                push_col(name);
            }
        }
        if let Some(fields) = schema.and_then(|s| s.fields(key)) {
            for field in fields {
                push_col(&field.name);
            }
        }
        for col in pipeline.output_columns(key) {
            push_col(&col);
        }
        if let Some(readers) = downstream.get(key) {
            for reader in readers {
                for column in consumed.get(reader).into_iter().flatten() {
                    if resolve_key(pipeline, &column.table) == *key {
                        push_col(&column.column);
                    }
                }
            }
        }
        let (base_sources, direct_sources) =
            gather_transitive_base_sources(key, pipeline, upstream, wrappers, eq);
        out.push(ModelEntry {
            core_tokens: core_tokens(key),
            unique_keys: pipeline
                .source_unique_keys
                .get(key)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.into_iter().map(|c| c.to_lowercase()).collect())
                .collect(),
            key: key.clone(),
            columns: cols.into_iter().collect(),
            base_sources,
            direct_sources,
        });
    }
    out
}

// --------------------------------------------------------------------------- IDF weights

struct IdfWeights {
    docs: usize,
    frequency: BTreeMap<String, usize>,
}

impl IdfWeights {
    fn from_items<'a>(docs: usize, iter: impl Iterator<Item = &'a [String]>) -> Self {
        let mut frequency: BTreeMap<String, usize> = BTreeMap::new();
        for items in iter {
            for item in items {
                *frequency.entry(item.clone()).or_default() += 1;
            }
        }
        IdfWeights {
            docs: docs.max(1),
            frequency,
        }
    }

    fn weight(&self, item: &str) -> f64 {
        let df = self.frequency.get(item).copied().unwrap_or(1).max(1);
        (1.0 + self.docs as f64 / df as f64).ln()
    }

    /// Item appears in more than half of all models (with at least 4 models).
    fn common(&self, item: &str) -> bool {
        self.docs >= 4 && self.frequency.get(item).copied().unwrap_or(0) * 2 > self.docs
    }
}

/// IDF-weighted Jaccard over two sorted, deduplicated slices, returning `(score, matched_items)`.
fn weighted_jaccard(a: &[String], b: &[String], weights: &IdfWeights) -> (f64, Vec<String>) {
    let mut matched = Vec::new();
    let mut shared_w = 0.0;
    let mut union_w = 0.0;
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.len() && ib < b.len() {
        match a[ia].cmp(&b[ib]) {
            std::cmp::Ordering::Less => {
                union_w += weights.weight(&a[ia]);
                ia += 1;
            }
            std::cmp::Ordering::Greater => {
                union_w += weights.weight(&b[ib]);
                ib += 1;
            }
            std::cmp::Ordering::Equal => {
                let w = weights.weight(&a[ia]);
                shared_w += w;
                union_w += w;
                matched.push(a[ia].clone());
                ia += 1;
                ib += 1;
            }
        }
    }
    while ia < a.len() {
        union_w += weights.weight(&a[ia]);
        ia += 1;
    }
    while ib < b.len() {
        union_w += weights.weight(&b[ib]);
        ib += 1;
    }
    let score = if union_w > 0.0 {
        round_half_away((shared_w / union_w).min(1.0), 3)
    } else {
        0.0
    };
    (score, matched)
}

// --------------------------------------------------------------------------- DAG reachability

/// Compact bitset ancestor map for fast O(1) ancestor/descendant checks across candidate pairs.
struct AncestorMatrix {
    words: usize,
    bits: Vec<Vec<u64>>,
}

impl AncestorMatrix {
    fn build(models: &[ModelEntry], pipeline: &Pipeline) -> Self {
        let n = models.len();
        let words = n.div_ceil(64).max(1);
        let key_to_idx: HashMap<&str, usize> = models
            .iter()
            .enumerate()
            .map(|(i, m)| (m.key.as_str(), i))
            .collect();
        let upstream = pipeline.upstream();
        let mut direct: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, m) in models.iter().enumerate() {
            if let Some(ups) = upstream.get(&m.key) {
                for u in ups {
                    if let Some(&ui) = key_to_idx.get(u.as_str()) {
                        if ui != i {
                            direct[i].push(ui);
                        }
                    }
                }
            }
        }
        // Compute transitive ancestors via BFS over the model subset (handles arbitrary graphs &
        // cycles safely).
        let mut bits = vec![vec![0u64; words]; n];
        let mut stack = Vec::new();
        for i in 0..n {
            stack.clear();
            stack.extend_from_slice(&direct[i]);
            while let Some(u) = stack.pop() {
                let w = u / 64;
                let mask = 1u64 << (u % 64);
                if bits[i][w] & mask != 0 {
                    continue;
                }
                bits[i][w] |= mask;
                for &p in &direct[u] {
                    if p != i {
                        stack.push(p);
                    }
                }
            }
        }
        AncestorMatrix { words, bits }
    }

    fn is_ancestor(&self, ancestor: usize, descendant: usize) -> bool {
        let _ = self.words;
        let w = ancestor / 64;
        let mask = 1u64 << (ancestor % 64);
        (self.bits[descendant][w] & mask) != 0
    }

    fn directly_related(&self, a: usize, b: usize) -> bool {
        self.is_ancestor(a, b) || self.is_ancestor(b, a)
    }
}

// --------------------------------------------------------------------------- structural similarity

fn normalized_query(
    pipeline: &Pipeline,
    query: &Query,
    wrappers: &BTreeMap<String, WrapperInfo>,
    eq: &EquivalenceMap,
) -> Query {
    let mut out = query.clone();
    out.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        if let TableFactor::Table { name, alias, .. } = factor {
            let written = name.parts().join(".");
            let key = resolve_key(pipeline, &written);
            let canon = canonicalize_source(&key, wrappers, eq);
            if canon != key {
                let kept = alias.clone().unwrap_or_else(|| {
                    Ident::new(name.parts().last().cloned().unwrap_or_default())
                });
                let parts: Vec<&str> = canon.split('.').collect();
                *name = ObjectName::new(parts);
                *alias = Some(kept);
            }
        }
    });
    out
}

struct NearSite {
    size: usize,
    variant_idx: usize,
}

struct InternedVariant {
    layer_id: u32,
    shingles: Vec<u32>,
}

#[derive(Default)]
struct ModelSignature {
    exact_by_fp: Vec<(u32, bool)>,
    near_sites: Vec<NearSite>,
    blocking_fps: Vec<u32>,
}

struct ModelSites<'a> {
    sites: Vec<Fingerprinted<'a>>,
    text_cache: HashMap<String, (String, Option<String>)>,
}

fn structural_similarity(
    a: &ModelSignature,
    b: &ModelSignature,
    variants: &[InternedVariant],
    near_threshold: f64,
) -> f64 {
    // 1. Exact fingerprint match via sorted two-pointer merge.
    let (mut ia, mut ib) = (0usize, 0usize);
    let mut best = 0.0f64;
    while ia < a.exact_by_fp.len() && ib < b.exact_by_fp.len() {
        let (fpa, top_a) = a.exact_by_fp[ia];
        let (fpb, top_b) = b.exact_by_fp[ib];
        match fpa.cmp(&fpb) {
            std::cmp::Ordering::Less => ia += 1,
            std::cmp::Ordering::Greater => ib += 1,
            std::cmp::Ordering::Equal => {
                let score = if top_a && top_b { 1.0 } else { 0.9 };
                if score > best {
                    best = score;
                }
                if best >= 1.0 {
                    return 1.0;
                }
                ia += 1;
                ib += 1;
            }
        }
    }

    // 2. Near-duplicate shingle Jaccard (even when divergent lookup joins change `source_id`).
    for sa in &a.near_sites {
        let va = &variants[sa.variant_idx];
        for sb in &b.near_sites {
            let vb = &variants[sb.variant_idx];
            if va.layer_id == vb.layer_id {
                continue;
            }
            let (small, large) = if va.shingles.len() <= vb.shingles.len() {
                (va.shingles.len(), vb.shingles.len())
            } else {
                (vb.shingles.len(), va.shingles.len())
            };
            if large == 0 || (small as f64) < near_threshold * large as f64 {
                continue;
            }
            let sim = shingle_jaccard(&va.shingles, &vb.shingles);
            if sim >= near_threshold && sim > best {
                best = sim;
            }
        }
    }
    round_half_away(best, 3)
}

// --------------------------------------------------------------------------- keys & check_sql

fn choose_keys(a: &ModelEntry, b: &ModelEntry, matched_cols: &[String]) -> Vec<String> {
    let matched_set: BTreeSet<&str> = matched_cols.iter().map(String::as_str).collect();
    for keys in a.unique_keys.iter().chain(&b.unique_keys) {
        if !keys.is_empty() && keys.iter().all(|k| matched_set.contains(k.as_str())) {
            return keys.clone();
        }
    }
    let mut candidates = vec![
        "id".to_string(),
        format!("{}_id", singular(&last_part(&a.key).to_lowercase())),
        format!("{}_id", singular(&last_part(&b.key).to_lowercase())),
    ];
    let core_a: Vec<String> = a.core_tokens.iter().cloned().collect();
    if !core_a.is_empty() {
        candidates.push(format!("{}_id", singular(&core_a.join("_"))));
    }
    let core_b: Vec<String> = b.core_tokens.iter().cloned().collect();
    if !core_b.is_empty() {
        candidates.push(format!("{}_id", singular(&core_b.join("_"))));
    }
    for name in candidates {
        if matched_set.contains(name.as_str()) {
            return vec![name];
        }
    }
    if let Some(first_id) = matched_cols.iter().find(|c| c.ends_with("_id")) {
        return vec![first_id.clone()];
    }
    Vec::new()
}

fn overlap_check_sql(a_key: &str, b_key: &str, columns: &[String]) -> Option<String> {
    let a = quote_path(a_key)?;
    let b = quote_path(b_key)?;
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

fn overlap_id(a: &str, b: &str) -> String {
    let digest = Sha256::digest(format!("{a}\0{b}").as_bytes());
    format!("mo-{}", &hex::encode(digest)[..16])
}

pub(crate) fn deadline_passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

// --------------------------------------------------------------------------- discovery

struct ScoredPair {
    i: usize,
    j: usize,
    shared_count: usize,
    priority: f64,
    s_name: f64,
    s_sources: f64,
    s_cols: f64,
    shared_sources: Vec<String>,
    matched_cols: Vec<String>,
    has_rare_shared_source: bool,
}

enum PairOutcome {
    Candidate(Box<ModelOverlapCandidate>),
    Skipped(&'static str),
}

/// Discover pairs of in-repo SQLX models that likely compute overlapping base tables.
/// See the module documentation.
pub fn discover_model_overlaps(
    pipeline: &Pipeline,
    options: &ModelOverlapOptions<'_>,
) -> ModelOverlapReport {
    let wrappers = detect_thin_wrappers(pipeline);
    let eq = EquivalenceMap::new(options.stand_in_equivalences, pipeline);
    let models = gather_models(pipeline, options.schema, &wrappers, &eq);
    let mut report = ModelOverlapReport {
        models_analyzed: models.len(),
        ..ModelOverlapReport::default()
    };
    let skip = |reason: &str, n: usize, report: &mut ModelOverlapReport| {
        if n > 0 {
            *report.skipped.entry(reason.to_string()).or_default() += n;
        }
    };
    if models.len() < 2 {
        return report;
    }

    let col_weights =
        IdfWeights::from_items(models.len(), models.iter().map(|m| m.columns.as_slice()));
    let src_weights = IdfWeights::from_items(
        models.len(),
        models.iter().map(|m| m.base_sources.as_slice()),
    );
    let ancestors = AncestorMatrix::build(&models, pipeline);

    // Phase 1: normalize queries (unwrap thin wrappers + canonicalize stand-ins) in parallel.
    let mut normalized: Vec<Query> = Vec::with_capacity(models.len());
    for chunk in models.chunks(MODEL_CHUNK) {
        if deadline_passed(options.deadline) {
            report.timed_out = true;
            skip("deadline", models.len() - normalized.len(), &mut report);
            return report;
        }
        let part = par_map_balanced(chunk, MIN_PAR_CHUNK, |m| {
            let query = pipeline.model_query(&m.key).expect("filtered above");
            normalized_query(pipeline, query, &wrappers, &eq)
        });
        normalized.extend(part);
    }

    // Phase 2: extract fingerprinted SELECT sites once per model in bounded parallel chunks.
    let mut sites_by_model: Vec<ModelSites<'_>> = Vec::with_capacity(models.len());
    for chunk in normalized.chunks(MODEL_CHUNK) {
        if deadline_passed(options.deadline) {
            report.timed_out = true;
            skip("deadline", models.len() - sites_by_model.len(), &mut report);
            return report;
        }
        let chunk_refs: Vec<&Query> = chunk.iter().collect();
        let part = par_map_balanced(&chunk_refs, MIN_PAR_CHUNK, |&query| {
            let mut cte_plain_cache: HashMap<usize, String> = HashMap::new();
            let mut text_cache: HashMap<String, (String, Option<String>)> = HashMap::new();
            let sites = collect_query_sites(
                query,
                options.min_nodes,
                &mut cte_plain_cache,
                &mut text_cache,
            );
            ModelSites { sites, text_cache }
        });
        sites_by_model.extend(part);
    }

    // Phase 3: collect unique fingerprints in deterministic order and compute near variants.
    let mut fp_meta: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (mi, ms) in sites_by_model.iter().enumerate() {
        for (si, f) in ms.sites.iter().enumerate() {
            if f.size >= options.min_nodes {
                fp_meta.entry(f.fingerprint.as_str()).or_insert((mi, si));
            }
        }
    }
    let mut fp_to_id: HashMap<&str, u32> = HashMap::with_capacity(fp_meta.len());
    let mut unique_sites: Vec<(
        &Fingerprinted<'_>,
        &HashMap<String, (String, Option<String>)>,
    )> = Vec::with_capacity(fp_meta.len());
    for (id, (fp, (mi, si))) in fp_meta.into_iter().enumerate() {
        fp_to_id.insert(fp, id as u32);
        let ms = &sites_by_model[mi];
        unique_sites.push((&ms.sites[si], &ms.text_cache));
    }
    let mut raw_variants = Vec::with_capacity(unique_sites.len());
    for chunk in unique_sites.chunks(MODEL_CHUNK) {
        if deadline_passed(options.deadline) {
            report.timed_out = true;
            skip("deadline", models.len(), &mut report);
            return report;
        }
        let part = par_map_balanced(chunk, MIN_PAR_CHUNK, |(f, text_cache)| {
            let mut local_fp_cache: HashMap<String, String> = HashMap::new();
            build_raw_near_variant(f, text_cache, &mut local_fp_cache, options.min_nodes)
        });
        raw_variants.extend(part);
    }

    // Phase 4: intern shingles sequentially in deterministic `fp_id` order.
    let mut interner = ShingleInterner::new();
    let mut layer_ids: HashMap<String, u32> = HashMap::new();
    let mut variants: Vec<InternedVariant> = Vec::new();
    let mut fp_to_variant: Vec<Option<usize>> = Vec::with_capacity(raw_variants.len());
    for raw_opt in raw_variants {
        let Some(raw) = raw_opt else {
            fp_to_variant.push(None);
            continue;
        };
        let next_layer = layer_ids.len() as u32;
        let layer_id = *layer_ids.entry(raw.layer_key).or_insert(next_layer);
        let shingles = interner.intern_sorted(raw.raw_shingles);
        let idx = variants.len();
        variants.push(InternedVariant { layer_id, shingles });
        fp_to_variant.push(Some(idx));
    }

    let mut sigs: Vec<ModelSignature> = Vec::with_capacity(models.len());
    for ms in &sites_by_model {
        let mut sig = ModelSignature::default();
        let mut exact_map: BTreeMap<u32, bool> = BTreeMap::new();
        let mut near_sites: Vec<NearSite> = Vec::new();
        let mut block_set: BTreeSet<u32> = BTreeSet::new();
        for f in filtered_unwrapped(&ms.sites, options.min_nodes) {
            let fp_id = fp_to_id[f.fingerprint.as_str()];
            block_set.insert(fp_id);
            let is_top = f.site.location == "query";
            let entry = exact_map.entry(fp_id).or_insert(false);
            *entry |= is_top;
            if let Some(variant_idx) = fp_to_variant[fp_id as usize] {
                near_sites.push(NearSite {
                    size: f.size,
                    variant_idx,
                });
            }
        }
        near_sites.sort_by(|a, b| b.size.cmp(&a.size).then(a.variant_idx.cmp(&b.variant_idx)));
        near_sites.dedup_by(|a, b| a.variant_idx == b.variant_idx);
        near_sites.truncate(MAX_NEAR_SITES_PER_MODEL);
        sig.exact_by_fp = exact_map.into_iter().collect();
        sig.near_sites = near_sites;
        sig.blocking_fps = block_set.into_iter().collect();
        sigs.push(sig);
    }

    // Phase 5: block candidate pairs by shared rare base sources, core name tokens, and exact fps.
    let mut index: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let push_block = |index: &mut BTreeMap<String, Vec<usize>>, key: String, idx: usize| {
        let list = index.entry(key).or_default();
        if list.last() != Some(&idx) {
            list.push(idx);
        }
    };
    for (i, m) in models.iter().enumerate() {
        for src in &m.base_sources {
            if !src_weights.common(src) {
                push_block(&mut index, format!("s:{src}"), i);
            }
        }
        for tok in &m.core_tokens {
            push_block(&mut index, format!("n:{tok}"), i);
        }
        if !m.core_tokens.is_empty() {
            let joined = m.core_tokens.iter().cloned().collect::<Vec<_>>().join("_");
            push_block(&mut index, format!("j:{joined}"), i);
        }
        for &fp_id in &sigs[i].blocking_fps {
            push_block(&mut index, format!("f:{fp_id}"), i);
        }
    }

    let mut shared: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for members in index.values() {
        for x in 0..members.len() {
            for y in x + 1..members.len() {
                let (i, j) = (members[x], members[y]);
                if ancestors.directly_related(i, j) {
                    continue;
                }
                let pair_key = ordered(&models[i].key, &models[j].key);
                if options.excluded_pairs.contains(&pair_key) {
                    continue;
                }
                *shared.entry((i, j)).or_default() += 1;
            }
        }
    }

    let blocked: Vec<((usize, usize), usize)> = shared.into_iter().collect();
    let scored: Vec<ScoredPair> = par_map_ordered(&blocked, 64, |&((i, j), shared_count)| {
        let (a, b) = (&models[i], &models[j]);
        let s_name = name_similarity(&a.key, &b.key);
        let (s_sources, shared_sources) =
            weighted_jaccard(&a.base_sources, &b.base_sources, &src_weights);
        let has_rare_shared_source = shared_sources.iter().any(|s| !src_weights.common(s));
        let (s_cols, matched_cols) = weighted_jaccard(&a.columns, &b.columns, &col_weights);
        let priority = round_half_away(s_name + s_sources + s_cols, 3);
        ScoredPair {
            i,
            j,
            shared_count,
            priority,
            s_name,
            s_sources,
            s_cols,
            shared_sources,
            matched_cols,
            has_rare_shared_source,
        }
    });

    // Apply `max_partners_per_model` after priority sorting.
    let mut partners: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, sp) in scored.iter().enumerate() {
        partners.entry(sp.i).or_default().push(idx);
        partners.entry(sp.j).or_default().push(idx);
    }
    let mut kept: BTreeSet<usize> = BTreeSet::new();
    let mut capped = 0usize;
    for (mi, mut list) in partners {
        list.sort_by(|&ix, &iy| {
            let sx = &scored[ix];
            let sy = &scored[iy];
            let ox = if sx.i == mi { sx.j } else { sx.i };
            let oy = if sy.i == mi { sy.j } else { sy.i };
            sy.priority
                .total_cmp(&sx.priority)
                .then(sy.shared_count.cmp(&sx.shared_count))
                .then(sy.s_sources.total_cmp(&sx.s_sources))
                .then(sy.s_name.total_cmp(&sx.s_name))
                .then(models[ox].key.cmp(&models[oy].key))
        });
        capped += list.len().saturating_sub(options.max_partners_per_model);
        for idx in list.into_iter().take(options.max_partners_per_model) {
            kept.insert(idx);
        }
    }
    skip("partner_cap", capped, &mut report);

    let mut order: Vec<usize> = kept.into_iter().collect();
    order.sort_by(|&ix, &iy| {
        let sx = &scored[ix];
        let sy = &scored[iy];
        sy.priority
            .total_cmp(&sx.priority)
            .then(sy.s_sources.total_cmp(&sx.s_sources))
            .then(sy.s_name.total_cmp(&sx.s_name))
            .then(models[sx.i].key.cmp(&models[sy.i].key))
            .then(models[sx.j].key.cmp(&models[sy.j].key))
    });
    if order.len() > options.max_pairs {
        skip("pair_cap", order.len() - options.max_pairs, &mut report);
        order.truncate(options.max_pairs);
    }

    // Phase 6: evaluate structural similarity and corroboration in bounded parallel chunks.
    let total = order.len();
    let mut done = 0usize;
    for chunk in order.chunks(PAIR_CHUNK) {
        if deadline_passed(options.deadline) {
            report.timed_out = true;
            skip("deadline", total - done, &mut report);
            break;
        }
        let outcomes = par_map_ordered(chunk, MIN_PAR_CHUNK, |&idx| {
            let sp = &scored[idx];
            let (ma, mb) = if models[sp.i].key <= models[sp.j].key {
                (&models[sp.i], &models[sp.j])
            } else {
                (&models[sp.j], &models[sp.i])
            };
            let s_struct =
                structural_similarity(&sigs[sp.i], &sigs[sp.j], &variants, options.near_threshold);
            // Multi-signal corroboration so one generic column or one ubiquitous source never
            // triggers a candidate alone.
            let active_signals = usize::from(sp.s_name >= 0.4)
                + usize::from(sp.has_rare_shared_source)
                + usize::from(sp.s_cols >= 0.3 && sp.matched_cols.len() >= 2)
                + usize::from(s_struct >= options.near_threshold);
            if active_signals < 2 {
                return PairOutcome::Skipped("weak_evidence");
            }
            let confidence = round_half_away(
                1.0 - (1.0 - 0.35 * sp.s_name)
                    * (1.0 - 0.35 * sp.s_sources)
                    * (1.0 - 0.35 * sp.s_cols)
                    * (1.0 - 0.45 * s_struct),
                3,
            );
            if confidence < options.min_confidence {
                return PairOutcome::Skipped("below_min_confidence");
            }
            let keys = choose_keys(ma, mb, &sp.matched_cols);
            let check_cols = if !sp.matched_cols.is_empty() {
                &sp.matched_cols
            } else {
                &keys
            };
            let Some(check_sql) = overlap_check_sql(&ma.key, &mb.key, check_cols) else {
                return PairOutcome::Skipped("no_check");
            };
            let shared_set: BTreeSet<&str> = sp.shared_sources.iter().map(String::as_str).collect();
            let divergent_sources_a: Vec<String> = ma
                .direct_sources
                .iter()
                .filter(|s| !shared_set.contains(eq.canonical(s).as_str()))
                .cloned()
                .collect();
            let divergent_sources_b: Vec<String> = mb
                .direct_sources
                .iter()
                .filter(|s| !shared_set.contains(eq.canonical(s).as_str()))
                .cloned()
                .collect();
            let matched_column_count = sp.matched_cols.len();
            PairOutcome::Candidate(Box::new(ModelOverlapCandidate {
                id: overlap_id(&ma.key, &mb.key),
                models: [ma.key.clone(), mb.key.clone()],
                confidence,
                evidence: ModelOverlapEvidence {
                    name: sp.s_name,
                    sources: sp.s_sources,
                    columns: sp.s_cols,
                    structure: s_struct,
                    shared_base_sources: sp.shared_sources.clone(),
                    divergent_sources_a,
                    divergent_sources_b,
                    matched_columns: sp.matched_cols.clone(),
                    matched_column_count,
                    keys,
                    hypothesis: true,
                },
                check_sql,
                expect: "violations = 0",
            }))
        });
        for outcome in outcomes {
            report.pairs_compared += 1;
            match outcome {
                PairOutcome::Candidate(c) => report.candidates.push(*c),
                PairOutcome::Skipped(reason) => skip(reason, 1, &mut report),
            }
        }
        done += chunk.len();
    }
    report
        .candidates
        .sort_by(|a, b| b.confidence.total_cmp(&a.confidence).then(a.id.cmp(&b.id)));
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_overlap_project() -> Pipeline {
        let mut files = BTreeMap::new();
        files.insert(
            "workflow_settings.yaml".into(),
            "defaultProject: p\ndefaultDataset: d\n".into(),
        );
        files.insert(
            "definitions/sources/raw_routes.sqlx".into(),
            "config { type: \"declaration\", schema: \"raw_ops\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", dest: \"STRING\", service_date: \"DATE\", active: \"BOOL\" } }\n".into(),
        );
        files.insert(
            "definitions/sources/cal_legacy.sqlx".into(),
            "config { type: \"declaration\", schema: \"raw\", name: \"calendar_legacy\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n".into(),
        );
        files.insert(
            "definitions/sources/cal_curated.sqlx".into(),
            "config { type: \"declaration\", schema: \"curated\", name: \"calendar\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n".into(),
        );
        files.insert(
            "definitions/stg_a_routes.sqlx".into(),
            "config { type: \"table\", schema: \"stg_a\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE\n".into(),
        );
        files.insert(
            "definitions/stg_b_routes.sqlx".into(),
            "config { type: \"view\", schema: \"stg_b\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE QUALIFY ROW_NUMBER() OVER (PARTITION BY route_id ORDER BY service_date DESC) = 1\n".into(),
        );
        files.insert(
            "definitions/ops_route_base.sqlx".into(),
            "config { type: \"table\", schema: \"ops\", name: \"route_base\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_a\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"raw\", \"calendar_legacy\")} AS c ON b.service_date = c.cal_date\n".into(),
        );
        files.insert(
            "definitions/rpt_base_route.sqlx".into(),
            "config { type: \"table\", schema: \"rpt\", name: \"base_route\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_b\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"curated\", \"calendar\")} AS c ON b.service_date = c.cal_date\n".into(),
        );
        files.insert(
            "definitions/downstream_ops.sqlx".into(),
            "config { type: \"table\", schema: \"mart\", name: \"route_summary\" }\nSELECT route_id, origin, fiscal_week FROM ${ref(\"ops\", \"route_base\")}\n".into(),
        );
        kumosql_pipeline::loader::load_from_files(&files, None).unwrap()
    }

    #[test]
    fn detects_overlapping_base_models_across_wrappers_and_divergent_lookups() {
        let pipeline = synthetic_overlap_project();
        let report = discover_model_overlaps(
            &pipeline,
            &ModelOverlapOptions {
                min_nodes: 4,
                ..ModelOverlapOptions::default()
            },
        );
        let found = report
            .candidates
            .iter()
            .find(|c| c.models == ["p.ops.route_base", "p.rpt.base_route"])
            .unwrap_or_else(|| panic!("expected overlap candidate in {:?}", report.candidates));
        assert!(found.evidence.hypothesis);
        assert!(found.evidence.name >= 0.9, "{found:?}");
        assert!(
            found
                .evidence
                .shared_base_sources
                .contains(&"p.raw_ops.routes".to_string()),
            "{found:?}"
        );
        assert!(
            found
                .evidence
                .divergent_sources_a
                .contains(&"p.raw.calendar_legacy".to_string())
                && found
                    .evidence
                    .divergent_sources_b
                    .contains(&"p.curated.calendar".to_string()),
            "{found:?}"
        );
        assert!(found.evidence.structure >= 0.5, "{found:?}");
        assert!(found.evidence.keys.contains(&"route_id".to_string()));
        assert!(kumosql_sql::validate_generated_readonly_query(&found.check_sql).is_ok());
        // Direct ancestor/descendant pair must never be emitted.
        assert!(report
            .candidates
            .iter()
            .all(|c| !c.models.contains(&"p.mart.route_summary".to_string())));
    }

    #[test]
    fn excludes_declared_stand_in_pairs_and_respects_deadline() {
        let pipeline = synthetic_overlap_project();
        let excluded = BTreeSet::from([(
            "p.ops.route_base".to_string(),
            "p.rpt.base_route".to_string(),
        )]);
        let report = discover_model_overlaps(
            &pipeline,
            &ModelOverlapOptions {
                min_nodes: 4,
                excluded_pairs: &excluded,
                ..ModelOverlapOptions::default()
            },
        );
        assert!(report
            .candidates
            .iter()
            .all(|c| c.models != ["p.ops.route_base", "p.rpt.base_route"]));

        let expired = discover_model_overlaps(
            &pipeline,
            &ModelOverlapOptions {
                min_nodes: 4,
                deadline: Some(Instant::now() - std::time::Duration::from_secs(1)),
                ..ModelOverlapOptions::default()
            },
        );
        assert!(expired.timed_out);
        assert_eq!(expired.pairs_compared, 0);
    }

    #[test]
    fn deterministic_output_and_no_false_positive_on_single_generic_column() {
        let mut files = BTreeMap::new();
        files.insert(
            "workflow_settings.yaml".into(),
            "defaultProject: p\ndefaultDataset: d\n".into(),
        );
        for (name, src, uniq_col) in [
            ("alpha_orders", "raw.orders", "order_total"),
            ("beta_invoices", "raw.invoices", "invoice_num"),
            ("gamma_tickets", "raw.tickets", "ticket_priority"),
            ("delta_assets", "raw.assets", "asset_tag"),
        ] {
            files.insert(
                format!("definitions/{name}.sqlx"),
                format!(
                    "config {{ type: \"table\", schema: \"marts\", name: \"{name}\" }}\nSELECT id, {uniq_col} FROM {src} WHERE id > 0\n"
                ),
            );
        }
        let pipeline = kumosql_pipeline::loader::load_from_files(&files, None).unwrap();
        let opts = ModelOverlapOptions {
            min_nodes: 4,
            ..ModelOverlapOptions::default()
        };
        let a = serde_json::to_string(&discover_model_overlaps(&pipeline, &opts)).unwrap();
        let b = serde_json::to_string(&discover_model_overlaps(&pipeline, &opts)).unwrap();
        assert_eq!(a, b);
        let parsed = discover_model_overlaps(&pipeline, &opts);
        assert!(
            parsed.candidates.is_empty(),
            "unrelated models sharing only `id` should not match: {:?}",
            parsed.candidates
        );
    }

    #[test]
    fn a_model_over_a_self_joining_mirror_reads_the_mirrored_source() {
        use kumosql_pipeline::{Model, Target};
        let model = |dataset: &str, name: &str, sql: &str| {
            Model::new(
                Target::new("p", dataset, name),
                ModelKind::Table,
                sql.to_string(),
            )
        };
        let pipeline = Pipeline::new(
            [
                model(
                    "stg",
                    "routes",
                    "SELECT r.*, p.seen FROM p.raw.routes AS r LEFT JOIN p.stg.routes AS p ON r.id = p.id",
                ),
                model("mart", "copy", "SELECT id, name FROM p.stg.routes"),
                model("mart", "direct", "SELECT id, name FROM p.raw.routes"),
            ],
            vec![Target::new("p", "raw", "routes")],
            Default::default(),
        );
        let wrappers = detect_thin_wrappers(&pipeline);
        let eq = EquivalenceMap::new(&[], &pipeline);
        let models = gather_models(&pipeline, None, &wrappers, &eq);
        assert_eq!(models.len(), 3);
        for model in models {
            assert_eq!(model.base_sources, ["p.raw.routes"], "{}", model.key);
        }
    }
}
