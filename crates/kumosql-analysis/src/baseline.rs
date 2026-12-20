//! A stored quality baseline for `untangle`, and the gates that compare a run with it.
//!
//! A [`Baseline`] is built from an untangle report that still holds every finding: the weighted
//! score of each axis, the score of each group of each `--group-by` grouping, and the fingerprint
//! of each finding. The file is plain JSON, sorted, with no timestamp and no path, so writing it
//! twice for the same project gives the same bytes and a diff of it reads as a diff of quality.
//!
//! # The finding fingerprint
//!
//! A finding's fingerprint (`UntangleFinding::fingerprint`, see
//! [`crate::untangle::finding_fingerprint`]) is 16 hex characters of a SHA-256 digest over
//!
//! 1. the finding kind (`exact_duplicate`, `orphan_model`, ...),
//! 2. a normalized content key: the lower-cased, whitespace-collapsed, literal-stripped SQL the
//!    finding is about (empty when the kind and the models say it all, as for a wrapper model),
//! 3. the model keys of the finding, sorted.
//!
//! It contains no line number, no file position and no rank, so reformatting a model, moving code
//! inside a file or editing an unrelated model leaves it alone. Renaming a model, or changing the
//! duplicated logic itself, gives a new fingerprint: that is a new finding.
//!
//! # Gates
//!
//! [`evaluate`] checks a current baseline against a stored one. Each gate yields a
//! [`GateResult`] that says whether it passed, what was measured against which threshold, and
//! which axes, groups or findings are to blame.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::untangle::UntangleReport;
use crate::untangle_groups::AXES;

/// The id of the baseline file.
pub const BASELINE_SCHEMA: &str = "kumosql/baseline/v1";

/// The file name `baseline write` uses inside the project folder without `--out`.
pub const DEFAULT_FILE_NAME: &str = "kumosql-baseline.json";

/// Scores are compared at this resolution (and stored rounded to it).
const EPSILON: f64 = 1e-4;

/// The gate names, as printed in `gates` and on stderr.
pub const GATE_REGRESSION: &str = "fail-on-regression";
pub const GATE_MAX_SCORE_DELTA: &str = "max-score-delta";
pub const GATE_NEW_FINDINGS: &str = "new-findings";

fn round4(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    let v = (x * 10_000.0).round() / 10_000.0;
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

/// One group of one grouping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaselineGroup {
    /// The grouping: `tag`, `tag-group`, `folder` or `schema`.
    pub by: String,
    pub group: String,
    /// The group's weighted score.
    pub score: f64,
    /// The weighted score per axis (every axis is listed).
    pub axes: BTreeMap<String, f64>,
}

/// One finding as the baseline keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFinding {
    pub fingerprint: String,
    pub kind: String,
    pub axis: String,
    /// Model keys, sorted.
    pub models: Vec<String>,
}

/// The stored baseline (`kumosql/baseline/v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub schema: String,
    /// The report's `total_score`.
    pub total_score: f64,
    /// The weighted total of each axis (every axis is listed).
    pub axes: BTreeMap<String, f64>,
    /// The groupings the groups were built with.
    pub group_by: Vec<String>,
    /// Sorted by grouping, then group.
    pub groups: Vec<BaselineGroup>,
    /// Sorted by fingerprint, one entry per fingerprint.
    pub findings: Vec<BaselineFinding>,
}

impl Baseline {
    /// The baseline of a report. `report.findings` must hold every finding (before any filter,
    /// suppression or `--top` cut).
    pub fn from_report(report: &UntangleReport) -> Self {
        let mut axes: BTreeMap<String, f64> = AXES.iter().map(|a| (a.to_string(), 0.0)).collect();
        for axis in &report.axes {
            axes.insert(axis.axis.clone(), round4(axis.weighted_total));
        }
        let mut group_by: Vec<String> = report.groups.iter().map(|g| g.by.clone()).collect();
        group_by.sort();
        group_by.dedup();
        let mut groups: Vec<BaselineGroup> = Vec::new();
        for grouping in &report.groups {
            for entry in &grouping.groups {
                let mut per_axis: BTreeMap<String, f64> =
                    AXES.iter().map(|a| (a.to_string(), 0.0)).collect();
                for (axis, value) in &entry.axes {
                    per_axis.insert(axis.clone(), round4(*value));
                }
                groups.push(BaselineGroup {
                    by: grouping.by.clone(),
                    group: entry.group.clone(),
                    score: round4(entry.score),
                    axes: per_axis,
                });
            }
        }
        groups.sort_by(|a, b| (&a.by, &a.group).cmp(&(&b.by, &b.group)));
        let mut by_fingerprint: BTreeMap<String, BaselineFinding> = BTreeMap::new();
        for f in &report.findings {
            let mut models = f.models.clone();
            models.sort();
            by_fingerprint
                .entry(f.fingerprint.clone())
                .or_insert_with(|| BaselineFinding {
                    fingerprint: f.fingerprint.clone(),
                    kind: f.kind.clone(),
                    axis: f.axis.clone(),
                    models,
                });
        }
        Baseline {
            schema: BASELINE_SCHEMA.to_string(),
            total_score: round4(report.total_score),
            axes,
            group_by,
            groups,
            findings: by_fingerprint.into_values().collect(),
        }
    }

    /// The file's text: pretty JSON ending in a newline.
    pub fn to_text(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).unwrap_or_default();
        text.push('\n');
        text
    }

    /// Read a baseline file's text. The error says what is wrong and never quotes the text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|_| "it is not valid JSON".to_string())?;
        if value["schema"] != BASELINE_SCHEMA {
            return Err(format!("it is not a {BASELINE_SCHEMA} document"));
        }
        let baseline: Baseline = serde_json::from_value(value)
            .map_err(|_| format!("it does not have the shape of {BASELINE_SCHEMA}"))?;
        if !baseline.total_score.is_finite()
            || baseline.axes.values().any(|v| !v.is_finite())
            || baseline
                .groups
                .iter()
                .any(|g| !g.score.is_finite() || g.axes.values().any(|v| !v.is_finite()))
        {
            return Err("a score in it is not a finite number".into());
        }
        Ok(baseline)
    }

    fn group(&self, by: &str, group: &str) -> Option<&BaselineGroup> {
        self.groups.iter().find(|g| g.by == by && g.group == group)
    }
}

/// Which gates to check.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GateOptions {
    /// `--fail-on-regression`: an axis or group scoring worse than the baseline by more than
    /// `tolerance`.
    pub regression: bool,
    /// `--tolerance`: score points an axis or group may rise before the gate trips (default 0).
    pub tolerance: f64,
    /// `--max-score-delta N`: the total score may rise by at most N.
    pub max_score_delta: Option<f64>,
    /// `--fail-on new-findings[:kind]`: `Some` holds the kinds the gate is limited to; an empty
    /// list is every kind.
    pub new_findings: Option<Vec<String>>,
}

impl GateOptions {
    /// True when no gate is asked for.
    pub fn is_empty(&self) -> bool {
        !self.regression && self.max_score_delta.is_none() && self.new_findings.is_none()
    }
}

/// One thing a gate blames: an axis, a group or a finding.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Offender {
    /// `axis:duplication`, `total_score`, `group:folder/staging` or `finding:<fingerprint>`.
    pub subject: String,
    pub baseline: Option<f64>,
    pub current: Option<f64>,
    /// `current - baseline` for a score.
    pub delta: Option<f64>,
    /// For a finding: its kind and models.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The verdict of one gate.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GateResult {
    pub gate: String,
    pub passed: bool,
    /// What was measured: the largest rise of a score, the rise of the total score, or the
    /// number of new findings.
    pub measured: f64,
    /// What it was held to: the tolerance, N, or 0.
    pub threshold: f64,
    /// What tripped the gate (empty when it passed).
    pub offenders: Vec<Offender>,
    /// One line: which gate, what by how much.
    pub message: String,
}

fn score_line(name: &str, baseline: f64, current: f64) -> String {
    format!(
        "{name} rose by {:.4} (baseline {baseline:.4}, now {current:.4})",
        round4(current - baseline)
    )
}

fn more(list: &[String], limit: usize) -> String {
    if list.len() <= limit {
        list.join("; ")
    } else {
        format!(
            "{}; and {} more",
            list[..limit].join("; "),
            list.len() - limit
        )
    }
}

/// Check `current` against `baseline`. Results come in a fixed order: regression, max score
/// delta, new findings.
pub fn evaluate(baseline: &Baseline, current: &Baseline, options: &GateOptions) -> Vec<GateResult> {
    let mut results = Vec::new();
    if options.regression {
        let tolerance = options.tolerance;
        let mut offenders: Vec<Offender> = Vec::new();
        let mut worst = 0.0f64;
        let mut check = |subject: String, was: f64, now: f64| {
            let delta = round4(now - was);
            if delta > worst {
                worst = delta;
            }
            if delta > tolerance + EPSILON / 2.0 {
                offenders.push(Offender {
                    subject,
                    baseline: Some(was),
                    current: Some(now),
                    delta: Some(delta),
                    detail: None,
                });
            }
        };
        for axis in AXES {
            let was = baseline.axes.get(axis).copied().unwrap_or(0.0);
            let now = current.axes.get(axis).copied().unwrap_or(0.0);
            check(format!("axis:{axis}"), was, now);
        }
        // A group the baseline does not know has nothing to be compared with: the axes above
        // already count its models.
        for group in &current.groups {
            if let Some(was) = baseline.group(&group.by, &group.group) {
                check(
                    format!("group:{}/{}", group.by, group.group),
                    was.score,
                    group.score,
                );
            }
        }
        let passed = offenders.is_empty();
        let lines: Vec<String> = offenders
            .iter()
            .map(|o| {
                score_line(
                    o.subject.replacen(':', " ", 1).as_str(),
                    o.baseline.unwrap_or(0.0),
                    o.current.unwrap_or(0.0),
                )
            })
            .collect();
        results.push(GateResult {
            gate: GATE_REGRESSION.to_string(),
            passed,
            measured: round4(worst),
            threshold: round4(tolerance),
            message: if passed {
                format!("no axis or group rose by more than {tolerance} over the baseline")
            } else {
                format!("{} (tolerance {tolerance})", more(&lines, 5))
            },
            offenders,
        });
    }
    if let Some(limit) = options.max_score_delta {
        let delta = round4(current.total_score - baseline.total_score);
        let passed = delta <= limit + EPSILON / 2.0;
        results.push(GateResult {
            gate: GATE_MAX_SCORE_DELTA.to_string(),
            passed,
            measured: delta,
            threshold: round4(limit),
            offenders: if passed {
                Vec::new()
            } else {
                vec![Offender {
                    subject: "total_score".into(),
                    baseline: Some(baseline.total_score),
                    current: Some(current.total_score),
                    delta: Some(delta),
                    detail: None,
                }]
            },
            message: if passed {
                format!("the total score changed by {delta:.4} (limit {limit})")
            } else {
                format!(
                    "the total score rose by {delta:.4}, over the limit of {limit} (baseline {:.4}, now {:.4})",
                    baseline.total_score, current.total_score
                )
            },
        });
    }
    if let Some(kinds) = &options.new_findings {
        let known: BTreeSet<&str> = baseline
            .findings
            .iter()
            .map(|f| f.fingerprint.as_str())
            .collect();
        let new: Vec<&BaselineFinding> = current
            .findings
            .iter()
            .filter(|f| !known.contains(f.fingerprint.as_str()))
            .filter(|f| kinds.is_empty() || kinds.contains(&f.kind))
            .collect();
        let scope = if kinds.is_empty() {
            String::new()
        } else {
            format!(" of kind {}", kinds.join(", "))
        };
        let lines: Vec<String> = new
            .iter()
            .map(|f| format!("{} {} ({})", f.kind, f.fingerprint, f.models.join(", ")))
            .collect();
        results.push(GateResult {
            gate: GATE_NEW_FINDINGS.to_string(),
            passed: new.is_empty(),
            measured: new.len() as f64,
            threshold: 0.0,
            offenders: new
                .iter()
                .map(|f| Offender {
                    subject: format!("finding:{}", f.fingerprint),
                    baseline: None,
                    current: None,
                    delta: None,
                    detail: Some(format!("{} ({})", f.kind, f.models.join(", "))),
                })
                .collect(),
            message: if new.is_empty() {
                format!(
                    "no new findings{scope} beyond the {} in the baseline",
                    baseline.findings.len()
                )
            } else {
                format!("{} new finding(s){scope}: {}", new.len(), more(&lines, 5))
            },
        });
    }
    results
}

/// One score that changed between two baselines.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoreChange {
    /// `total_score`, `axis:<name>` or `group:<by>/<group>`.
    pub subject: String,
    pub before: f64,
    pub after: f64,
    /// `after - before`: negative is better.
    pub delta: f64,
}

/// What differs between an old and a new baseline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaselineDiff {
    /// Scores that fell, the largest improvement first.
    pub improved: Vec<ScoreChange>,
    /// Scores that rose, the largest regression first.
    pub regressed: Vec<ScoreChange>,
    /// Findings the old baseline had and the new one does not.
    pub findings_resolved: Vec<BaselineFinding>,
    /// Findings the new baseline has and the old one did not.
    pub findings_new: Vec<BaselineFinding>,
}

impl BaselineDiff {
    /// A score rose or a finding is new.
    pub fn has_regressions(&self) -> bool {
        !self.regressed.is_empty() || !self.findings_new.is_empty()
    }
}

/// Compare two baselines. A group present on one side only has no old (or new) score to compare
/// and is not listed; the axes and the total still count its models.
pub fn diff(old: &Baseline, new: &Baseline) -> BaselineDiff {
    let mut changes: Vec<ScoreChange> = Vec::new();
    let mut push = |subject: String, before: f64, after: f64| {
        let delta = round4(after - before);
        if delta.abs() >= EPSILON / 2.0 {
            changes.push(ScoreChange {
                subject,
                before,
                after,
                delta,
            });
        }
    };
    push("total_score".into(), old.total_score, new.total_score);
    for axis in AXES {
        push(
            format!("axis:{axis}"),
            old.axes.get(axis).copied().unwrap_or(0.0),
            new.axes.get(axis).copied().unwrap_or(0.0),
        );
    }
    for group in &new.groups {
        if let Some(was) = old.group(&group.by, &group.group) {
            push(
                format!("group:{}/{}", group.by, group.group),
                was.score,
                group.score,
            );
        }
    }
    let (mut improved, mut regressed): (Vec<_>, Vec<_>) =
        changes.into_iter().partition(|c| c.delta < 0.0);
    improved.sort_by(|a, b| {
        a.delta
            .total_cmp(&b.delta)
            .then_with(|| a.subject.cmp(&b.subject))
    });
    regressed.sort_by(|a, b| {
        b.delta
            .total_cmp(&a.delta)
            .then_with(|| a.subject.cmp(&b.subject))
    });
    let old_prints: BTreeSet<&str> = old
        .findings
        .iter()
        .map(|f| f.fingerprint.as_str())
        .collect();
    let new_prints: BTreeSet<&str> = new
        .findings
        .iter()
        .map(|f| f.fingerprint.as_str())
        .collect();
    BaselineDiff {
        improved,
        regressed,
        findings_resolved: old
            .findings
            .iter()
            .filter(|f| !new_prints.contains(f.fingerprint.as_str()))
            .cloned()
            .collect(),
        findings_new: new
            .findings
            .iter()
            .filter(|f| !old_prints.contains(f.fingerprint.as_str()))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(print: &str, kind: &str) -> BaselineFinding {
        BaselineFinding {
            fingerprint: print.into(),
            kind: kind.into(),
            axis: "duplication".into(),
            models: vec!["shop.a".into(), "shop.b".into()],
        }
    }

    fn baseline(total: f64, duplication: f64, findings: Vec<BaselineFinding>) -> Baseline {
        let mut axes: BTreeMap<String, f64> = AXES.iter().map(|a| (a.to_string(), 0.0)).collect();
        axes.insert("duplication".into(), duplication);
        Baseline {
            schema: BASELINE_SCHEMA.into(),
            total_score: total,
            axes,
            group_by: vec!["folder".into()],
            groups: vec![BaselineGroup {
                by: "folder".into(),
                group: "staging".into(),
                score: duplication,
                axes: BTreeMap::new(),
            }],
            findings,
        }
    }

    #[test]
    fn regression_names_the_axis_and_the_delta() {
        let old = baseline(10.0, 4.0, vec![]);
        let new = baseline(13.0, 7.0, vec![]);
        let options = GateOptions {
            regression: true,
            tolerance: 1.0,
            ..Default::default()
        };
        let results = evaluate(&old, &new, &options);
        assert!(!results[0].passed);
        assert_eq!(results[0].measured, 3.0);
        assert!(results[0]
            .message
            .contains("axis duplication rose by 3.0000"));
        assert!(results[0].message.contains("group folder/staging"));
        let within = GateOptions {
            tolerance: 3.0,
            ..options
        };
        assert!(evaluate(&old, &new, &within)[0].passed);
    }

    #[test]
    fn max_score_delta_holds_the_total() {
        let old = baseline(10.0, 4.0, vec![]);
        let new = baseline(12.5, 4.0, vec![]);
        let options = |n| GateOptions {
            max_score_delta: Some(n),
            ..Default::default()
        };
        assert!(!evaluate(&old, &new, &options(2.0))[0].passed);
        assert!(evaluate(&old, &new, &options(2.5))[0].passed);
    }

    #[test]
    fn known_findings_do_not_fail_new_findings() {
        let old = baseline(1.0, 1.0, vec![finding("aaaa", "exact_duplicate")]);
        let same = baseline(1.0, 1.0, vec![finding("aaaa", "exact_duplicate")]);
        let grown = baseline(
            2.0,
            2.0,
            vec![
                finding("aaaa", "exact_duplicate"),
                finding("bbbb", "orphan_model"),
            ],
        );
        let any = GateOptions {
            new_findings: Some(Vec::new()),
            ..Default::default()
        };
        assert!(evaluate(&old, &same, &any)[0].passed);
        let result = &evaluate(&old, &grown, &any)[0];
        assert!(!result.passed);
        assert_eq!(result.measured, 1.0);
        assert!(result.message.contains("bbbb"));
        let kind = |k: &str| GateOptions {
            new_findings: Some(vec![k.into()]),
            ..Default::default()
        };
        assert!(evaluate(&old, &grown, &kind("exact_duplicate"))[0].passed);
        assert!(!evaluate(&old, &grown, &kind("orphan_model"))[0].passed);
    }

    #[test]
    fn diff_lists_improvements_and_regressions() {
        let old = baseline(10.0, 4.0, vec![finding("aaaa", "exact_duplicate")]);
        let new = baseline(8.0, 2.0, vec![finding("bbbb", "orphan_model")]);
        let d = diff(&old, &new);
        assert!(d.improved.iter().any(|c| c.subject == "axis:duplication"));
        assert!(d.regressed.is_empty());
        assert_eq!(d.findings_resolved.len(), 1);
        assert_eq!(d.findings_new.len(), 1);
        assert!(d.has_regressions());
    }

    #[test]
    fn parse_rejects_other_documents_without_quoting_them() {
        assert!(Baseline::parse("nope").is_err());
        assert!(Baseline::parse("{\"schema\":\"x\"}")
            .unwrap_err()
            .contains(BASELINE_SCHEMA));
        let text = baseline(1.0, 1.0, vec![]).to_text();
        assert_eq!(Baseline::parse(&text).unwrap(), baseline(1.0, 1.0, vec![]));
    }
}
