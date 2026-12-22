//! Backtest predicted savings against measured ones.
//!
//! [`score`] ranks both lists and reports Spearman's and Kendall's rank correlation, the share of
//! the predicted top `k` that is also in the measured top `k`, how often the sign was right and the
//! median ratio of predicted to measured saving, each with a percentile bootstrap interval (a fixed
//! seed), so a score from 30 changes is not read as more certain than it is.
//!
//! [`measured_savings`] turns job history and a change log into measured savings: the cost per day
//! of the jobs a change touches in a window before and after it, never mixing in other jobs.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};

use crate::cost_model::SplitMix;
use crate::costs::ObservedJob;
use crate::savings::{CostWindow, SavingClaim};
use crate::util::{median, parse_iso};

fn ranks(values: &[f64]) -> Vec<f64> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|a, b| values[*a].total_cmp(&values[*b]));
    let mut ranks = vec![0.0; values.len()];
    let mut i = 0;
    while i < order.len() {
        let mut j = i;
        while j + 1 < order.len() && values[order[j + 1]] == values[order[i]] {
            j += 1;
        }
        for k in i..=j {
            ranks[order[k]] = (i + j) as f64 / 2.0 + 1.0;
        }
        i = j + 1;
    }
    ranks
}

fn pearson(x: &[f64], y: &[f64]) -> Option<f64> {
    let n = x.len();
    if n < 2 {
        return None;
    }
    let mx = x.iter().sum::<f64>() / n as f64;
    let my = y.iter().sum::<f64>() / n as f64;
    let sxx: f64 = x.iter().map(|a| (a - mx).powi(2)).sum();
    let syy: f64 = y.iter().map(|b| (b - my).powi(2)).sum();
    if sxx == 0.0 || syy == 0.0 {
        return None;
    }
    Some(
        x.iter()
            .zip(y)
            .map(|(a, b)| (a - mx) * (b - my))
            .sum::<f64>()
            / (sxx * syy).sqrt(),
    )
}

/// Spearman's rank correlation; `None` when either side is constant.
pub fn spearman(x: &[f64], y: &[f64]) -> Option<f64> {
    pearson(&ranks(x), &ranks(y))
}

/// Kendall's tau-b; `None` when either side is constant.
pub fn kendall(x: &[f64], y: &[f64]) -> Option<f64> {
    let n = x.len();
    let (mut concordant, mut discordant, mut ties_x, mut ties_y) = (0i64, 0i64, 0i64, 0i64);
    let sign = |a: f64, b: f64| (a > b) as i32 - (a < b) as i32;
    for i in 0..n {
        for j in i + 1..n {
            let dx = sign(x[i], x[j]);
            let dy = sign(y[i], y[j]);
            if dx == 0 && dy == 0 {
                continue;
            }
            if dx == 0 {
                ties_x += 1;
            } else if dy == 0 {
                ties_y += 1;
            } else if dx == dy {
                concordant += 1;
            } else {
                discordant += 1;
            }
        }
    }
    let denominator =
        (((concordant + discordant + ties_x) * (concordant + discordant + ties_y)) as f64).sqrt();
    if denominator == 0.0 {
        return None;
    }
    Some((concordant - discordant) as f64 / denominator)
}

/// Share of the `k` largest predicted savings among the `k` largest measured ones.
pub fn top_k_precision(predicted: &[f64], measured: &[f64], k: usize) -> Option<f64> {
    let n = predicted.len();
    if n == 0 {
        return None;
    }
    let k = k.min(n);
    let top = |values: &[f64]| {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|a, b| values[*b].total_cmp(&values[*a]).then(a.cmp(b)));
        order.truncate(k);
        order
    };
    let p = top(predicted);
    let m = top(measured);
    Some(p.iter().filter(|i| m.contains(i)).count() as f64 / k as f64)
}

/// Share of changes whose predicted and measured savings have the same sign.
pub fn sign_agreement(predicted: &[f64], measured: &[f64]) -> Option<f64> {
    if predicted.is_empty() {
        return None;
    }
    let same = predicted
        .iter()
        .zip(measured)
        .filter(|(p, m)| (**p > 0.0) == (**m > 0.0))
        .count();
    Some(same as f64 / predicted.len() as f64)
}

/// Median of predicted / measured over changes where both are positive.
pub fn median_ratio(predicted: &[f64], measured: &[f64]) -> Option<f64> {
    let ratios: Vec<f64> = predicted
        .iter()
        .zip(measured)
        .filter(|(p, m)| **p > 0.0 && **m > 0.0)
        .map(|(p, m)| p / m)
        .collect();
    median(&ratios)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let index = (p * (sorted.len() as f64 - 1.0)).round().max(0.0) as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// Rank and calibration metrics with percentile bootstrap intervals.
pub fn score(
    predicted: &[f64],
    measured: &[f64],
    k: usize,
    resamples: usize,
    seed: u64,
    level: f64,
) -> Result<Value, String> {
    if predicted.len() != measured.len() {
        return Err("predicted and measured must have the same length".into());
    }
    let n = predicted.len();
    let top_name = format!("top_{k}_precision");
    let metrics: Vec<(&str, Box<dyn Fn(&[f64], &[f64]) -> Option<f64>>)> = vec![
        ("spearman", Box::new(spearman)),
        ("kendall", Box::new(kendall)),
        ("sign_agreement", Box::new(sign_agreement)),
        ("median_ratio", Box::new(median_ratio)),
        (
            top_name.as_str(),
            Box::new(move |p, m| top_k_precision(p, m, k)),
        ),
    ];
    let mut samples: Vec<Vec<f64>> = vec![Vec::new(); metrics.len()];
    if n >= 3 {
        let mut rng = SplitMix::new(seed);
        for _ in 0..resamples {
            let idx: Vec<usize> = (0..n).map(|_| rng.below(n)).collect();
            let p: Vec<f64> = idx.iter().map(|i| predicted[*i]).collect();
            let m: Vec<f64> = idx.iter().map(|i| measured[*i]).collect();
            for (slot, (_, f)) in samples.iter_mut().zip(&metrics) {
                if let Some(v) = f(&p, &m).filter(|v| !v.is_nan()) {
                    slot.push(v);
                }
            }
        }
    }
    let (low, high) = ((1.0 - level) / 2.0, 1.0 - (1.0 - level) / 2.0);
    let mut out = Map::new();
    out.insert("changes".into(), json!(n));
    out.insert("k".into(), json!(k));
    out.insert("level".into(), json!(level));
    out.insert(
        "resamples".into(),
        json!(if n >= 3 { resamples } else { 0 }),
    );
    for ((name, f), mut values) in metrics.iter().zip(samples) {
        values.sort_by(|a, b| a.total_cmp(b));
        let interval = if values.is_empty() {
            Value::Null
        } else {
            json!([percentile(&values, low), percentile(&values, high)])
        };
        out.insert(
            name.to_string(),
            json!({"value": f(predicted, measured), "interval": interval}),
        );
    }
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------------------------- changes

/// One deployed change from a change log.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub id: String,
    pub deployed_at: DateTime<Utc>,
    /// Nodes whose jobs the change touches.
    pub nodes: Vec<String>,
    pub kind: String,
    pub title: String,
    pub reverted_at: Option<DateTime<Utc>>,
    pub detail: Map<String, Value>,
}

impl Change {
    pub fn from_json(data: &Value) -> Result<Change, String> {
        let map = data.as_object().ok_or("a change must be an object")?;
        let time = |key: &str| -> Result<Option<DateTime<Utc>>, String> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if s.is_empty() => Ok(None),
                Some(v) => {
                    let text = v
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string());
                    parse_iso(&text)
                        .map(Some)
                        .ok_or_else(|| format!("{key} is not a time: {text}"))
                }
            }
        };
        let id = match map.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => return Err("a change needs an id".into()),
        };
        let nodes = match map.get("nodes") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect(),
            _ => Vec::new(),
        };
        let text = |key: &str| {
            map.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        Ok(Change {
            id,
            deployed_at: time("deployed_at")?.ok_or("a change needs deployed_at")?,
            nodes,
            kind: text("kind"),
            title: text("title"),
            reverted_at: time("reverted_at")?,
            detail: map
                .iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "id" | "deployed_at" | "nodes" | "kind" | "title" | "reverted_at"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        })
    }
}

/// A change log: a JSON array (or JSON lines) of `{id, deployed_at, nodes, ...}`.
pub fn load_changes(path: &std::path::Path) -> Result<Vec<Change>, String> {
    let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| e.to_string())?;
    crate::costs::parse_records_text(&text)?
        .iter()
        .map(Change::from_json)
        .collect()
}

/// The job figure a unit sums.
pub fn unit_value(unit: &str, job: &ObservedJob) -> Option<f64> {
    match unit {
        "bytes_billed" => job.total_bytes_billed.map(|v| v as f64),
        "bytes_processed" => job.total_bytes_processed.map(|v| v as f64),
        "slot_ms" => job.total_slot_ms.map(|v| v as f64),
        _ => None,
    }
}

/// The saving of one change, or why it cannot be measured.
#[derive(Debug, Clone, PartialEq)]
pub enum MeasuredSaving {
    Claim(SavingClaim),
    Reason(String),
}

/// Measured saving per change from job history, or the reason it cannot be measured. Windows end at
/// the next change touching the same nodes or the revert, or where the history of `jobs` begins or
/// ends (by whole UTC days); both have the same length. A job without the unit's measurement is
/// left out (never zero).
pub fn measured_savings(
    changes: &[Change],
    jobs: &[ObservedJob],
    touches: &dyn Fn(&ObservedJob, &Change) -> bool,
    window: Duration,
    unit: &str,
) -> Result<BTreeMap<String, MeasuredSaving>, String> {
    if !["bytes_billed", "bytes_processed", "slot_ms"].contains(&unit) {
        return Err(format!("unknown unit '{unit}'"));
    }
    let mut changes: Vec<&Change> = changes.iter().collect();
    changes.sort_by_key(|c| c.deployed_at);
    let timed: Vec<(&ObservedJob, DateTime<Utc>, f64)> = jobs
        .iter()
        .filter(|j| j.counted())
        .filter_map(|j| {
            let t = parse_iso(j.creation_time.as_deref()?)?;
            Some((j, t, unit_value(unit, j)?))
        })
        .collect();
    // A day without any job at an end of the history is a day the export does not cover.
    let day = |t: DateTime<Utc>| t.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    let times = || {
        let created = jobs.iter().filter_map(|j| j.creation_time.as_deref());
        created.filter_map(parse_iso)
    };
    let (Some(first), Some(last)) = (times().min(), times().max()) else {
        let reason = "no jobs: the history has none with a creation time";
        return Ok(changes
            .iter()
            .map(|c| (c.id.clone(), MeasuredSaving::Reason(reason.into())))
            .collect());
    };
    let (first, last) = (day(first), day(last) + Duration::days(1));
    let overlaps = |a: &Change, b: &Change| a.nodes.iter().any(|n| b.nodes.contains(n));
    let mut out = BTreeMap::new();
    for (index, change) in changes.iter().enumerate() {
        let start = change.deployed_at;
        let mut end = start + window;
        if let Some(reverted) = change.reverted_at {
            end = end.min(reverted);
        }
        if let Some(later) = changes[index + 1..].iter().find(|l| overlaps(l, change)) {
            end = end.min(later.deployed_at);
        }
        let mut length = end - start;
        let mut begin = start - length;
        if let Some(last) = changes[..index].iter().rev().find(|c| overlaps(c, change)) {
            let settled = match last.reverted_at {
                Some(r) if r <= start => r,
                _ => last.deployed_at,
            };
            if settled > begin {
                begin = settled;
                length = start - begin;
                end = start + length;
            }
        }
        let covered = (last - start).min(start - first);
        if covered <= Duration::zero() {
            out.insert(
                change.id.clone(),
                MeasuredSaving::Reason(
                    "no window: the job history does not reach both sides of the change".into(),
                ),
            );
            continue;
        }
        if covered < length {
            length = covered;
            begin = start - length;
            end = start + length;
        }
        if length <= Duration::zero() {
            out.insert(
                change.id.clone(),
                MeasuredSaving::Reason(
                    "no window: another change touched the same nodes at the same time".into(),
                ),
            );
            continue;
        }
        let before: Vec<f64> = timed
            .iter()
            .filter(|(j, t, _)| begin <= *t && *t < start && touches(j, change))
            .map(|(_, _, v)| *v)
            .collect();
        let after: Vec<f64> = timed
            .iter()
            .filter(|(j, t, _)| start <= *t && *t < end && touches(j, change))
            .map(|(_, _, v)| *v)
            .collect();
        if before.is_empty() || after.is_empty() {
            out.insert(
                change.id.clone(),
                MeasuredSaving::Reason("no jobs in the window before or after".into()),
            );
            continue;
        }
        let days = length.num_milliseconds() as f64 / 86_400_000.0;
        let label = crate::util::fmt_g(days);
        let iso = start.to_rfc3339();
        let claim = SavingClaim::new(
            "measured",
            unit,
            "before_after_windows",
            0.0,
            Some(CostWindow {
                value: before.iter().sum::<f64>() / days,
                n_runs: before.len() as u64,
                window: format!("{label} days before {iso}"),
            }),
            Some(CostWindow {
                value: after.iter().sum::<f64>() / days,
                n_runs: after.len() as u64,
                window: format!("{label} days from {iso}"),
            }),
            Vec::new(),
        )?;
        out.insert(change.id.clone(), MeasuredSaving::Claim(claim));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_metrics() {
        let p = [1.0, 2.0, 3.0, 4.0];
        let m = [10.0, 20.0, 30.0, 40.0];
        assert_eq!(spearman(&p, &m), Some(1.0));
        assert_eq!(kendall(&p, &m), Some(1.0));
        assert_eq!(top_k_precision(&p, &m, 2), Some(1.0));
        assert_eq!(sign_agreement(&p, &[-1.0, 2.0, 3.0, 4.0]), Some(0.75));
        assert_eq!(median_ratio(&p, &m), Some(0.1));
        assert_eq!(spearman(&[1.0, 1.0], &[1.0, 2.0]), None);
        let scored = score(&p, &m, 2, 50, 7, 0.95).unwrap();
        assert_eq!(scored["changes"], json!(4));
        assert!(scored["spearman"]["interval"].is_array());
        assert!(score(&p, &m[..3], 2, 10, 7, 0.95).is_err());
    }
}
