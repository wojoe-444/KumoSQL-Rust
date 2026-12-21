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

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use kumosql_contracts::stand_in::{
    ColumnMapping, KeyColumn, KeyCoverage, StandInContract, StandInMode, STAND_IN_SCHEMA,
};
use kumosql_pipeline::{ModelKind, Pipeline, SchemaFile};
use kumosql_sql::ast::{Ident, ObjectName, Query, TableFactor};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::duplicates::{find_duplicates, find_near_duplicates, NearOptions};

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
fn column_similarity(
    a: &RootTable,
    b: &RootTable,
    weights: &ColumnWeights,
) -> (f64, usize, Vec<String>, bool) {
    let names_a: BTreeSet<&str> = a.columns.iter().map(|c| c.name.as_str()).collect();
    let names_b: BTreeSet<&str> = b.columns.iter().map(|c| c.name.as_str()).collect();
    let mut matched = 0usize;
    let mut conflicts = Vec::new();
    let mut gained = 0.0;
    for name in names_a.intersection(&names_b) {
        let w = weights.weight(name);
        let ta = a.column(name).and_then(|c| c.data_type.as_deref());
        let tb = b.column(name).and_then(|c| c.data_type.as_deref());
        matched += 1;
        if compatible(ta, tb) {
            gained += w;
        } else {
            gained += 0.5 * w;
            conflicts.push((*name).to_string());
        }
    }
    let inferred = a.all_inferred() || b.all_inferred();
    let total: f64 = if inferred {
        // containment over the side known only from its readers (the smaller when both are)
        let side = match (a.all_inferred(), b.all_inferred()) {
            (true, false) => &names_a,
            (false, true) => &names_b,
            _ if names_a.len() <= names_b.len() => &names_a,
            _ => &names_b,
        };
        side.iter().map(|n| weights.weight(n)).sum()
    } else {
        names_a.union(&names_b).map(|n| weights.weight(n)).sum()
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

/// The deterministic readers of `root` rewritten to read the placeholder, by model.
fn swapped_readers(pipeline: &Pipeline, root: &RootTable, limit: usize) -> BTreeMap<String, Query> {
    let mut out = BTreeMap::new();
    for reader in root.readers.iter().take(limit) {
        let Some(query) = pipeline.model_query(reader) else {
            continue;
        };
        if !kumosql_prover::volatile::scan_query(query)
            .blocking()
            .is_empty()
        {
            continue;
        }
        if let Some(q) = swapped(pipeline, query, &root.key) {
            out.insert(reader.clone(), q);
        }
    }
    out
}

/// The twins of `stand_in`'s and `canonical`'s readers, each reader once at its best match.
fn twins(
    stand_in: &BTreeMap<String, Query>,
    canonical: &BTreeMap<String, Query>,
    options: &DiscoveryOptions<'_>,
) -> Vec<TwinPair> {
    // a reader of both tables is not a twin of anything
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
                // the similarity of two members is at least that of the weaker one to the
                // representative's cluster; report the weaker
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

    // swapped readers, once per root
    let mut readers: Vec<BTreeMap<String, Query>> = Vec::with_capacity(roots.len());
    for root in &roots {
        if deadline_passed(options) {
            report.timed_out = true;
            break;
        }
        readers.push(swapped_readers(
            pipeline,
            root,
            options.max_readers_per_root,
        ));
    }
    if report.timed_out {
        skip("deadline", roots.len(), &mut report);
        return report;
    }

    // blocking: shared name tokens, rarer shared columns, shared reader fingerprints
    let mut index: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for (i, root) in roots.iter().enumerate() {
        let core = core_tokens(&root.key);
        for token in &core {
            index.entry(format!("n:{token}")).or_default().insert(i);
        }
        if !core.is_empty() {
            let joined = core.iter().cloned().collect::<Vec<_>>().join("_");
            index.entry(format!("j:{joined}")).or_default().insert(i);
        }
        for column in &root.columns {
            if !weights.common(&column.name) {
                index
                    .entry(format!("c:{}", column.name))
                    .or_default()
                    .insert(i);
            }
        }
        for query in readers[i].values() {
            let digest = Sha256::digest(format!("{query:?}").as_bytes());
            index
                .entry(format!("f:{}", hex::encode(&digest[..8])))
                .or_default()
                .insert(i);
        }
    }
    let mut shared: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for members in index.values() {
        let members: Vec<usize> = members.iter().copied().collect();
        for x in 0..members.len() {
            for y in x + 1..members.len() {
                *shared.entry((members[x], members[y])).or_default() += 1;
            }
        }
    }
    // each root keeps its best partners
    let mut partners: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    for (&(a, b), &n) in &shared {
        partners.entry(a).or_default().push((n, b));
        partners.entry(b).or_default().push((n, a));
    }
    let mut pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut capped = 0usize;
    for (root, mut list) in partners {
        list.sort_by(|x, y| y.0.cmp(&x.0).then(roots[x.1].key.cmp(&roots[y.1].key)));
        capped += list.len().saturating_sub(options.max_partners_per_root);
        for (_, other) in list.into_iter().take(options.max_partners_per_root) {
            pairs.insert((root.min(other), root.max(other)));
        }
    }
    skip("partner_cap", capped, &mut report);
    if pairs.len() > options.max_pairs {
        skip("pair_cap", pairs.len() - options.max_pairs, &mut report);
    }
    let pairs: Vec<(usize, usize)> = pairs.into_iter().take(options.max_pairs).collect();

    let total = pairs.len();
    for (done, (i, j)) in pairs.into_iter().enumerate() {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", total - done, &mut report);
            break;
        }
        report.pairs_compared += 1;
        let (a, b) = (&roots[i], &roots[j]);
        if a.columns.is_empty() || b.columns.is_empty() {
            skip("no_columns", 1, &mut report);
            continue;
        }
        let s_name = name_similarity(&a.key, &b.key);
        let (s_cols, matched, conflicts, inferred) = column_similarity(a, b, &weights);
        let (stand_in, canonical, basis) = direction(a, b);
        let (rs, rc) = if stand_in.key == a.key {
            (&readers[i], &readers[j])
        } else {
            (&readers[j], &readers[i])
        };
        let twin_pairs = twins(rs, rc, options);
        let denominator = stand_in.readers.len().min(canonical.readers.len()).max(1);
        let s_twin =
            round3((twin_pairs.iter().map(twin_weight).sum::<f64>() / denominator as f64).min(1.0));
        // a name alone never makes a candidate
        if s_cols < 0.5 && s_twin <= 0.0 {
            skip("weak_evidence", 1, &mut report);
            continue;
        }
        let confidence =
            round3(1.0 - (1.0 - 0.35 * s_name) * (1.0 - 0.5 * s_cols) * (1.0 - 0.7 * s_twin));
        if confidence < options.min_confidence {
            skip("below_min_confidence", 1, &mut report);
            continue;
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
        report.candidates.push(StandInCandidate {
            id: pair_id(&stand_in.key, &canonical.key),
            stand_in: stand_in.key.clone(),
            canonical: canonical.key.clone(),
            direction_basis: basis,
            confidence,
            evidence: StandInEvidence {
                name: s_name,
                columns: s_cols,
                twins: s_twin,
                matched_columns: matched,
                type_conflicts: conflicts,
                columns_inferred: inferred,
            },
            keys,
            column_map,
            twins: twin_pairs,
            stand_in_readers: stand_in.readers.clone(),
            already_declared: options
                .known_pairs
                .contains(&ordered(&stand_in.key, &canonical.key)),
        });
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
        RootTable {
            key: key.into(),
            columns: cols
                .iter()
                .map(|(n, t)| RootColumn {
                    name: n.to_string(),
                    data_type: (!t.is_empty()).then(|| t.to_string()),
                    inferred: t.is_empty(),
                })
                .collect(),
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
}
