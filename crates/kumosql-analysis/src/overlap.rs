//! Find existing tables that already provide what a query (or model) computes.
//!
//! Copied SQL is found by text similarity. This module finds the same *meaning*: it compares the
//! [`TableProfile`] of the target (a proposed query, or an existing model) with the profile of
//! every other model, so renamed columns, re-cased names, views and chains of CTEs do not hide a
//! match. Names, formatting and shared source columns never produce a match on their own.
//!
//! Match kinds, from strongest to weakest:
//!
//! * `same_meaning` (`high`): every attribute of the target has the same meaning as an attribute
//!   of the candidate, the grain keys mean the same, and the row scope is identical and comparable.
//! * `contains` (`medium`): same attributes and grain, and the candidate's filters are a strict
//!   subset of the target's, so the target can filter it.
//! * `known_columns_match` (`low`): every column whose lineage is known has the same meaning (and
//!   the grain keys do), but some target columns could not be compared. It is never a full
//!   match: the match carries `coverage` and the names of the `unknown_columns`.
//! * `partial` (`low`): some attributes match at the same grain, or all do but the row scope
//!   differs or cannot be compared.
//! * `unknown`: the comparison could not be made (grain or lineage unknown on either side, or
//!   too few columns known). The reason is listed; it is never a match.
//!
//! A column with unknown lineage no longer hides the whole comparison. The known columns are
//! compared and each match reports `coverage` (`known_columns` of `total_columns` target
//! columns, and their `ratio`) plus the names of the columns that could not be compared. A
//! comparison needs at least one known column and a `ratio` of at least
//! [`OverlapOptions::min_coverage`] ([`DEFAULT_MIN_COVERAGE`]); below that the table is skipped
//! as `incomplete_lineage`.
//!
//! The result always states how many tables were compared and how many were skipped and why.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Pipeline;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rollups::{find_rollups_with_profiles, RollupOptions, RollupTarget};
use crate::table_profile::{
    meaning_columns, profile_pipeline, profile_query, DeclaredGrains, TableProfile,
};
use crate::table_roles::{infer_roles, RoleOptions, TableRole};

/// One comparison: `kind` is `lineage`, `grain` or `row_scope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub kind: String,
    /// `matched`, `differs` or `unknown`.
    pub outcome: String,
    pub detail: String,
}

impl Check {
    pub fn new(kind: &str, outcome: &str, detail: impl Into<String>) -> Self {
        Check {
            kind: kind.into(),
            outcome: outcome.into(),
            detail: detail.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"kind": self.kind, "outcome": self.outcome, "detail": self.detail})
    }
}

/// The default [`OverlapOptions::min_coverage`]: at least half of the target's columns must be
/// comparable.
pub const DEFAULT_MIN_COVERAGE: f64 = 0.5;

/// How much of the target a comparison could decide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    /// Columns whose lineage was known and could be compared.
    pub known_columns: usize,
    /// Columns of the target (or, for a roll-up, its non-key columns).
    pub total_columns: usize,
    /// `known_columns / total_columns`, rounded to four places.
    pub ratio: f64,
}

impl Eq for Coverage {}

impl Coverage {
    pub fn new(known_columns: usize, total_columns: usize) -> Self {
        let ratio = if total_columns == 0 {
            1.0
        } else {
            ((known_columns as f64 / total_columns as f64) * 10_000.0).round() / 10_000.0
        };
        Coverage {
            known_columns,
            total_columns,
            ratio,
        }
    }

    /// Every column could be compared.
    pub fn complete(&self) -> bool {
        self.known_columns >= self.total_columns
    }

    pub fn to_json(&self) -> Value {
        json!({
            "known_columns": self.known_columns,
            "total_columns": self.total_columns,
            "ratio": self.ratio,
        })
    }
}

/// `min_coverage` limited to `0..=1` (a NaN or infinite value falls back to the default).
pub(crate) fn clamp_coverage(min: Option<f64>, default: f64) -> f64 {
    match min {
        Some(v) if v.is_finite() => v.clamp(0.0, 1.0),
        _ => default,
    }
}

/// The candidate's inferred role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchRole {
    pub role: String,
    pub confidence: String,
}

impl MatchRole {
    pub fn to_json(&self) -> Value {
        json!({"role": self.role, "confidence": self.confidence})
    }
}

/// One candidate table and how well it matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    pub table: String,
    /// `same_meaning`, `contains`, `known_columns_match`, `partial` or `unknown`.
    pub kind: String,
    /// `high`, `medium` or `low`.
    pub confidence: String,
    /// Matched column pairs: `(target column, candidate column)`.
    pub attributes: Vec<(String, String)>,
    pub checks: Vec<Check>,
    pub role: Option<MatchRole>,
    pub reason: String,
    /// What part of the target could be compared; `None` when the table was not compared.
    pub coverage: Option<Coverage>,
    /// Target columns that could not be compared (names only), sorted.
    pub unknown_columns: Vec<String>,
}

impl Match {
    pub fn to_json(&self) -> Value {
        json!({
            "table": self.table,
            "kind": self.kind,
            "confidence": self.confidence,
            "attributes": self.attributes.iter().map(|(t, c)| json!({"target": t, "candidate": c})).collect::<Vec<_>>(),
            "checks": self.checks.iter().map(Check::to_json).collect::<Vec<_>>(),
            "role": self.role.as_ref().map(MatchRole::to_json),
            "reason": self.reason,
            "coverage": self.coverage.as_ref().map(Coverage::to_json),
            "unknown_columns": self.unknown_columns,
        })
    }
}

/// Matches plus the coverage that gives them meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlapResult {
    pub target: TableProfile,
    pub matches: Vec<Match>,
    /// Candidates that could be decided (matched or ruled out).
    pub compared: usize,
    /// Reason -> number of candidates that could not be decided.
    pub skipped: BTreeMap<String, usize>,
    pub candidates_in_scope: usize,
}

/// `compared N of M tables; K skipped: reason n, ...`, the coverage sentence of a comparison.
pub(crate) fn coverage_summary(compared: usize, skipped: &BTreeMap<String, usize>) -> String {
    let total: usize = skipped.values().sum();
    let reasons: Vec<String> = skipped.iter().map(|(r, n)| format!("{r} {n}")).collect();
    let mut text = format!(
        "compared {compared} of {} tables; {total} skipped",
        compared + total
    );
    if !reasons.is_empty() {
        text.push_str(&format!(": {}", reasons.join(", ")));
    }
    text
}

impl OverlapResult {
    pub fn summary(&self) -> String {
        let mut text = coverage_summary(self.compared, &self.skipped);
        let found = self.matches.iter().filter(|m| m.kind != "unknown").count();
        let known_only = self
            .matches
            .iter()
            .filter(|m| m.kind == "known_columns_match")
            .count();
        if found > 0 {
            text.push_str(&format!(
                ". {found} existing table{} match",
                if found == 1 { "" } else { "s" }
            ));
            if known_only > 0 {
                text.push_str(&format!(
                    " ({known_only} on the known columns only; some target columns could not be compared)"
                ));
            }
        } else {
            text.push_str(". No match among the compared tables");
        }
        text
    }

    pub fn to_json(&self) -> Value {
        json!({
            "summary": self.summary(),
            "target": self.target.to_json(),
            "matches": self.matches.iter().map(Match::to_json).collect::<Vec<_>>(),
            "compared": self.compared,
            "skipped": self.skipped,
            "candidates_in_scope": self.candidates_in_scope,
        })
    }
}

/// What to compare: a proposed query, or a model of the pipeline.
#[derive(Debug, Clone)]
pub enum OverlapTarget<'a> {
    Sql(&'a str),
    Model(&'a str),
}

/// Options of [`find_overlaps`].
#[derive(Debug, Clone, Default)]
pub struct OverlapOptions<'a> {
    /// Candidate keys inside the scope; the rest are skipped as `outside_scope`.
    pub scope: Option<&'a BTreeSet<String>>,
    /// Roles to attach (inferred when `None`).
    pub roles: Option<&'a BTreeMap<String, TableRole>>,
    pub declared_grain: Option<&'a DeclaredGrains>,
    /// The target's profile when the caller already has it.
    pub target_profile: Option<&'a TableProfile>,
    /// Smallest share (`0..=1`) of the target's columns that must be comparable; the default is
    /// [`DEFAULT_MIN_COVERAGE`]. At least one column must always be known.
    pub min_coverage: Option<f64>,
}

/// Errors of [`find_overlaps`] and [`find_rollups`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OverlapError {
    #[error("the model is not in the pipeline")]
    UnknownModel,
}

fn kind_order(kind: &str) -> u8 {
    match kind {
        "same_meaning" => 0,
        "contains" => 1,
        "known_columns_match" => 2,
        "partial" => 3,
        _ => 4,
    }
}

fn confidence_order(c: &str) -> u8 {
    match c {
        "high" => 0,
        "medium" => 1,
        _ => 2,
    }
}

/// Find existing tables among `(name, sql)` pairs that already provide what `target` computes.
pub fn find_overlaps_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    target: OverlapTarget<'_>,
    options: &OverlapOptions<'_>,
) -> Result<OverlapResult, OverlapError> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    find_overlaps(&pipeline, target, options)
}

/// Existing tables that already provide what the target computes. A model is never compared
/// with itself.
pub fn find_overlaps(
    pipeline: &Pipeline,
    target: OverlapTarget<'_>,
    options: &OverlapOptions<'_>,
) -> Result<OverlapResult, OverlapError> {
    let empty = DeclaredGrains::new();
    let declared = options.declared_grain.unwrap_or(&empty);
    let profiles = profile_pipeline(pipeline, declared);
    find_overlaps_with_profiles(pipeline, &profiles, target, options)
}

/// The target and the candidates of one overlap or roll-up comparison.
pub(crate) struct Scan<'p, 'r> {
    pub(crate) target: TableProfile,
    pub(crate) roles: Cow<'r, BTreeMap<String, TableRole>>,
    /// The models to compare: every one in scope but the target itself.
    pub(crate) keys: Vec<&'p String>,
    pub(crate) skipped: BTreeMap<String, usize>,
}

/// Read the target (`target_profile` stands for the profile of a SQL target the caller already
/// has), infer roles unless given and pick the candidates.
pub(crate) fn scan<'p, 'r>(
    pipeline: &'p Pipeline,
    profiles: &BTreeMap<String, TableProfile>,
    target: OverlapTarget<'_>,
    target_profile: Option<&TableProfile>,
    declared: Option<&DeclaredGrains>,
    roles: Option<&'r BTreeMap<String, TableRole>>,
    scope: Option<&BTreeSet<String>>,
) -> Result<Scan<'p, 'r>, OverlapError> {
    let (target_key, target) = match target {
        OverlapTarget::Sql(sql) => (
            None,
            target_profile.cloned().unwrap_or_else(|| {
                profile_query(pipeline, sql, declared.unwrap_or(&DeclaredGrains::new()))
            }),
        ),
        OverlapTarget::Model(model) => {
            let key = pipeline.resolve(model).unwrap_or_else(|| model.to_string());
            let profile = profiles
                .get(&key)
                .cloned()
                .ok_or(OverlapError::UnknownModel)?;
            (Some(key), profile)
        }
    };
    let roles = match roles {
        Some(r) => Cow::Borrowed(r),
        None => Cow::Owned(infer_roles(pipeline, &RoleOptions::default())),
    };
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut keys: Vec<&String> = Vec::new();
    for key in pipeline.models.keys() {
        if Some(key) == target_key.as_ref() {
            continue;
        }
        if scope.is_some_and(|keep| !keep.contains(key)) {
            *skipped.entry("outside_scope".into()).or_default() += 1;
            continue;
        }
        keys.push(key);
    }
    Ok(Scan {
        target,
        roles,
        keys,
        skipped,
    })
}

pub(crate) fn find_overlaps_with_profiles(
    pipeline: &Pipeline,
    profiles: &BTreeMap<String, TableProfile>,
    target: OverlapTarget<'_>,
    options: &OverlapOptions<'_>,
) -> Result<OverlapResult, OverlapError> {
    let Scan {
        target: target_profile,
        roles,
        keys: candidate_keys,
        mut skipped,
    } = scan(
        pipeline,
        profiles,
        target,
        options.target_profile,
        options.declared_grain,
        options.roles,
        options.scope,
    )?;
    let min_coverage = clamp_coverage(options.min_coverage, DEFAULT_MIN_COVERAGE);
    let prep = TargetPrep::new(&target_profile, min_coverage);
    let in_scope = candidate_keys.len();
    let per_candidate = kumosql_core::parallel::par_map_ordered(&candidate_keys, 16, |key| {
        let mut m = compare_prepared(&prep, &target_profile, &profiles[*key], key, min_coverage)?;
        if let Some(role) = roles.get(*key) {
            m.role = Some(MatchRole {
                role: role.role.clone(),
                confidence: role.confidence.clone(),
            });
        }
        Some(m)
    });
    let mut matches = Vec::new();
    let mut compared = 0;
    for found in per_candidate {
        let Some(m) = found else {
            compared += 1;
            continue;
        };
        if m.kind == "unknown" {
            let reason = m.reason.split(':').next().unwrap_or("").to_string();
            *skipped.entry(reason).or_default() += 1;
        } else {
            compared += 1;
        }
        matches.push(m);
    }
    matches.sort_by(|a, b| {
        kind_order(&a.kind)
            .cmp(&kind_order(&b.kind))
            .then(confidence_order(&a.confidence).cmp(&confidence_order(&b.confidence)))
            .then(a.table.cmp(&b.table))
    });
    Ok(OverlapResult {
        target: target_profile,
        matches,
        compared,
        skipped,
        candidates_in_scope: in_scope,
    })
}

enum TargetState {
    Invalid(&'static str, String),
    Ready {
        total: usize,
        target_unknown: BTreeSet<String>,
        target_known: usize,
        t_keys: BTreeSet<String>,
        target_meanings: std::collections::HashSet<String>,
        target_filters: BTreeSet<String>,
    },
}

struct TargetPrep {
    state: TargetState,
}

impl TargetPrep {
    fn new(target: &TableProfile, min_coverage: f64) -> Self {
        if !target.grain.known() {
            return TargetPrep {
                state: TargetState::Invalid(
                    "unknown",
                    "grain_unknown: the target's grain is unknown".to_string(),
                ),
            };
        }
        let total = target.attributes.len();
        let target_unknown: BTreeSet<String> = target
            .attributes
            .iter()
            .filter(|a| !a.is_known())
            .map(|a| a.column.clone())
            .collect();
        let target_known = total - target_unknown.len();
        if target_known == 0 {
            return TargetPrep {
                state: TargetState::Invalid(
                    "unknown",
                    "incomplete_lineage: the target's lineage is incomplete".to_string(),
                ),
            };
        }
        if Coverage::new(target_known, total).ratio < min_coverage {
            return TargetPrep {
                state: TargetState::Invalid(
                    "unknown",
                    format!(
                        "incomplete_lineage: only {target_known} of {total} target columns have known lineage (minimum {}%)",
                        (min_coverage * 100.0).round()
                    ),
                ),
            };
        }
        let Some(t_keys) = key_meanings(target) else {
            return TargetPrep {
                state: TargetState::Invalid(
                    "unknown",
                    "grain_unknown: a target grain column has unknown meaning".to_string(),
                ),
            };
        };
        let target_meanings: std::collections::HashSet<String> = target
            .attributes
            .iter()
            .filter_map(|a| a.meaning.clone())
            .collect();
        let target_filters: BTreeSet<String> = target.row_scope.filters.iter().cloned().collect();
        TargetPrep {
            state: TargetState::Ready {
                total,
                target_unknown,
                target_known,
                t_keys,
                target_meanings,
                target_filters,
            },
        }
    }
}

fn unknown(table: &str, reason: &str, pairs: Vec<(String, String)>, lineage: &str) -> Match {
    let grain_unknown = reason.starts_with("grain_unknown");
    Match {
        table: table.into(),
        kind: "unknown".into(),
        confidence: "low".into(),
        attributes: pairs,
        checks: vec![
            Check::new(
                "lineage",
                lineage,
                if lineage == "unknown" { reason } else { "" },
            ),
            Check::new("grain", "unknown", if grain_unknown { reason } else { "" }),
            Check::new("row_scope", "unknown", ""),
        ],
        role: None,
        reason: reason.into(),
        coverage: None,
        unknown_columns: Vec::new(),
    }
}

/// The meanings of the grain key columns; `None` when one is unknown.
pub(crate) fn key_meanings(profile: &TableProfile) -> Option<BTreeSet<String>> {
    profile
        .grain
        .keys
        .iter()
        .map(|k| {
            profile
                .attribute(k)
                .filter(|a| a.is_known())
                .and_then(|a| a.meaning.clone())
        })
        .collect()
}

fn compare_prepared(
    prep: &TargetPrep,
    target: &TableProfile,
    candidate: &TableProfile,
    key: &str,
    min_coverage: f64,
) -> Option<Match> {
    let TargetState::Ready {
        total,
        target_unknown,
        target_known,
        t_keys,
        target_meanings,
        target_filters,
    } = &prep.state
    else {
        let TargetState::Invalid(lineage, reason) = &prep.state else {
            unreachable!()
        };
        return Some(unknown(key, reason, Vec::new(), lineage));
    };
    let total = *total;
    let target_known = *target_known;
    let hidden =
        candidate.attributes.is_empty() || candidate.attributes.iter().any(|a| !a.is_known());
    let any_overlap = candidate.attributes.iter().any(|a| {
        a.is_known()
            && a.meaning
                .as_deref()
                .is_some_and(|m| target_meanings.contains(m))
    });
    if !any_overlap {
        if hidden {
            return Some(unknown(
                key,
                "incomplete_lineage: the table's lineage is incomplete",
                Vec::new(),
                "unknown",
            ));
        }
        return None;
    }
    let mut by_meaning: BTreeMap<&str, &str> = BTreeMap::new();
    let mut sorted: Vec<_> = candidate
        .attributes
        .iter()
        .filter(|a| a.is_known() && a.meaning.is_some())
        .collect();
    sorted.sort_by_key(|a| a.column.to_lowercase());
    for attr in sorted {
        if let Some(m) = attr.meaning.as_deref() {
            by_meaning.entry(m).or_insert(attr.column.as_str());
        }
    }
    let pairs: Vec<(String, String)> = target
        .attributes
        .iter()
        .filter_map(|a| {
            let m = a.meaning.as_deref()?;
            by_meaning
                .get(m)
                .map(|c| (a.column.clone(), (*c).to_string()))
        })
        .collect();
    let all_attrs = pairs.len() == target_known;
    // A target column the table's hidden columns could hold cannot be ruled in or out.
    let mut unknown_columns = target_unknown.clone();
    if hidden && !all_attrs {
        let matched: BTreeSet<&str> = pairs.iter().map(|(t, _)| t.as_str()).collect();
        unknown_columns.extend(
            target
                .attributes
                .iter()
                .filter(|a| a.is_known() && !matched.contains(a.column.as_str()))
                .map(|a| a.column.clone()),
        );
    }
    let coverage = Coverage::new(total - unknown_columns.len(), total);
    if coverage.ratio < min_coverage {
        return Some(unknown(
            key,
            &format!(
                "incomplete_lineage: the table's lineage is incomplete (only {} of {total} target columns could be compared; minimum {}%)",
                coverage.known_columns,
                (min_coverage * 100.0).round()
            ),
            pairs,
            "unknown",
        ));
    }
    let unknown_columns: Vec<String> = unknown_columns.into_iter().collect();
    let complete = unknown_columns.is_empty();
    if !candidate.grain.known() {
        return Some(unknown(
            key,
            "grain_unknown: the table's grain is unknown",
            pairs,
            "matched",
        ));
    }
    let Some(c_keys) = key_meanings(candidate) else {
        return Some(unknown(
            key,
            "grain_unknown: a grain column has unknown meaning",
            pairs,
            "matched",
        ));
    };
    if &c_keys != t_keys {
        return None;
    }
    let mut lineage_detail = format!(
        "{} of {total} attributes have the same meaning",
        pairs.len()
    );
    if !complete {
        lineage_detail.push_str(&format!(
            "; {} could not be compared: {}",
            unknown_columns.len(),
            unknown_columns.join(", ")
        ));
    }
    let lineage = Check::new("lineage", "matched", lineage_detail);
    let grain = Check::new("grain", "matched", "grain keys have the same meaning");
    let (scope, contained) = scope_check(target, candidate, target_filters, &by_meaning);
    let scope_matched = scope.outcome == "matched";
    let checks = vec![lineage, grain, scope];
    let make = |kind: &str, confidence: &str, reason: &str| Match {
        table: key.into(),
        kind: kind.into(),
        confidence: confidence.into(),
        attributes: pairs.clone(),
        checks: checks.clone(),
        role: None,
        reason: reason.into(),
        coverage: Some(coverage.clone()),
        unknown_columns: unknown_columns.clone(),
    };
    let partial_note = format!(
        "{} of {total} target columns could not be compared, so this is not a full match",
        unknown_columns.len()
    );
    Some(if all_attrs && !complete && (scope_matched || contained) {
        let basis = if scope_matched {
            "same attributes, grain and row scope"
        } else {
            "same attributes and grain; the table has a wider row scope that the target can filter"
        };
        make(
            "known_columns_match",
            "low",
            &format!("the known columns have {basis}; {partial_note}"),
        )
    } else if all_attrs && scope_matched {
        make(
            "same_meaning",
            "high",
            "same attributes, grain and row scope",
        )
    } else if all_attrs && contained {
        make(
            "contains",
            "medium",
            "same attributes and grain; the table has a wider row scope that the target can filter",
        )
    } else if all_attrs {
        make(
            "partial",
            "low",
            "same attributes and grain; row scope differs or cannot be compared",
        )
    } else {
        make("partial", "low", "only some attributes match")
    })
}

fn scope_check(
    target: &TableProfile,
    candidate: &TableProfile,
    tf: &BTreeSet<String>,
    by_meaning: &BTreeMap<&str, &str>,
) -> (Check, bool) {
    let (t, c) = (&target.row_scope, &candidate.row_scope);
    if !(t.comparable && c.comparable) {
        let who = if !t.comparable { "target" } else { "table" };
        return (
            Check::new(
                "row_scope",
                "unknown",
                format!("the {who}'s row scope cannot be compared"),
            ),
            false,
        );
    }
    if t.filters == c.filters {
        return (Check::new("row_scope", "matched", "same filters"), false);
    }
    let cf: BTreeSet<&str> = c.filters.iter().map(String::as_str).collect();
    if cf.len() < tf.len() && cf.iter().all(|f| tf.contains(*f)) {
        let needed: BTreeSet<String> = tf
            .iter()
            .filter(|f| !cf.contains(f.as_str()))
            .flat_map(|f| meaning_columns(f))
            .collect();
        if needed.iter().all(|m| by_meaning.contains_key(m.as_str())) {
            return (
                Check::new(
                    "row_scope",
                    "differs",
                    "the table's filters are a subset of the target's",
                ),
                true,
            );
        }
        return (
            Check::new(
                "row_scope",
                "differs",
                "the target filters on a column the table does not provide",
            ),
            false,
        );
    }
    (
        Check::new("row_scope", "differs", "the filters differ"),
        false,
    )
}

// ------------------------------------------------------------------- the report section

pub const MAX_ROLE_EVIDENCE: usize = 4;
pub const MAX_COMPARED_MODELS: usize = 40;
pub const MAX_UNKNOWN_LISTED: usize = 50;

/// A section for a comparison that could not be made.
pub fn unavailable_section(reason: &str) -> Value {
    json!({
        "status": "unavailable",
        "reason": reason,
        "summary": format!("The comparison could not be completed ({reason}); no tables were compared"),
        "compared": 0,
        "skipped": {},
        "candidates_in_scope": 0,
        "matches": [],
        "unknown": [],
        "rollups": [],
    })
}

/// Overlap and roll-up sections ("already done elsewhere") for the models of one pipeline.
pub struct OverlapChecker<'a> {
    pipeline: &'a Pipeline,
    scope: Option<&'a BTreeSet<String>>,
    name_of: Box<dyn Fn(&str) -> String + 'a>,
    roles: BTreeMap<String, TableRole>,
    profiles: BTreeMap<String, TableProfile>,
}

impl<'a> OverlapChecker<'a> {
    pub fn new(pipeline: &'a Pipeline, scope: Option<&'a BTreeSet<String>>) -> Self {
        OverlapChecker {
            pipeline,
            scope,
            name_of: Box::new(|k| k.to_string()),
            roles: infer_roles(pipeline, &RoleOptions::default()),
            profiles: profile_pipeline(pipeline, &DeclaredGrains::new()),
        }
    }

    /// Show tables by another name (default: their key).
    pub fn with_names(mut self, name_of: impl Fn(&str) -> String + 'a) -> Self {
        self.name_of = Box::new(name_of);
        self
    }

    /// The section for `model`; `changed` maps keys to `added` / `modified` for the change being
    /// reported (a match in that set is flagged `in_this_change`).
    pub fn section(&self, model: &str, changed: &BTreeMap<String, String>) -> Value {
        let options = OverlapOptions {
            scope: self.scope,
            roles: Some(&self.roles),
            ..OverlapOptions::default()
        };
        let found = match find_overlaps_with_profiles(
            self.pipeline,
            &self.profiles,
            OverlapTarget::Model(model),
            &options,
        ) {
            Ok(f) => f,
            Err(_) => return unavailable_section("compare_error: UnknownModel"),
        };
        let mut matches = Vec::new();
        let mut unknown = Vec::new();
        for m in &found.matches {
            let item = self.match_json(m, changed);
            if m.kind == "unknown" {
                unknown.push(item);
            } else {
                matches.push(item);
            }
        }
        for (rank, item) in matches.iter_mut().enumerate() {
            item["rank"] = json!(rank + 1);
        }
        let unknown_total = unknown.len();
        unknown.truncate(MAX_UNKNOWN_LISTED);
        let mut section = json!({
            "status": "ok",
            "summary": found.summary(),
            "compared": found.compared,
            "skipped": found.skipped,
            "candidates_in_scope": found.candidates_in_scope,
            "matches": matches,
            "unknown": unknown,
            "unknown_total": unknown_total,
            "rollups": [],
        });
        let rollup_options = RollupOptions {
            scope: self.scope,
            roles: Some(&self.roles),
            ..RollupOptions::default()
        };
        if let Ok(rolled) = find_rollups_with_profiles(
            self.pipeline,
            &self.profiles,
            RollupTarget::Model(model),
            &rollup_options,
        ) {
            section["rollups"] = Value::Array(
                rolled
                    .rollups
                    .iter()
                    .filter(|r| r.attribute.is_some())
                    .map(|r| {
                        let mut data = r.to_json();
                        data["role"] = self.role_json(&r.table, r.role.as_ref());
                        data["key"] = json!(r.table);
                        data["table"] = json!((self.name_of)(&r.table));
                        data
                    })
                    .collect(),
            );
            section["rollups_summary"] = json!(rolled.summary());
        }
        section
    }

    /// Matches of `sql` among `retired` tables of this (base) pipeline.
    pub fn retired_matches(&self, sql: &str, retired: &BTreeSet<String>) -> Vec<Value> {
        let options = OverlapOptions {
            scope: self.scope,
            roles: Some(&self.roles),
            ..OverlapOptions::default()
        };
        let Ok(found) = find_overlaps_with_profiles(
            self.pipeline,
            &self.profiles,
            OverlapTarget::Sql(sql),
            &options,
        ) else {
            return Vec::new();
        };
        found
            .matches
            .iter()
            .filter(|m| retired.contains(&m.table) && m.kind != "unknown")
            .map(|m| {
                let mut item = self.match_json(m, &BTreeMap::new());
                item["retiring"] = json!(true);
                item
            })
            .collect()
    }

    fn role_json(&self, key: &str, role: Option<&MatchRole>) -> Value {
        let Some(role) = role else { return Value::Null };
        let info = self.roles.get(key);
        let evidence: Vec<Value> = info
            .map(|i| {
                i.signals
                    .iter()
                    .filter(|s| s.available)
                    .take(MAX_ROLE_EVIDENCE)
                    .map(|s| json!({"kind": s.kind, "points_to": s.points_to, "strength": s.strength, "detail": s.detail}))
                    .collect()
            })
            .unwrap_or_default();
        let mut v = role.to_json();
        v["reason"] = json!(info.map(|i| i.reason.clone()).unwrap_or_default());
        v["evidence"] = Value::Array(evidence);
        v
    }

    fn match_json(&self, m: &Match, changed: &BTreeMap<String, String>) -> Value {
        let mut data = m.to_json();
        data["role"] = self.role_json(&m.table, m.role.as_ref());
        data["key"] = json!(m.table);
        data["table"] = json!((self.name_of)(&m.table));
        data["in_this_change"] = json!(changed.contains_key(&m.table));
        data["retiring"] = json!(false);
        data
    }
}

/// Add matches found in the base snapshot for tables the change retires.
pub fn mark_retiring(mut section: Value, extra: Vec<Value>, removed_note: &str) -> Value {
    if section["status"] != "ok" || extra.is_empty() {
        return section;
    }
    let count = extra.len();
    let mut matches: Vec<Value> = section["matches"].as_array().cloned().unwrap_or_default();
    matches.extend(extra);
    matches.sort_by(|a, b| {
        kind_order(a["kind"].as_str().unwrap_or(""))
            .cmp(&kind_order(b["kind"].as_str().unwrap_or("")))
            .then(
                confidence_order(a["confidence"].as_str().unwrap_or(""))
                    .cmp(&confidence_order(b["confidence"].as_str().unwrap_or(""))),
            )
            .then(
                a["table"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["table"].as_str().unwrap_or("")),
            )
    });
    for (rank, item) in matches.iter_mut().enumerate() {
        item["rank"] = json!(rank + 1);
    }
    section["matches"] = Value::Array(matches);
    let summary = section["summary"].as_str().unwrap_or("").to_string();
    section["summary"] = json!(format!(
        "{summary}. {count} more {} {removed_note}",
        if count == 1 {
            "match is"
        } else {
            "matches are"
        }
    ));
    section
}
