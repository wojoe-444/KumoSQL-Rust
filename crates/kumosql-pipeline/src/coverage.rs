//! Graph coverage, release gates and sampled accuracy of impact reports.
//!
//! Mirrors `kumosql.coverage`. [`build_coverage`] turns a pipeline report into anonymized
//! aggregates: counts and ratios only, never asset names, SQL or paths. Sampled accuracy needs a
//! person: [`sample_impact_reports`] draws a deterministic sample for a reviewer (it names assets,
//! so it stays local), the reviewer counts what each report got right, wrong and missed, and
//! [`score_verdicts`] turns those counts into precision, recall and Wilson intervals.
//! [`evaluate_gate`] checks a coverage block against [`Thresholds`]: a gated measure that was not
//! measured fails, because an unmeasured release is not a passing one.

use kumosql_core::num::round_half_away;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{PipelineError, Result};

const Z95: f64 = 1.96;

fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator > 0).then(|| round_half_away(numerator as f64 / denominator as f64, 4))
}

/// 95% Wilson score interval for a proportion, or `None` with no observations.
pub fn wilson_interval(successes: usize, total: usize) -> Option<[f64; 2]> {
    if total == 0 {
        return None;
    }
    let n = total as f64;
    let p = successes as f64 / n;
    let z = Z95;
    let denom = 1.0 + z * z / n;
    let centre = (p + z * z / (2.0 * n)) / denom;
    let margin = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denom;
    Some([
        round_half_away((centre - margin).max(0.0), 4),
        round_half_away((centre + margin).min(1.0), 4),
    ])
}

/// A reviewer's counts for one sampled impact report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// Impacted assets the report listed rightly.
    #[serde(default)]
    pub correct: usize,
    /// Assets the report listed wrongly.
    #[serde(default)]
    pub false_positive: usize,
    /// Impacted assets the report did not list.
    #[serde(default)]
    pub missed: usize,
}

/// Precision, recall and accuracy of reviewer verdicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerdictScore {
    pub sample_size: usize,
    pub sampled_impact_accuracy: Option<f64>,
    pub accuracy_interval: Option<[f64; 2]>,
    pub precision: Option<f64>,
    pub precision_interval: Option<[f64; 2]>,
    pub recall: Option<f64>,
    pub recall_interval: Option<[f64; 2]>,
    pub verdict_totals: Verdict,
}

/// Score verdicts keyed by anonymous sample id (ids are only counted).
pub fn score_verdicts(verdicts: &BTreeMap<String, Verdict>) -> VerdictScore {
    let mut totals = Verdict::default();
    for v in verdicts.values() {
        totals.correct += v.correct;
        totals.false_positive += v.false_positive;
        totals.missed += v.missed;
    }
    let listed = totals.correct + totals.false_positive;
    let relevant = totals.correct + totals.missed;
    let everything = listed + totals.missed;
    VerdictScore {
        sample_size: verdicts.len(),
        sampled_impact_accuracy: ratio(totals.correct, everything),
        accuracy_interval: wilson_interval(totals.correct, everything),
        precision: ratio(totals.correct, listed),
        precision_interval: wilson_interval(totals.correct, listed),
        recall: ratio(totals.correct, relevant),
        recall_interval: wilson_interval(totals.correct, relevant),
        verdict_totals: totals,
    }
}

/// Parse verdicts from JSON (`{id: {correct, false_positive, missed}}`); negative counts are refused.
pub fn verdicts_from_json(value: &Value) -> Result<BTreeMap<String, Verdict>> {
    let Some(map) = value.as_object() else {
        return Err(PipelineError::Invalid("verdicts must be an object".into()));
    };
    let mut out = BTreeMap::new();
    for (id, counts) in map {
        let mut verdict = Verdict::default();
        for (name, slot) in [
            ("correct", &mut verdict.correct),
            ("false_positive", &mut verdict.false_positive),
            ("missed", &mut verdict.missed),
        ] {
            match counts.get(name) {
                None | Some(Value::Null) => {}
                Some(v) => match v.as_i64() {
                    Some(n) if n >= 0 => *slot = n as usize,
                    _ => {
                        return Err(PipelineError::Invalid(
                            "verdict counts must not be negative".into(),
                        ))
                    }
                },
            }
        }
        out.insert(id.clone(), verdict);
    }
    Ok(out)
}

/// Configurable release minimums. `None` leaves a measure ungated. Ratios are 0 to 1.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    #[serde(default)]
    pub min_assets_analyzed: Option<f64>,
    #[serde(default)]
    pub min_statements_matched: Option<f64>,
    #[serde(default)]
    pub min_columns_traced: Option<f64>,
    #[serde(default)]
    pub min_accuracy: Option<f64>,
    #[serde(default)]
    pub min_precision: Option<f64>,
    #[serde(default)]
    pub min_recall: Option<f64>,
    /// Reviewed impact reports.
    #[serde(default)]
    pub min_sample_size: Option<usize>,
    /// Fail while any blocking gap exists.
    #[serde(default)]
    pub require_complete: bool,
}

impl Thresholds {
    /// Check every ratio is between 0 and 1.
    pub fn validate(&self) -> Result<()> {
        for (name, value) in self.ratios() {
            if let Some(v) = value {
                if !(0.0..=1.0).contains(&v) || !v.is_finite() {
                    return Err(PipelineError::Invalid(format!(
                        "{name} must be between 0 and 1"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Read and validate a JSON object; unknown keys are refused.
    pub fn from_json(value: &Value) -> Result<Self> {
        if !value.is_object() {
            return Err(PipelineError::Invalid(
                "thresholds must be an object".into(),
            ));
        }
        let parsed: Thresholds = serde_json::from_value(value.clone())
            .map_err(|e| PipelineError::Invalid(format!("thresholds: {e}")))?;
        parsed.validate()?;
        Ok(parsed)
    }

    fn ratios(&self) -> [(&'static str, Option<f64>); 6] {
        [
            ("min_assets_analyzed", self.min_assets_analyzed),
            ("min_statements_matched", self.min_statements_matched),
            ("min_columns_traced", self.min_columns_traced),
            ("min_accuracy", self.min_accuracy),
            ("min_precision", self.min_precision),
            ("min_recall", self.min_recall),
        ]
    }
}

/// One check of a gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateCheck {
    pub check: String,
    pub metric: String,
    pub minimum: Value,
    pub actual: Value,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Pass/fail of a coverage block against thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gate {
    pub passed: bool,
    pub failed: Vec<String>,
    pub checks: Vec<GateCheck>,
    pub thresholds: Thresholds,
    pub scoped: bool,
}

/// Anonymized aggregate coverage of a pipeline report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    pub assets_total: usize,
    pub assets_analyzed: usize,
    pub assets_analyzed_ratio: Option<f64>,
    pub statements_total: usize,
    pub statements_matched: usize,
    pub statements_matched_ratio: Option<f64>,
    pub columns_total: usize,
    pub columns_traced: usize,
    pub columns_traced_ratio: Option<f64>,
    pub unexpanded_stars: usize,
    pub edges_total: usize,
    pub edges_by_source: BTreeMap<String, usize>,
    pub edges_by_confidence: BTreeMap<String, usize>,
    pub blocking_gaps: usize,
    pub gaps_by_code: BTreeMap<String, usize>,
    pub sampled_impact_accuracy: Option<f64>,
    pub sample_size: usize,
    pub accuracy: VerdictScore,
    /// False whenever the analysis is incomplete: a high percentage is never full coverage.
    pub complete: bool,
    pub window: BTreeMap<String, Option<String>>,
    pub scoped: bool,
    pub gate: Option<Gate>,
}

impl Coverage {
    fn metric(&self, name: &str) -> Value {
        let number = |v: Option<f64>| v.map_or(Value::Null, |x| serde_json::json!(x));
        match name {
            "assets_analyzed_ratio" => number(self.assets_analyzed_ratio),
            "statements_matched_ratio" => number(self.statements_matched_ratio),
            "columns_traced_ratio" => number(self.columns_traced_ratio),
            "sampled_impact_accuracy" => number(self.sampled_impact_accuracy),
            "precision" => number(self.accuracy.precision),
            "recall" => number(self.accuracy.recall),
            "sample_size" => serde_json::json!(self.sample_size),
            _ => Value::Null,
        }
    }
}

/// Check a coverage block against thresholds. Pure and anonymous.
pub fn evaluate_gate(coverage: &Coverage, thresholds: &Thresholds) -> Gate {
    let mut checks = Vec::new();
    let gated: [(&str, &str, Option<f64>); 7] = [
        (
            "min_assets_analyzed",
            "assets_analyzed_ratio",
            thresholds.min_assets_analyzed,
        ),
        (
            "min_statements_matched",
            "statements_matched_ratio",
            thresholds.min_statements_matched,
        ),
        (
            "min_columns_traced",
            "columns_traced_ratio",
            thresholds.min_columns_traced,
        ),
        (
            "min_accuracy",
            "sampled_impact_accuracy",
            thresholds.min_accuracy,
        ),
        ("min_precision", "precision", thresholds.min_precision),
        ("min_recall", "recall", thresholds.min_recall),
        (
            "min_sample_size",
            "sample_size",
            thresholds.min_sample_size.map(|n| n as f64),
        ),
    ];
    for (name, metric, minimum) in gated {
        let Some(minimum) = minimum else { continue };
        let actual = coverage.metric(metric);
        let passed = actual.as_f64().is_some_and(|a| a >= minimum);
        let minimum_value = if name == "min_sample_size" {
            serde_json::json!(minimum as usize)
        } else {
            serde_json::json!(minimum)
        };
        checks.push(GateCheck {
            check: name.to_string(),
            metric: metric.to_string(),
            minimum: minimum_value,
            reason: actual.is_null().then(|| "not_measured".to_string()),
            actual,
            passed,
        });
    }
    if thresholds.require_complete {
        checks.push(GateCheck {
            check: "require_complete".into(),
            metric: "complete".into(),
            minimum: Value::Bool(true),
            actual: Value::Bool(coverage.complete),
            passed: coverage.complete,
            reason: None,
        });
    }
    let failed: Vec<String> = checks
        .iter()
        .filter(|c| !c.passed)
        .map(|c| c.check.clone())
        .collect();
    Gate {
        passed: failed.is_empty(),
        failed,
        checks,
        thresholds: thresholds.clone(),
        scoped: coverage.scoped,
    }
}

fn impact_sets(graph: Option<&Value>) -> BTreeMap<String, BTreeSet<String>> {
    let mut impacted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for edge in graph
        .and_then(|g| g.get("edges"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (Some(up), Some(down)) = (
            edge.get("upstream_id").and_then(Value::as_str),
            edge.get("downstream_id").and_then(Value::as_str),
        ) else {
            continue;
        };
        impacted
            .entry(up.to_string())
            .or_default()
            .insert(down.to_string());
    }
    impacted
}

/// One row of a review sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactSample {
    pub sample_id: String,
    pub asset: String,
    pub impacted: Vec<String>,
    pub verdict: Verdict,
}

/// A deterministic, seeded sample of `size` direct impact reports from a report's graph edges.
/// The same seed always gives the same sample; the sheet names assets, so keep it local.
pub fn sample_impact_reports(report: &Value, size: usize, seed: &str) -> Vec<ImpactSample> {
    let digest = |node: &str| -> String {
        let hash = Sha256::digest(format!("{seed}:{node}").as_bytes());
        hex::encode(hash)[..12].to_string()
    };
    let impacted = impact_sets(report.get("graph"));
    let mut nodes: Vec<(&String, String)> = impacted.keys().map(|n| (n, digest(n))).collect();
    nodes.sort_by(|a, b| a.1.cmp(&b.1));
    nodes
        .into_iter()
        .take(size)
        .map(|(node, id)| ImpactSample {
            sample_id: id,
            asset: node.clone(),
            impacted: impacted[node].iter().cloned().collect(),
            verdict: Verdict::default(),
        })
        .collect()
}

/// Anonymized aggregate coverage of a pipeline report (see [`crate::Pipeline::report`]).
///
/// `statements` is `(seen, analysed)`; `window` overrides the observed time window.
pub fn build_coverage(
    report: &Value,
    statements: (usize, usize),
    verdicts: &BTreeMap<String, Verdict>,
    window: Option<(Option<String>, Option<String>)>,
    thresholds: Option<&Thresholds>,
    scoped: bool,
) -> Coverage {
    let completeness = report.get("completeness").unwrap_or(&Value::Null);
    let edges = report
        .get("graph")
        .and_then(|g| g.get("edges"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut by_source = BTreeMap::new();
    let mut by_confidence = BTreeMap::new();
    let mut seen: Vec<&str> = Vec::new();
    for edge in edges {
        if let Some(s) = edge.get("source").and_then(Value::as_str) {
            *by_source.entry(s.to_string()).or_insert(0) += 1;
        }
        if let Some(c) = edge.get("confidence").and_then(Value::as_str) {
            *by_confidence.entry(c.to_string()).or_insert(0) += 1;
        }
        for key in ["first_seen", "last_seen"] {
            if let Some(t) = edge.get(key).and_then(Value::as_str) {
                seen.push(t);
            }
        }
    }
    let columns = report
        .get("column_lineage")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let traced = columns
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) != Some("unknown"))
        .count();
    let stars = columns
        .iter()
        .filter(|c| c.get("reason").and_then(Value::as_str) == Some("unexpanded_star"))
        .count();
    let assets_total = report.get("models").and_then(Value::as_u64).unwrap_or(0) as usize;
    let not_analyzed = completeness
        .get("assets_not_analyzed")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let analyzed = assets_total.saturating_sub(not_analyzed);
    let gaps = completeness
        .get("gaps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let gaps_by_code: BTreeMap<String, usize> = completeness
        .get("by_code")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0) as usize))
                .collect()
        })
        .unwrap_or_default();
    let score = score_verdicts(verdicts);
    seen.sort();
    let (start, end) = window.unwrap_or((None, None));
    let mut window_map = BTreeMap::new();
    window_map.insert(
        "start".to_string(),
        start.or_else(|| seen.first().map(|s| (*s).to_string())),
    );
    window_map.insert(
        "end".to_string(),
        end.or_else(|| seen.last().map(|s| (*s).to_string())),
    );
    let (total_statements, matched_statements) = statements;
    let mut coverage = Coverage {
        assets_total,
        assets_analyzed: analyzed,
        assets_analyzed_ratio: ratio(analyzed, assets_total),
        statements_total: total_statements,
        statements_matched: matched_statements,
        statements_matched_ratio: ratio(matched_statements, total_statements),
        columns_total: columns.len(),
        columns_traced: traced,
        columns_traced_ratio: ratio(traced, columns.len()),
        unexpanded_stars: stars,
        edges_total: edges.len(),
        edges_by_source: by_source,
        edges_by_confidence: by_confidence,
        blocking_gaps: gaps
            .iter()
            .filter(|g| g.get("blocking").and_then(Value::as_bool).unwrap_or(false))
            .count(),
        gaps_by_code,
        sampled_impact_accuracy: score.sampled_impact_accuracy,
        sample_size: score.sample_size,
        accuracy: score,
        complete: completeness
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        window: window_map,
        scoped,
        gate: None,
    };
    if let Some(t) = thresholds {
        coverage.gate = Some(evaluate_gate(&coverage, t));
    }
    coverage
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report() -> Value {
        json!({
            "models": 4,
            "completeness": {"complete": false, "assets_not_analyzed": 1, "gaps": [{"blocking": true}, {"blocking": false}], "by_code": {"parse_error": 1, "external_tables": 1}},
            "graph": {"edges": [
                {"upstream_id": "a", "downstream_id": "b", "source": "declared", "confidence": "medium"},
                {"upstream_id": "a", "downstream_id": "c", "source": "both", "confidence": "high", "first_seen": "2026-01-01T00:00:00Z", "last_seen": "2026-02-01T00:00:00Z"},
                {"upstream_id": "b", "downstream_id": "d", "source": "observed", "confidence": "medium"}
            ]},
            "column_lineage": [{"status": "traced"}, {"status": "unknown", "reason": "unexpanded_star"}, {"status": "constant"}]
        })
    }

    #[test]
    fn coverage_counts_and_ratios() {
        let c = build_coverage(&report(), (10, 8), &BTreeMap::new(), None, None, false);
        assert_eq!(c.assets_analyzed, 3);
        assert_eq!(c.assets_analyzed_ratio, Some(0.75));
        assert_eq!(c.statements_matched_ratio, Some(0.8));
        assert_eq!(c.columns_traced, 2);
        assert_eq!(c.unexpanded_stars, 1);
        assert_eq!(c.edges_by_source["both"], 1);
        assert_eq!(c.blocking_gaps, 1);
        assert!(!c.complete);
        assert_eq!(c.window["start"].as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn gate_fails_unmeasured_and_incomplete() {
        let thresholds = Thresholds {
            min_assets_analyzed: Some(0.7),
            min_precision: Some(0.9),
            require_complete: true,
            ..Thresholds::default()
        };
        let c = build_coverage(
            &report(),
            (10, 8),
            &BTreeMap::new(),
            None,
            Some(&thresholds),
            false,
        );
        let gate = c.gate.unwrap();
        assert!(!gate.passed);
        assert_eq!(gate.failed, ["min_precision", "require_complete"]);
        let precision = gate
            .checks
            .iter()
            .find(|c| c.check == "min_precision")
            .unwrap();
        assert_eq!(precision.reason.as_deref(), Some("not_measured"));
    }

    #[test]
    fn verdicts_score_with_intervals() {
        let mut verdicts = BTreeMap::new();
        verdicts.insert(
            "x".to_string(),
            Verdict {
                correct: 8,
                false_positive: 2,
                missed: 0,
            },
        );
        verdicts.insert(
            "y".to_string(),
            Verdict {
                correct: 2,
                false_positive: 0,
                missed: 2,
            },
        );
        let s = score_verdicts(&verdicts);
        assert_eq!(s.sample_size, 2);
        assert_eq!(s.precision, Some(round_half_away(10.0 / 12.0, 4)));
        assert_eq!(s.recall, Some(round_half_away(10.0 / 12.0, 4)));
        let interval = s.precision_interval.unwrap();
        assert!(interval[0] < s.precision.unwrap() && interval[1] > s.precision.unwrap());
        assert!(verdicts_from_json(&json!({"a": {"correct": -1}})).is_err());
        assert_eq!(
            verdicts_from_json(&json!({"a": {"correct": 3}})).unwrap()["a"].correct,
            3
        );
    }

    #[test]
    fn thresholds_validate() {
        assert!(Thresholds::from_json(&json!({"min_recall": 1.5})).is_err());
        assert!(Thresholds::from_json(&json!({"nope": 1})).is_err());
        let t =
            Thresholds::from_json(&json!({"min_recall": 0.5, "require_complete": true})).unwrap();
        assert!(t.require_complete);
    }

    #[test]
    fn sampling_is_deterministic() {
        let a = sample_impact_reports(&report(), 1, "seed");
        let b = sample_impact_reports(&report(), 1, "seed");
        assert_eq!(a, b);
        assert_eq!(a.len(), 1);
        let all = sample_impact_reports(&report(), 10, "seed");
        assert_eq!(all.len(), 2);
        assert_eq!(
            all.iter().find(|s| s.asset == "a").unwrap().impacted,
            ["b", "c"]
        );
        assert_eq!(wilson_interval(0, 0), None);
    }
}
