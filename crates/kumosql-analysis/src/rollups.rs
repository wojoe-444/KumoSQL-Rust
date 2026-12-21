//! Find existing tables that already hold an attribute at a finer grain.
//!
//! When a query (or model) aggregates an attribute to a coarser grain, for example from city to
//! state, an existing table may already hold the same attribute at a finer grain. This module
//! reports such tables and says whether the coarser result can be computed from them.
//!
//! Derivability, per target attribute and candidate table:
//!
//! * `derivable_exact`: every aggregate decomposes (sum, count, min, max, and sums of products,
//!   or an average or ratio whose parts are all held), and the finer table's grain covers every
//!   coarser key, directly or through a known many-to-one mapping.
//! * `derivable_with_conditions`: decomposes only if something further holds (the missing
//!   pieces are named), or the mapping between grains changes over time.
//! * `not_derivable`: distinct aggregates, medians, percentiles and any other aggregate that needs
//!   the raw rows. Informational: the table still shows where the raw data lives.
//! * `unknown`: the mapping between the two grains is not known, or the row scope of the finer
//!   table cannot be lined up with the target's. The missing piece is named.
//!
//! A table that holds the attribute at the same grain is an overlap, not a roll-up, and a coarser
//! table cannot produce a finer result; both are ruled out.
//!
//! A column whose lineage is unknown does not hide the whole comparison. Each roll-up carries
//! `coverage` (`known_columns` of `total_columns` non-key target columns, and their `ratio`) and
//! the names of the `unknown_columns`: target columns with unknown lineage, and, when the finer
//! table has columns of unknown lineage, the measures those columns might hold. A table is
//! skipped as `incomplete_lineage` only when no column could be compared, or when the ratio is
//! below [`RollupOptions::min_coverage`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use kumosql_pipeline::Pipeline;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::overlap::{clamp_coverage, coverage_summary, Check, Coverage, MatchRole, OverlapError};
use crate::table_profile::{
    meaning_columns, profile_pipeline, profile_query, AttributeMeaning, DeclaredGrains,
    TableProfile,
};
use crate::table_roles::{infer_roles, RoleOptions, TableRole};

pub(crate) const DECOMPOSABLE: [&str; 6] =
    ["SUM", "COUNT", "MIN", "MAX", "LOGICAL_AND", "LOGICAL_OR"];
const JOIN: &str = "join:";

fn derivability_order(d: &str) -> u8 {
    match d {
        "derivable_exact" => 0,
        "derivable_with_conditions" => 1,
        "not_derivable" => 2,
        _ => 3,
    }
}

const ORDER: [&str; 4] = [
    "derivable_exact",
    "derivable_with_conditions",
    "not_derivable",
    "unknown",
];

/// A relationship from a finer key to a coarser one (column meanings as in a profile).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrainMapping {
    pub child: String,
    pub parent: String,
    pub many_to_one: bool,
    /// `None`: not verified.
    pub changes_over_time: Option<bool>,
    /// `None`: not verified.
    pub complete: Option<bool>,
}

impl GrainMapping {
    pub fn new(child: impl Into<String>, parent: impl Into<String>) -> Self {
        GrainMapping {
            child: child.into(),
            parent: parent.into(),
            many_to_one: true,
            changes_over_time: None,
            complete: None,
        }
    }
}

/// One roll-up result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollup {
    pub table: String,
    /// The target column; `None` when the whole table is undecided.
    pub attribute: Option<String>,
    pub derivability: String,
    pub aggregate: Vec<String>,
    /// The finer table's columns the result would be computed from.
    pub columns: Vec<String>,
    pub conditions: Vec<String>,
    pub missing: Vec<String>,
    pub checks: Vec<Check>,
    pub role: Option<MatchRole>,
    pub reason: String,
    /// How much of the target's non-key columns could be compared with this table; `None` when
    /// the whole table is undecided.
    pub coverage: Option<Coverage>,
    /// Target columns that could not be compared (names only), sorted.
    pub unknown_columns: Vec<String>,
}

impl Rollup {
    pub fn to_json(&self) -> Value {
        json!({
            "table": self.table,
            "attribute": self.attribute,
            "derivability": self.derivability,
            "aggregate": self.aggregate,
            "columns": self.columns,
            "conditions": self.conditions,
            "missing": self.missing,
            "checks": self.checks.iter().map(Check::to_json).collect::<Vec<_>>(),
            "role": self.role.as_ref().map(MatchRole::to_json),
            "reason": self.reason,
            "coverage": self.coverage.as_ref().map(Coverage::to_json),
            "unknown_columns": self.unknown_columns,
        })
    }
}

/// Roll-up results plus their coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollupResult {
    pub target: TableProfile,
    pub rollups: Vec<Rollup>,
    pub compared: usize,
    pub skipped: BTreeMap<String, usize>,
    pub candidates_in_scope: usize,
}

impl RollupResult {
    pub fn summary(&self) -> String {
        let mut text = coverage_summary(self.compared, &self.skipped);
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &self.rollups {
            *counts.entry(r.derivability.as_str()).or_default() += 1;
        }
        if counts.is_empty() {
            text.push_str(". No finer-grain source among the compared tables");
        } else {
            let parts: Vec<String> = ORDER
                .iter()
                .filter_map(|n| counts.get(n).map(|c| format!("{n} {c}")))
                .collect();
            text.push_str(&format!(". Finer-grain sources: {}", parts.join(", ")));
            let partial: BTreeSet<&str> = self
                .rollups
                .iter()
                .filter(|r| r.coverage.as_ref().is_some_and(|c| !c.complete()))
                .map(|r| r.table.as_str())
                .collect();
            if !partial.is_empty() {
                text.push_str(&format!(
                    "; {} table{} compared on the known columns only (see coverage)",
                    partial.len(),
                    if partial.len() == 1 { "" } else { "s" }
                ));
            }
        }
        text
    }

    pub fn to_json(&self) -> Value {
        json!({
            "summary": self.summary(),
            "target": self.target.to_json(),
            "rollups": self.rollups.iter().map(Rollup::to_json).collect::<Vec<_>>(),
            "compared": self.compared,
            "skipped": self.skipped,
            "candidates_in_scope": self.candidates_in_scope,
        })
    }
}

/// What to compare.
#[derive(Debug, Clone)]
pub enum RollupTarget<'a> {
    Sql(&'a str),
    Model(&'a str),
}

/// Options of [`find_rollups`].
#[derive(Debug, Clone, Default)]
pub struct RollupOptions<'a> {
    pub scope: Option<&'a BTreeSet<String>>,
    pub roles: Option<&'a BTreeMap<String, TableRole>>,
    pub declared_grain: Option<&'a DeclaredGrains>,
    /// Many-to-one relationships the pipeline cannot show.
    pub mappings: Vec<GrainMapping>,
    /// Smallest share (`0..=1`) of the target's non-key columns that must be comparable with a
    /// table. The default is [`DEFAULT_ROLLUP_MIN_COVERAGE`]: roll-ups are decided per attribute, so a
    /// target with few known columns still gets exact results for those columns.
    pub min_coverage: Option<f64>,
}

/// The default [`RollupOptions::min_coverage`]: any comparable column is enough.
pub const DEFAULT_ROLLUP_MIN_COVERAGE: f64 = 0.0;

/// Find existing tables among `(name, sql)` pairs that hold the aggregated attributes of
/// `target` at a finer grain.
pub fn find_rollups_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    target: RollupTarget<'_>,
    options: &RollupOptions<'_>,
) -> Result<RollupResult, OverlapError> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    find_rollups(&pipeline, target, options)
}

/// Existing tables that hold the aggregated attributes of the target at a finer grain.
pub fn find_rollups(
    pipeline: &Pipeline,
    target: RollupTarget<'_>,
    options: &RollupOptions<'_>,
) -> Result<RollupResult, OverlapError> {
    let empty = DeclaredGrains::new();
    let declared = options.declared_grain.unwrap_or(&empty);
    let profiles = profile_pipeline(pipeline, declared);
    find_rollups_with_profiles(pipeline, &profiles, target, options)
}

pub(crate) fn find_rollups_with_profiles(
    pipeline: &Pipeline,
    profiles: &BTreeMap<String, TableProfile>,
    target: RollupTarget<'_>,
    options: &RollupOptions<'_>,
) -> Result<RollupResult, OverlapError> {
    let empty = DeclaredGrains::new();
    let declared = options.declared_grain.unwrap_or(&empty);
    let (target_key, target_profile) = match target {
        RollupTarget::Sql(sql) => (None, profile_query(pipeline, sql, declared)),
        RollupTarget::Model(model) => {
            let key = pipeline.resolve(model).unwrap_or_else(|| model.to_string());
            let profile = profiles
                .get(&key)
                .cloned()
                .ok_or(OverlapError::UnknownModel)?;
            (Some(key), profile)
        }
    };
    let inferred;
    let roles = match options.roles {
        Some(r) => r,
        None => {
            inferred = infer_roles(pipeline, &RoleOptions::default());
            &inferred
        }
    };
    let min_coverage = clamp_coverage(options.min_coverage, DEFAULT_ROLLUP_MIN_COVERAGE);
    let known = mappings(profiles, &options.mappings);
    let prep = RollupTargetPrep::new(&target_profile, &known);
    let mut joins = JoinCache::new(pipeline);
    let mut results = Vec::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let (mut compared, mut in_scope) = (0, 0);
    for key in pipeline.models.keys() {
        if Some(key) == target_key.as_ref() {
            continue;
        }
        if let Some(keep) = options.scope {
            if !keep.contains(key) {
                *skipped.entry("outside_scope".into()).or_default() += 1;
                continue;
            }
        }
        in_scope += 1;
        let found = compare_prepared(
            &prep,
            &target_profile,
            &profiles[key],
            key,
            &mut joins,
            min_coverage,
        );
        let role = roles.get(key).map(|r| MatchRole {
            role: r.role.clone(),
            confidence: r.confidence.clone(),
        });
        if let Some(undecided) = found.iter().find(|r| r.attribute.is_none()) {
            let reason = undecided.reason.split(':').next().unwrap_or("").to_string();
            *skipped.entry(reason).or_default() += 1;
        } else {
            compared += 1;
        }
        results.extend(found.into_iter().map(|mut r| {
            r.role = role.clone();
            r
        }));
    }
    results.sort_by(|a, b| {
        derivability_order(&a.derivability)
            .cmp(&derivability_order(&b.derivability))
            .then(a.table.cmp(&b.table))
            .then(
                a.attribute
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.attribute.as_deref().unwrap_or("")),
            )
    });
    Ok(RollupResult {
        target: target_profile,
        rollups: results,
        compared,
        skipped,
        candidates_in_scope: in_scope,
    })
}

/// The column part of a `col:` meaning, without the table (a field keeps its path).
fn short(meaning: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^field\((.+), ([a-z0-9_.]+)\)$").expect("valid regex"));
    if let Some(c) = re.captures(meaning) {
        return format!("{}.{}", short(&c[1]), &c[2]);
    }
    meaning.rsplit('.').next().unwrap_or(meaning).to_string()
}

/// Every `agg:FN(args)` in a meaning as `(FN, args)`.
pub(crate) fn split_calls(meaning: &str) -> Vec<(String, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"agg:([A-Z_0-9]+)\(").expect("valid regex"));
    let bytes = meaning.as_bytes();
    let mut calls = Vec::new();
    for m in re.captures_iter(meaning) {
        let whole = m.get(0).expect("match");
        let (mut depth, mut i) = (1i32, whole.end());
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if depth == 0 {
            calls.push((m[1].to_string(), meaning[whole.end()..i - 1].to_string()));
        }
    }
    calls
}

fn mappings(
    profiles: &BTreeMap<String, TableProfile>,
    given: &[GrainMapping],
) -> Vec<GrainMapping> {
    let mut found = given.to_vec();
    for profile in profiles.values() {
        if profile.grain.keys.len() != 1 || !profile.grain.known() {
            continue;
        }
        let Some(key_attr) = profile.attribute(&profile.grain.keys[0]) else {
            continue;
        };
        let Some(key_meaning) = key_attr
            .meaning
            .clone()
            .filter(|m| key_attr.is_known() && m.starts_with("col:"))
        else {
            continue;
        };
        for attr in &profile.attributes {
            if let Some(m) = &attr.meaning {
                if attr.is_known() && m.starts_with("col:") && *m != key_meaning {
                    found.push(GrainMapping::new(key_meaning.clone(), m.clone()));
                }
            }
        }
    }
    found
}

/// A calendar truncation of a held value is a many-to-one, unchanging, total mapping.
fn truncation(parent: &str, child: &str) -> Option<GrainMapping> {
    if !parent.starts_with("expr:") || !parent.contains("_TRUNC(") || child == parent {
        return None;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^expr:(?:DATE|DATETIME|TIMESTAMP)_TRUNC\((?P<inner>.+), (?:YEAR|ISOYEAR|QUARTER|MONTH|WEEK(?:\([A-Z]+\))?|ISOWEEK|DAY|HOUR|MINUTE)\)$")
            .expect("valid regex")
    });
    let found = re.captures(parent)?;
    let inner = child.strip_prefix("expr:").unwrap_or(child);
    if &found["inner"] != inner {
        return None;
    }
    Some(GrainMapping {
        child: child.into(),
        parent: parent.into(),
        many_to_one: true,
        changes_over_time: Some(false),
        complete: Some(true),
    })
}

/// Whether a model, or anything it reads, joins tables (rows may repeat).
struct JoinCache<'a> {
    pipeline: &'a Pipeline,
    own: HashMap<String, bool>,
    any: HashMap<String, bool>,
}

impl<'a> JoinCache<'a> {
    fn new(pipeline: &'a Pipeline) -> Self {
        JoinCache {
            pipeline,
            own: HashMap::new(),
            any: HashMap::new(),
        }
    }

    fn joins(&mut self, key: &str) -> bool {
        if let Some(&v) = self.own.get(key) {
            return v;
        }
        let check_query = |q: &kumosql_sql::ast::Query| {
            let mut any = false;
            q.walk_selects(|select| {
                if select.from.len() > 1 || select.from.iter().any(|t| !t.joins.is_empty()) {
                    any = true;
                }
            });
            any
        };
        let found = if let Some(q) = self.pipeline.parsed_queries().get(key) {
            check_query(q)
        } else {
            self.pipeline
                .models
                .get(key)
                .and_then(|m| kumosql_sql::parse_statements(&m.sql).ok())
                .is_some_and(|statements| {
                    let mut any = false;
                    for s in &statements {
                        s.walk_selects(|select| {
                            if select.from.len() > 1
                                || select.from.iter().any(|t| !t.joins.is_empty())
                            {
                                any = true;
                            }
                        });
                    }
                    any
                })
        };
        self.own.insert(key.to_string(), found);
        found
    }

    fn any_join(&mut self, key: &str) -> bool {
        if let Some(&v) = self.any.get(key) {
            return v;
        }
        let upstream = self.pipeline.upstream();
        let mut seen = BTreeSet::new();
        let mut todo = vec![key];
        let mut found = false;
        while let Some(current) = todo.pop() {
            if !seen.insert(current) {
                continue;
            }
            if let Some(&cached) = self.any.get(current) {
                if cached {
                    found = true;
                    break;
                }
                continue;
            }
            if self.pipeline.models.contains_key(current) && self.joins(current) {
                found = true;
                break;
            }
            if let Some(parents) = upstream.get(current) {
                todo.extend(parents.iter().map(String::as_str));
            }
        }
        self.any.insert(key.to_string(), found);
        found
    }
}

fn unknown(key: &str, reason: &str) -> Vec<Rollup> {
    vec![Rollup {
        table: key.into(),
        attribute: None,
        derivability: "unknown".into(),
        aggregate: Vec::new(),
        columns: Vec::new(),
        conditions: Vec::new(),
        missing: vec![reason
            .split_once(": ")
            .map(|(_, r)| r)
            .unwrap_or(reason)
            .to_string()],
        checks: vec![
            Check::new("lineage", "unknown", reason),
            Check::new("grain", "unknown", reason),
            Check::new("row_scope", "unknown", ""),
        ],
        role: None,
        reason: reason.into(),
        coverage: None,
        unknown_columns: Vec::new(),
    }]
}

struct PreppedMeasure<'t> {
    attr: &'t AttributeMeaning,
    meaning: String,
    calls: Vec<(String, String, Vec<String>)>,
    functions: Vec<String>,
}

struct RollupReady<'t> {
    target_keys: Vec<String>,
    target_key_set: BTreeSet<String>,
    measures: Vec<PreppedMeasure<'t>>,
    non_key_len: usize,
    target_unknown: BTreeSet<String>,
    same: BTreeMap<String, String>,
    mappings: Vec<GrainMapping>,
    relevant_meanings: HashSet<String>,
    relevant_raw: HashSet<String>,
    target_filters: BTreeSet<String>,
}

enum RollupTargetState<'t> {
    Invalid(&'static str),
    Empty,
    Ready(Box<RollupReady<'t>>),
}

struct RollupTargetPrep<'t> {
    state: RollupTargetState<'t>,
}

impl<'t> RollupTargetPrep<'t> {
    fn new(target: &'t TableProfile, known_mappings: &[GrainMapping]) -> Self {
        if !target.grain.known() {
            return RollupTargetPrep {
                state: RollupTargetState::Invalid("grain_unknown: the target's grain is unknown"),
            };
        }
        let mut raw_target_keys = Vec::new();
        for column in &target.grain.keys {
            match target
                .attribute(column)
                .filter(|a| a.is_known())
                .and_then(|a| a.meaning.as_deref())
            {
                Some(m) => raw_target_keys.push(m),
                None => {
                    return RollupTargetPrep {
                        state: RollupTargetState::Invalid(
                            "grain_unknown: a target grain column has unknown meaning",
                        ),
                    }
                }
            }
        }
        let same = equivalences(target);
        let canon = |m: &str| same.get(m).cloned().unwrap_or_else(|| m.to_string());
        let mut measures = Vec::new();
        let mut relevant_meanings = HashSet::new();
        let mut relevant_raw = HashSet::new();
        for a in &target.attributes {
            let m = a.meaning.as_deref().unwrap_or("");
            if !a.is_known() || target.grain.keys.contains(&a.column) || m.starts_with("window:") {
                continue;
            }
            let raw_calls = split_calls(m);
            if raw_calls.is_empty() {
                continue;
            }
            relevant_meanings.insert(m.to_string());
            let mut functions_set = BTreeSet::new();
            let mut calls = Vec::with_capacity(raw_calls.len());
            for (func, args) in raw_calls {
                let distinct = args.starts_with("DISTINCT ");
                functions_set.insert(if distinct {
                    "COUNT DISTINCT".to_string()
                } else {
                    func.clone()
                });
                let cols = meaning_columns(&args);
                for c in &cols {
                    relevant_raw.insert(canon(c));
                }
                if func == "AVG" && !distinct {
                    relevant_meanings.insert(format!("agg:SUM({args})"));
                    relevant_meanings.insert(format!("agg:COUNT({args})"));
                    relevant_meanings.insert(format!("agg:AVG({args})"));
                } else {
                    relevant_meanings.insert(format!("agg:{func}({args})"));
                }
                calls.push((func, args, cols));
            }
            measures.push(PreppedMeasure {
                attr: a,
                meaning: m.to_string(),
                calls,
                functions: functions_set.into_iter().collect(),
            });
        }
        let non_key: Vec<&AttributeMeaning> = target
            .attributes
            .iter()
            .filter(|a| !target.grain.keys.contains(&a.column))
            .collect();
        let target_unknown: BTreeSet<String> = non_key
            .iter()
            .filter(|a| !a.is_known())
            .map(|a| a.column.clone())
            .collect();
        if measures.is_empty() {
            return if !non_key.is_empty() && target_unknown.len() == non_key.len() {
                RollupTargetPrep {
                    state: RollupTargetState::Invalid(
                        "incomplete_lineage: no non-key target column has known lineage",
                    ),
                }
            } else {
                RollupTargetPrep {
                    state: RollupTargetState::Empty,
                }
            };
        }
        let target_keys: Vec<String> = raw_target_keys.into_iter().map(canon).collect();
        let target_key_set: BTreeSet<String> = target_keys.iter().cloned().collect();
        let mappings: Vec<GrainMapping> = known_mappings
            .iter()
            .map(|m| GrainMapping {
                child: canon(&m.child),
                parent: canon(&m.parent),
                ..m.clone()
            })
            .collect();
        let target_filters: BTreeSet<String> = target
            .row_scope
            .filters
            .iter()
            .filter(|f| !f.starts_with(JOIN))
            .cloned()
            .collect();
        RollupTargetPrep {
            state: RollupTargetState::Ready(Box::new(RollupReady {
                target_keys,
                target_key_set,
                measures,
                non_key_len: non_key.len(),
                target_unknown,
                same,
                mappings,
                relevant_meanings,
                relevant_raw,
                target_filters,
            })),
        }
    }
}

fn compare_prepared(
    prep: &RollupTargetPrep<'_>,
    target: &TableProfile,
    candidate: &TableProfile,
    key: &str,
    joins: &mut JoinCache<'_>,
    min_coverage: f64,
) -> Vec<Rollup> {
    let RollupTargetState::Ready(ready) = &prep.state else {
        return match prep.state {
            RollupTargetState::Invalid(reason) => unknown(key, reason),
            RollupTargetState::Empty => Vec::new(),
            RollupTargetState::Ready(_) => unreachable!(),
        };
    };
    let RollupReady {
        target_keys,
        target_key_set,
        measures,
        non_key_len,
        target_unknown,
        same,
        mappings: base_mappings,
        relevant_meanings,
        relevant_raw,
        target_filters,
    } = ready.as_ref();
    let known_attrs: Vec<&AttributeMeaning> = candidate
        .attributes
        .iter()
        .filter(|a| a.is_known())
        .collect();
    let hidden = candidate.attributes.is_empty() || known_attrs.len() != candidate.attributes.len();
    let any_relevant = known_attrs.iter().any(|a| {
        a.meaning.as_deref().is_some_and(|m| {
            relevant_meanings.contains(m)
                || ((m.starts_with("col:") || m.starts_with("field("))
                    && (relevant_raw.contains(m)
                        || same.get(m).is_some_and(|c| relevant_raw.contains(c))))
        })
    });
    if !any_relevant {
        return if hidden {
            unknown(key, "incomplete_lineage: the table's lineage is incomplete")
        } else {
            Vec::new()
        };
    }
    let mut sorted = known_attrs;
    sorted.sort_by_key(|a| a.column.to_lowercase());
    let mut by_meaning: BTreeMap<&str, &AttributeMeaning> = BTreeMap::new();
    for a in sorted {
        if let Some(m) = a.meaning.as_deref() {
            by_meaning.entry(m).or_insert(a);
        }
    }
    let canon = |m: &str| same.get(m).cloned().unwrap_or_else(|| m.to_string());
    let raw: BTreeMap<String, &AttributeMeaning> = by_meaning
        .iter()
        .filter(|(m, _)| m.starts_with("col:") || m.starts_with("field("))
        .map(|(m, &a)| (canon(m), a))
        .collect();
    let held: BTreeMap<String, &AttributeMeaning> = by_meaning
        .iter()
        .filter(|(m, _)| m.starts_with("col:") || m.starts_with("field(") || m.starts_with("expr:"))
        .map(|(m, &a)| (canon(m), a))
        .collect();
    let mut extra_mappings: Vec<GrainMapping> = Vec::new();
    for tk in target_keys {
        if tk.starts_with("expr:") && tk.contains("_TRUNC(") {
            for h in held.keys() {
                if let Some(m) = truncation(tk, h) {
                    extra_mappings.push(m);
                }
            }
        }
    }
    let ctx = Ctx {
        target,
        target_keys,
        target_key_set,
        target_filters,
        same,
        candidate,
        key,
        by_meaning: &by_meaning,
        raw: &raw,
        held: &held,
        base_mappings,
        extra_mappings: &extra_mappings,
    };
    let mut out: Vec<Rollup> = measures
        .iter()
        .filter_map(|m| one_attribute(&ctx, m, joins))
        .collect();
    if out.is_empty() {
        return if hidden {
            unknown(key, "incomplete_lineage: the table's lineage is incomplete")
        } else {
            Vec::new()
        };
    }
    if !candidate.grain.known() && out.iter().any(|r| r.checks[1].detail != "raw rows") {
        return unknown(key, "grain_unknown: the table's grain is unknown");
    }
    // A measure the table's hidden columns might hold cannot be ruled in or out.
    let mut unknown_columns = target_unknown.clone();
    if hidden {
        let decided: BTreeSet<&str> = out.iter().filter_map(|r| r.attribute.as_deref()).collect();
        unknown_columns.extend(
            measures
                .iter()
                .filter(|m| !decided.contains(m.attr.column.as_str()))
                .map(|m| m.attr.column.clone()),
        );
    }
    let coverage = Coverage::new(non_key_len - unknown_columns.len(), *non_key_len);
    if coverage.ratio < min_coverage {
        return unknown(
            key,
            &format!(
                "incomplete_lineage: only {} of {} target columns could be compared (minimum {}%)",
                coverage.known_columns,
                non_key_len,
                (min_coverage * 100.0).round()
            ),
        );
    }
    let unknown_columns: Vec<String> = unknown_columns.into_iter().collect();
    for r in &mut out {
        r.coverage = Some(coverage.clone());
        r.unknown_columns = unknown_columns.clone();
    }
    out
}

/// Columns the target equates in its joins, each mapped to one representative.
fn equivalences(target: &TableProfile) -> BTreeMap<String, String> {
    let mut parent: BTreeMap<String, String> = BTreeMap::new();
    fn find(parent: &BTreeMap<String, String>, x: &str) -> String {
        let mut x = x.to_string();
        while let Some(p) = parent.get(&x) {
            if *p == x {
                break;
            }
            x = p.clone();
        }
        x
    }
    for text in &target.row_scope.filters {
        if text.starts_with(JOIN) {
            let cols = meaning_columns(text);
            if cols.len() == 2 {
                let (a, b) = (find(&parent, &cols[0]), find(&parent, &cols[1]));
                if a != b {
                    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
                    parent.insert(hi, lo);
                }
            }
        }
    }
    let keys: Vec<String> = parent.keys().cloned().collect();
    keys.into_iter()
        .map(|x| {
            let r = find(&parent, &x);
            (x, r)
        })
        .collect()
}

struct Ctx<'c> {
    target: &'c TableProfile,
    target_keys: &'c [String],
    target_key_set: &'c BTreeSet<String>,
    target_filters: &'c BTreeSet<String>,
    same: &'c BTreeMap<String, String>,
    candidate: &'c TableProfile,
    key: &'c str,
    by_meaning: &'c BTreeMap<&'c str, &'c AttributeMeaning>,
    raw: &'c BTreeMap<String, &'c AttributeMeaning>,
    held: &'c BTreeMap<String, &'c AttributeMeaning>,
    base_mappings: &'c [GrainMapping],
    extra_mappings: &'c [GrainMapping],
}

struct Availability {
    missing: Vec<String>,
    uncombinable: Vec<String>,
    columns: BTreeSet<String>,
    relevant: bool,
    used_raw: bool,
}

fn availability(
    calls: &[(String, String, Vec<String>)],
    meaning: &str,
    by_meaning: &BTreeMap<&str, &AttributeMeaning>,
    raw: &BTreeMap<String, &AttributeMeaning>,
) -> Availability {
    let mut out = Availability {
        missing: Vec::new(),
        uncombinable: Vec::new(),
        columns: BTreeSet::new(),
        relevant: by_meaning.contains_key(meaning),
        used_raw: false,
    };
    let mut pending: Vec<String> = Vec::new();
    for (function, args, cols) in calls {
        let hold = |f: &str, columns: &mut BTreeSet<String>| -> bool {
            let key = format!("agg:{f}({args})");
            match by_meaning.get(key.as_str()) {
                Some(found) => {
                    columns.insert(found.column.clone());
                    true
                }
                None => false,
            }
        };
        let label = {
            let names: BTreeSet<String> = cols.iter().map(|c| short(c)).collect();
            if names.is_empty() {
                "the value".to_string()
            } else {
                names.into_iter().collect::<Vec<_>>().join(", ")
            }
        };
        let distinct = args.starts_with("DISTINCT ");
        if !cols.is_empty() && cols.iter().all(|c| raw.contains_key(c.as_str())) {
            out.relevant = true;
            out.used_raw = true;
            out.columns
                .extend(cols.iter().map(|c| raw[c.as_str()].column.clone()));
        } else if function == "AVG" && !distinct {
            let has_sum = hold("SUM", &mut out.columns);
            let has_count = hold("COUNT", &mut out.columns);
            let has_avg = hold("AVG", &mut out.columns);
            out.relevant = out.relevant || has_avg || has_sum || has_count;
            if !has_sum {
                pending.push(format!("sum of {label} at the finer grain"));
            }
            if !has_count {
                pending.push(format!("count of non-null {label} at the finer grain"));
            }
        } else if DECOMPOSABLE.contains(&function.as_str()) && !distinct {
            if hold(function, &mut out.columns) {
                out.relevant = true;
            } else if args.is_empty() {
                pending.push("row count at the finer grain".into());
            } else {
                pending.push(format!(
                    "{} of {label} at the finer grain",
                    function.to_lowercase()
                ));
            }
        } else {
            let held = hold(function, &mut out.columns);
            out.relevant = held || out.relevant;
            out.uncombinable.push(if distinct {
                "COUNT DISTINCT".into()
            } else {
                function.clone()
            });
        }
    }
    if out.relevant {
        out.missing.extend(pending);
    }
    out
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

fn one_attribute(
    ctx: &Ctx<'_>,
    measure: &PreppedMeasure<'_>,
    joins: &mut JoinCache<'_>,
) -> Option<Rollup> {
    let attr = measure.attr;
    let meaning = measure.meaning.as_str();
    let functions = &measure.functions;
    let mut found = availability(&measure.calls, meaning, ctx.by_meaning, ctx.raw);
    if !found.relevant {
        return None;
    }
    let cand_keys: BTreeSet<&str> = ctx
        .candidate
        .grain
        .keys
        .iter()
        .filter_map(|c| {
            ctx.candidate
                .attribute(c)
                .and_then(|a| a.meaning.as_deref())
        })
        .collect();
    if !found.used_raw
        && ctx.candidate.grain.known()
        && cand_keys.iter().all(|k| ctx.target_key_set.contains(*k))
    {
        return None;
    }
    let mut conditions: Vec<String> = Vec::new();
    let mut grain_missing: Vec<String> = Vec::new();
    let mut grain_detail: Vec<String> = Vec::new();
    let mut mapping_changes = false;
    for (column, tk) in ctx.target.grain.keys.iter().zip(ctx.target_keys.iter()) {
        if let Some(h) = ctx.held.get(tk) {
            grain_detail.push(format!("{column} is held directly"));
            found.columns.insert(h.column.clone());
            continue;
        }
        let via = ctx
            .base_mappings
            .iter()
            .chain(ctx.extra_mappings.iter())
            .find(|m| m.parent == *tk && ctx.held.contains_key(&m.child));
        match via {
            None => grain_missing.push(format!(
                "mapping from the finer table's grain to '{column}' (many-to-one)"
            )),
            Some(m) if !m.many_to_one => grain_missing.push(format!(
                "a many-to-one mapping to '{column}' (the known mapping is not many-to-one)"
            )),
            Some(m) => {
                let child = &ctx.held[&m.child];
                found.columns.insert(child.column.clone());
                grain_detail.push(format!(
                    "{column} is reached through a mapping from {}",
                    child.column
                ));
                match m.changes_over_time {
                    Some(true) => {
                        mapping_changes = true;
                        conditions.push(format!(
                            "rows must be assigned to '{column}' using the mapping that applied when they occurred"
                        ));
                    }
                    None => conditions.push(format!(
                        "the mapping to '{column}' does not change over time"
                    )),
                    Some(false) => {}
                }
                if m.complete != Some(true) {
                    conditions.push(format!(
                        "every finer-grain value has a '{column}' (rows with none would be dropped)"
                    ));
                }
            }
        }
    }
    let detail = if grain_detail.is_empty() && grain_missing.is_empty() {
        "raw rows".to_string()
    } else {
        grain_detail
            .iter()
            .chain(grain_missing.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join("; ")
    };
    let grain_check = Check::new(
        "grain",
        if grain_missing.is_empty() {
            "matched"
        } else {
            "unknown"
        },
        if found.used_raw && grain_missing.is_empty() {
            "raw rows".to_string()
        } else {
            detail
        },
    );
    let (scope_check, scope_conditions, scope_missing) = scope(
        ctx.target,
        ctx.candidate,
        ctx.target_filters,
        ctx.same,
        ctx.raw,
    );
    conditions.extend(scope_conditions);
    let checks = vec![
        Check::new(
            "lineage",
            "matched",
            if found.used_raw {
                "the attribute's raw values are held"
            } else {
                "the attribute is held at a finer grain"
            },
        ),
        grain_check,
        scope_check,
    ];
    let columns: Vec<String> = found.columns.iter().cloned().collect();
    let result = |kind: &str, extra: Vec<String>, gaps: Vec<String>, reason: String| Rollup {
        table: ctx.key.into(),
        attribute: Some(attr.column.clone()),
        derivability: kind.into(),
        aggregate: functions.clone(),
        columns: columns.clone(),
        conditions: dedup(conditions.iter().cloned().chain(extra).collect()),
        missing: dedup(gaps),
        checks: checks.clone(),
        role: None,
        reason,
        coverage: None,
        unknown_columns: Vec::new(),
    };
    let unresolved: Vec<String> = grain_missing
        .iter()
        .chain(scope_missing.iter())
        .cloned()
        .collect();
    if !unresolved.is_empty() {
        let reason = format!(
            "the finer table cannot be lined up with the target: {}",
            unresolved.join("; ")
        );
        return Some(result("unknown", Vec::new(), unresolved, reason));
    }
    if !found.uncombinable.is_empty() && !found.used_raw {
        let names: BTreeSet<String> = found.uncombinable.iter().cloned().collect();
        let reason = format!(
            "{} cannot be combined from finer results; the table shows where the raw data lives",
            names.into_iter().collect::<Vec<_>>().join(", ")
        );
        return Some(result("not_derivable", Vec::new(), Vec::new(), reason));
    }
    let mut extra = Vec::new();
    if meaning.contains("ROUND(") {
        extra.push("rounding is applied once, after combining, as in the target".to_string());
    }
    if joins.any_join(ctx.key) {
        extra.push("joins in the finer table neither repeat nor drop the measure's rows (no double counting)".to_string());
    }
    if !found.missing.is_empty() {
        let reason = format!(
            "needs additional columns at the finer grain: {}",
            found.missing.join("; ")
        );
        return Some(result(
            "derivable_with_conditions",
            extra,
            found.missing.clone(),
            reason,
        ));
    }
    if mapping_changes {
        return Some(result(
            "derivable_with_conditions",
            extra,
            Vec::new(),
            "the grain mapping changes over time".into(),
        ));
    }
    let reason = if found.used_raw {
        "computed from the raw rows"
    } else {
        "the aggregates combine exactly"
    };
    Some(result("derivable_exact", extra, Vec::new(), reason.into()))
}

/// Compare row scopes. Join predicates only line rows up; they are not filters.
fn scope(
    target: &TableProfile,
    candidate: &TableProfile,
    tf: &BTreeSet<String>,
    same: &BTreeMap<String, String>,
    raw: &BTreeMap<String, &AttributeMeaning>,
) -> (Check, Vec<String>, Vec<String>) {
    let (t, c) = (&target.row_scope, &candidate.row_scope);
    let cf: BTreeSet<&str> = c
        .filters
        .iter()
        .filter(|f| !f.starts_with(JOIN))
        .map(String::as_str)
        .collect();
    if !(t.comparable && c.comparable) {
        let who = if !t.comparable {
            "target"
        } else {
            "finer table"
        };
        return (
            Check::new(
                "row_scope",
                "unknown",
                format!("the {who}'s row scope cannot be compared"),
            ),
            Vec::new(),
            vec![format!("a comparable row scope for the {who}")],
        );
    }
    if cf.len() == tf.len() && cf.iter().all(|f| tf.contains(*f)) {
        return (
            Check::new("row_scope", "matched", "same filters"),
            Vec::new(),
            Vec::new(),
        );
    }
    if cf.iter().all(|f| tf.contains(*f)) {
        let needed: BTreeSet<String> = tf
            .iter()
            .filter(|f| !cf.contains(f.as_str()))
            .flat_map(|f| meaning_columns(f))
            .map(|m| same.get(&m).cloned().unwrap_or(m))
            .collect();
        if needed.iter().all(|m| raw.contains_key(m)) {
            return (
                Check::new(
                    "row_scope",
                    "differs",
                    "the finer table's filters are a subset of the target's",
                ),
                vec![
                    "the target's extra filters are applied to the finer rows before combining"
                        .into(),
                ],
                Vec::new(),
            );
        }
        return (
            Check::new(
                "row_scope",
                "differs",
                "the target filters on a column the finer table does not provide",
            ),
            Vec::new(),
            vec!["the column the target filters on, at the finer grain".into()],
        );
    }
    (
        Check::new("row_scope", "differs", "the row scopes (filters or time windows) differ"),
        Vec::new(),
        vec!["confirmation that the finer table's row scope (filters or time window) matches the target's".into()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_split_with_balanced_parentheses() {
        let calls = split_calls("expr:agg:SUM(col:t.a * (col:t.b + 1)) / agg:COUNT(*)");
        assert_eq!(
            calls,
            vec![
                ("SUM".to_string(), "col:t.a * (col:t.b + 1)".to_string()),
                ("COUNT".to_string(), "*".to_string())
            ]
        );
    }

    #[test]
    fn truncation_is_a_total_mapping() {
        let m = truncation("expr:DATE_TRUNC(col:t.d, MONTH)", "col:t.d").unwrap();
        assert_eq!(m.changes_over_time, Some(false));
        assert!(truncation("expr:DATE_TRUNC(col:t.d, MONTH)", "col:t.e").is_none());
    }
}
