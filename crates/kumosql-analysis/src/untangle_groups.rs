//! Score axes and groups for [`crate::untangle`].
//!
//! * **Axes.** The score is reported along six axes: `complexity`, `duplication`, `depth`
//!   (report-on-report chains and excess DAG depth), `wrappers` (reshape-only models),
//!   `filter_drift` (diamond re-joins whose branches filter differently) and `orphans` (unused
//!   models, with usage data). Each axis has a total and a per-model share. A finding's penalty
//!   is split equally over the models it names.
//! * **Groups.** Models are grouped by tag, tag group (from `tag_groups` in the config), top-level
//!   folder or schema. A model with several tags is counted in each of them, and once in the
//!   totals. Every finding lists the groups of its models.
//! * **Deltas.** [`diff_groups`] compares the groups of two reports, largest change first.

use kumosql_core::num::round_finite;
use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Model;
use serde::{Deserialize, Serialize};

use crate::untangle::{ModelUntangleScore, UntangleFinding};

/// The score axes, in report order.
pub const AXES: [&str; 6] = [
    "complexity",
    "duplication",
    "depth",
    "wrappers",
    "filter_drift",
    "orphans",
];

/// The group of a model that has none (no tag, no folder, no schema).
pub const NO_GROUP: &str = "(none)";

/// The group of a model whose file sits directly in the project's definitions folder.
pub const ROOT_FOLDER: &str = "(root)";

/// The axis a finding kind belongs to.
pub fn axis_of_kind(kind: &str) -> &'static str {
    match kind {
        "exact_duplicate"
        | "near_duplicate"
        | "repeated_expression"
        | "repeated_case_ladder"
        | "shared_join_shape" => "duplication",
        "report_chain" | "excess_depth" => "depth",
        "wrapper_model" => "wrappers",
        "diamond_drift" => "filter_drift",
        "orphan_model" => "orphans",
        _ => "duplication",
    }
}

/// One way of grouping models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GroupBy {
    /// One group per tag.
    #[serde(rename = "tag")]
    Tag,
    /// One group per entry of `tag_groups`.
    #[serde(rename = "tag-group")]
    TagGroup,
    /// One group per top-level folder below `definitions`.
    #[serde(rename = "folder")]
    Folder,
    /// One group per target schema.
    #[serde(rename = "schema")]
    Schema,
}

impl GroupBy {
    /// The name used on the command line and in the output.
    pub fn as_str(self) -> &'static str {
        match self {
            GroupBy::Tag => "tag",
            GroupBy::TagGroup => "tag-group",
            GroupBy::Folder => "folder",
            GroupBy::Schema => "schema",
        }
    }
}

impl std::str::FromStr for GroupBy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tag" => Ok(GroupBy::Tag),
            "tag-group" | "tag_group" => Ok(GroupBy::TagGroup),
            "folder" => Ok(GroupBy::Folder),
            "schema" => Ok(GroupBy::Schema),
            _ => Err(format!(
                "unknown grouping '{}': use tag, tag-group, folder or schema",
                s.trim()
            )),
        }
    }
}

/// One model's share of an axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisModel {
    pub model: String,
    /// The model's unweighted score on this axis.
    pub score: f64,
    /// `score` divided by the axis total (0 when the total is 0).
    pub share: f64,
}

/// One score axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisReport {
    pub axis: String,
    /// The multiplier from `score_weights` (1 when not set).
    pub weight: f64,
    /// The unweighted total of the axis.
    pub total: f64,
    /// `total` times `weight`: what the axis adds to `total_score`.
    pub weighted_total: f64,
    /// Models with a non-zero score on this axis, largest first.
    pub models: Vec<AxisModel>,
}

/// One group of models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupEntry {
    pub group: String,
    /// Scored models in the group.
    pub models: usize,
    /// The group's score: the weighted axis scores of its models, added.
    pub score: f64,
    /// `score` divided by the report's `total_score`. A model in several groups counts in each,
    /// so shares of a grouping can add up to more than 1.
    pub share: f64,
    /// Findings that name at least one model of the group.
    pub findings: usize,
    /// The weighted score per axis.
    pub axes: BTreeMap<String, f64>,
}

/// The groups of one grouping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupingReport {
    /// `tag`, `tag-group`, `folder` or `schema`.
    pub by: String,
    /// Distinct scored models: each counts once here however many groups it is in.
    pub total_models: usize,
    /// The report's `total_score`.
    pub total_score: f64,
    /// Largest score first, then by name.
    pub groups: Vec<GroupEntry>,
}

/// The change of one group between two reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupDelta {
    pub by: String,
    pub group: String,
    pub before_score: f64,
    pub after_score: f64,
    /// `after_score - before_score`.
    pub delta: f64,
    pub before_models: usize,
    pub after_models: usize,
    /// The change per axis (only axes that changed).
    pub axes: BTreeMap<String, f64>,
}

/// Each model's unweighted score per axis. A finding's penalty is split equally over its models.
pub fn model_axis_scores(
    models: &[ModelUntangleScore],
    findings: &[UntangleFinding],
) -> BTreeMap<&'static str, BTreeMap<String, f64>> {
    let mut out: BTreeMap<&'static str, BTreeMap<String, f64>> =
        AXES.iter().map(|a| (*a, BTreeMap::new())).collect();
    for m in models {
        if m.complexity_score != 0.0 {
            out.get_mut("complexity")
                .expect("axis exists")
                .insert(m.model.clone(), m.complexity_score);
        }
    }
    for f in findings {
        if f.models.is_empty() {
            continue;
        }
        let share = f.penalty / f.models.len() as f64;
        let axis = out
            .get_mut(axis_of_kind(&f.kind))
            .expect("every kind maps to an axis");
        for model in &f.models {
            *axis.entry(model.clone()).or_insert(0.0) += share;
        }
    }
    out
}

/// The weight of `axis` (1 when not configured).
pub fn axis_weight(weights: &BTreeMap<String, f64>, axis: &str) -> f64 {
    weights.get(axis).copied().unwrap_or(1.0)
}

/// The axis reports. `totals` is the unweighted total of each axis.
pub fn axis_reports(
    per_model: &BTreeMap<&'static str, BTreeMap<String, f64>>,
    totals: &BTreeMap<&'static str, f64>,
    weights: &BTreeMap<String, f64>,
) -> Vec<AxisReport> {
    AXES.iter()
        .map(|axis| {
            let total = round_finite(totals.get(axis).copied().unwrap_or(0.0), 4);
            let weight = axis_weight(weights, axis);
            let mut models: Vec<AxisModel> = per_model[axis]
                .iter()
                .filter(|(_, s)| **s > 0.0)
                .map(|(m, s)| AxisModel {
                    model: m.clone(),
                    score: round_finite(*s, 4),
                    share: if total > 0.0 {
                        round_finite(*s / total, 4)
                    } else {
                        0.0
                    },
                })
                .collect();
            models.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.model.cmp(&b.model))
            });
            AxisReport {
                axis: (*axis).to_string(),
                weight: round_finite(weight, 4),
                total,
                weighted_total: round_finite(total * weight, 4),
                models,
            }
        })
        .collect()
}

/// The top-level folder of a model file below `definitions` (`definitions/staging/a.sqlx` is
/// `staging`; a file directly in `definitions` is `(root)`).
pub fn folder_of(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let mut parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.first() == Some(&"definitions") {
        parts.remove(0);
    }
    if parts.len() <= 1 {
        ROOT_FOLDER.to_string()
    } else {
        parts[0].to_string()
    }
}

/// The groups of one model under `by`, sorted and distinct; `(none)` when it has no group.
pub fn groups_of(
    model: &Model,
    by: GroupBy,
    tag_groups: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    match by {
        GroupBy::Tag => {
            for t in &model.tags {
                let t = t.trim();
                if !t.is_empty() {
                    out.insert(t.to_string());
                }
            }
        }
        GroupBy::TagGroup => {
            let tags: BTreeSet<String> = model
                .tags
                .iter()
                .map(|t| t.trim().to_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            for (name, members) in tag_groups {
                if members
                    .iter()
                    .any(|m| tags.contains(&m.trim().to_lowercase()))
                {
                    out.insert(name.clone());
                }
            }
        }
        GroupBy::Folder => {
            if let Some(path) = &model.path {
                out.insert(folder_of(path));
            }
        }
        GroupBy::Schema => {
            if !model.target.schema.is_empty() {
                out.insert(model.target.schema.clone());
            }
        }
    }
    if out.is_empty() {
        out.insert(NO_GROUP.to_string());
    }
    out.into_iter().collect()
}

/// Build the groupings and attribute every finding to its groups.
///
/// `membership[i]` holds, for grouping `i`, each scored model's groups.
pub fn build_groupings(
    by: &[GroupBy],
    membership: &[BTreeMap<String, Vec<String>>],
    per_model: &BTreeMap<&'static str, BTreeMap<String, f64>>,
    weights: &BTreeMap<String, f64>,
    total_score: f64,
    findings: &mut [UntangleFinding],
) -> Vec<GroupingReport> {
    let mut out = Vec::new();
    for (by, members) in by.iter().zip(membership) {
        let mut entries: BTreeMap<String, GroupEntry> = BTreeMap::new();
        for (model, groups) in members {
            for g in groups {
                let entry = entries.entry(g.clone()).or_insert_with(|| GroupEntry {
                    group: g.clone(),
                    models: 0,
                    score: 0.0,
                    share: 0.0,
                    findings: 0,
                    axes: AXES.iter().map(|a| ((*a).to_string(), 0.0)).collect(),
                });
                entry.models += 1;
                for axis in AXES {
                    if let Some(v) = per_model[axis].get(model) {
                        *entry.axes.get_mut(axis).expect("axis exists") +=
                            v * axis_weight(weights, axis);
                    }
                }
            }
        }
        for f in findings.iter_mut() {
            let mut touched: BTreeSet<String> = BTreeSet::new();
            for m in &f.models {
                if let Some(groups) = members.get(m) {
                    touched.extend(groups.iter().cloned());
                }
            }
            for g in &touched {
                if let Some(e) = entries.get_mut(g) {
                    e.findings += 1;
                }
            }
            if !touched.is_empty() {
                f.groups
                    .insert(by.as_str().to_string(), touched.into_iter().collect());
            }
        }
        let mut groups: Vec<GroupEntry> = entries
            .into_values()
            .map(|mut e| {
                for v in e.axes.values_mut() {
                    *v = round_finite(*v, 4);
                }
                e.score = round_finite(e.axes.values().sum(), 4);
                e.share = if total_score > 0.0 {
                    round_finite(e.score / total_score, 4)
                } else {
                    0.0
                };
                e
            })
            .collect();
        groups.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.group.cmp(&b.group))
        });
        out.push(GroupingReport {
            by: by.as_str().to_string(),
            total_models: members.len(),
            total_score: round_finite(total_score, 4),
            groups,
        });
    }
    out
}

/// Per-group deltas between two reports' groupings (`after - before`), largest absolute change
/// first. A group on one side only is compared with an empty group. Unchanged groups are left out.
pub fn diff_groups(before: &[GroupingReport], after: &[GroupingReport]) -> Vec<GroupDelta> {
    let mut out = Vec::new();
    let by_names: BTreeSet<&str> = before.iter().chain(after).map(|g| g.by.as_str()).collect();
    for by in by_names {
        let b: BTreeMap<&str, &GroupEntry> = before
            .iter()
            .filter(|g| g.by == by)
            .flat_map(|g| g.groups.iter())
            .map(|e| (e.group.as_str(), e))
            .collect();
        let a: BTreeMap<&str, &GroupEntry> = after
            .iter()
            .filter(|g| g.by == by)
            .flat_map(|g| g.groups.iter())
            .map(|e| (e.group.as_str(), e))
            .collect();
        let names: BTreeSet<&str> = b.keys().chain(a.keys()).copied().collect();
        for name in names {
            let be = b.get(name);
            let ae = a.get(name);
            let before_score = be.map_or(0.0, |e| e.score);
            let after_score = ae.map_or(0.0, |e| e.score);
            let delta = round_finite(after_score - before_score, 4);
            let mut axes = BTreeMap::new();
            for axis in AXES {
                let x = ae.and_then(|e| e.axes.get(axis)).copied().unwrap_or(0.0);
                let y = be.and_then(|e| e.axes.get(axis)).copied().unwrap_or(0.0);
                let d = round_finite(x - y, 4);
                if d != 0.0 {
                    axes.insert(axis.to_string(), d);
                }
            }
            let before_models = be.map_or(0, |e| e.models);
            let after_models = ae.map_or(0, |e| e.models);
            if delta == 0.0 && axes.is_empty() && before_models == after_models {
                continue;
            }
            out.push(GroupDelta {
                by: by.to_string(),
                group: name.to_string(),
                before_score,
                after_score,
                delta,
                before_models,
                after_models,
                axes,
            });
        }
    }
    out.sort_by(|x, y| {
        y.delta
            .abs()
            .total_cmp(&x.delta.abs())
            .then_with(|| x.by.cmp(&y.by))
            .then_with(|| x.group.cmp(&y.group))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_is_first_folder_below_definitions() {
        assert_eq!(folder_of("definitions/staging/a.sqlx"), "staging");
        assert_eq!(folder_of("definitions/a.sqlx"), ROOT_FOLDER);
        assert_eq!(folder_of("definitions\\marts\\x\\a.sqlx"), "marts");
        assert_eq!(folder_of("includes/a.sqlx"), "includes");
        assert_eq!(folder_of("a.sqlx"), ROOT_FOLDER);
    }

    #[test]
    fn group_by_parses_and_rejects() {
        assert_eq!("tag".parse::<GroupBy>(), Ok(GroupBy::Tag));
        assert_eq!("tag-group".parse::<GroupBy>(), Ok(GroupBy::TagGroup));
        assert_eq!("Folder".parse::<GroupBy>(), Ok(GroupBy::Folder));
        assert!("pipeline".parse::<GroupBy>().is_err());
    }

    #[test]
    fn every_kind_has_an_axis() {
        for kind in crate::untangle::FINDING_KINDS {
            assert!(AXES.contains(&axis_of_kind(kind)), "{kind}");
        }
    }
}
