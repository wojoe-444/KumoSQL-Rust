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
//! * `partial` (`low`): some attributes match at the same grain, or all do but the row scope
//!   differs or cannot be compared.
//! * `unknown`: the comparison could not be made (grain or lineage unknown on either side). The
//!   reason is listed; it is never a match.
//!
//! The result always states how many tables were compared and how many were skipped and why.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Pipeline;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rollups::{find_rollups, RollupOptions, RollupTarget};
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
    /// `same_meaning`, `contains`, `partial` or `unknown`.
    pub kind: String,
    /// `high`, `medium` or `low`.
    pub confidence: String,
    /// Matched column pairs: `(target column, candidate column)`.
    pub attributes: Vec<(String, String)>,
    pub checks: Vec<Check>,
    pub role: Option<MatchRole>,
    pub reason: String,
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
        if found > 0 {
            text.push_str(&format!(
                ". {found} existing table{} match",
                if found == 1 { "" } else { "s" }
            ));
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
        "partial" => 2,
        _ => 3,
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
    let (target_key, target_profile) = match target {
        OverlapTarget::Sql(sql) => (
            None,
            options
                .target_profile
                .cloned()
                .unwrap_or_else(|| profile_query(pipeline, sql, declared)),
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
    let inferred;
    let roles = match options.roles {
        Some(r) => r,
        None => {
            inferred = infer_roles(pipeline, &RoleOptions::default());
            &inferred
        }
    };
    let mut matches = Vec::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut compared = 0;
    let mut in_scope = 0;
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
        let Some(mut m) = compare(&target_profile, &profiles[key], key) else {
            compared += 1;
            continue;
        };
        if let Some(role) = roles.get(key) {
            m.role = Some(MatchRole {
                role: role.role.clone(),
                confidence: role.confidence.clone(),
            });
        }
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

fn compare(target: &TableProfile, candidate: &TableProfile, key: &str) -> Option<Match> {
    if !target.grain.known() {
        return Some(unknown(
            key,
            "grain_unknown: the target's grain is unknown",
            Vec::new(),
            "unknown",
        ));
    }
    if target.attributes.is_empty() || target.attributes.iter().any(|a| !a.is_known()) {
        return Some(unknown(
            key,
            "incomplete_lineage: the target's lineage is incomplete",
            Vec::new(),
            "unknown",
        ));
    }
    let Some(t_keys) = key_meanings(target) else {
        return Some(unknown(
            key,
            "grain_unknown: a target grain column has unknown meaning",
            Vec::new(),
            "unknown",
        ));
    };
    let mut by_meaning: BTreeMap<String, String> = BTreeMap::new();
    let mut sorted: Vec<_> = candidate.attributes.iter().collect();
    sorted.sort_by_key(|a| a.column.to_lowercase());
    for attr in sorted {
        if let (true, Some(m)) = (attr.is_known(), &attr.meaning) {
            by_meaning
                .entry(m.clone())
                .or_insert_with(|| attr.column.clone());
        }
    }
    let pairs: Vec<(String, String)> = target
        .attributes
        .iter()
        .filter_map(|a| {
            let m = a.meaning.as_ref()?;
            by_meaning.get(m).map(|c| (a.column.clone(), c.clone()))
        })
        .collect();
    let hidden =
        candidate.attributes.is_empty() || candidate.attributes.iter().any(|a| !a.is_known());
    let all_attrs = pairs.len() == target.attributes.len();
    if pairs.is_empty() {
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
    if hidden && !all_attrs {
        return Some(unknown(
            key,
            "incomplete_lineage: the table's lineage is incomplete",
            pairs,
            "unknown",
        ));
    }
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
    if c_keys != t_keys {
        return None;
    }
    let lineage = Check::new(
        "lineage",
        "matched",
        format!(
            "{} of {} attributes have the same meaning",
            pairs.len(),
            target.attributes.len()
        ),
    );
    let grain = Check::new("grain", "matched", "grain keys have the same meaning");
    let (scope, contained) = scope_check(target, candidate, &by_meaning);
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
    };
    Some(if all_attrs && scope_matched {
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
    by_meaning: &BTreeMap<String, String>,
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
    let tf: BTreeSet<&String> = t.filters.iter().collect();
    let cf: BTreeSet<&String> = c.filters.iter().collect();
    if cf.is_subset(&tf) && cf != tf {
        let needed: BTreeSet<String> = tf
            .difference(&cf)
            .flat_map(|f| meaning_columns(f))
            .collect();
        if needed.iter().all(|m| by_meaning.contains_key(m)) {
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
}

impl<'a> OverlapChecker<'a> {
    pub fn new(pipeline: &'a Pipeline, scope: Option<&'a BTreeSet<String>>) -> Self {
        OverlapChecker {
            pipeline,
            scope,
            name_of: Box::new(|k| k.to_string()),
            roles: infer_roles(pipeline, &RoleOptions::default()),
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
        let found = match find_overlaps(self.pipeline, OverlapTarget::Model(model), &options) {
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
        if let Ok(rolled) = find_rollups(self.pipeline, RollupTarget::Model(model), &rollup_options)
        {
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
        let Ok(found) = find_overlaps(self.pipeline, OverlapTarget::Sql(sql), &options) else {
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
