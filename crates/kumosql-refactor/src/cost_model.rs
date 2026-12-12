//! A cost model calibrated on completed jobs, and BigQuery pricing as parameters.
//!
//! * [`LinearCost`] predicts a job's cost as a non-negative weighted sum of features of the work;
//!   [`calibrate`] fits the weights by least squares on the *relative* error and reports q-errors
//!   (`max(predicted / measured, measured / predicted)`) on the fitted jobs and by k-fold
//!   cross-validation on jobs it was not fitted to.
//! * [`Pricing`] turns bytes billed, slot time and stored bytes into one unit. Rates are parameters:
//!   nothing here knows list prices, and a missing rate is never filled in.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::util::{median, opt_num, round_to};

pub const TIB: f64 = 1_099_511_627_776.0;
pub const GIB: f64 = 1_073_741_824.0;
/// BigQuery on-demand bills at least this much per table a query references.
pub const MIN_BYTES_PER_TABLE: f64 = 10.0 * 1024.0 * 1024.0;
pub const DAYS_PER_MONTH: f64 = 30.4375;

/// How compute and storage turn into one cost unit.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pricing {
    /// `on_demand` (bytes billed) or `editions` (slot time).
    pub editions: bool,
    pub usd_per_tib: Option<f64>,
    pub usd_per_slot_hour: Option<f64>,
    pub usd_per_gib_month: Option<f64>,
}

impl Pricing {
    /// Validated pricing: `compute` is `on_demand` or `editions`, every rate positive.
    pub fn new(
        compute: &str,
        usd_per_tib: Option<f64>,
        usd_per_slot_hour: Option<f64>,
        usd_per_gib_month: Option<f64>,
    ) -> Result<Pricing, String> {
        let editions = match compute {
            "on_demand" => false,
            "editions" => true,
            _ => return Err("compute must be 'on_demand' or 'editions'".into()),
        };
        for (name, value) in [
            ("usd_per_tib", usd_per_tib),
            ("usd_per_slot_hour", usd_per_slot_hour),
            ("usd_per_gib_month", usd_per_gib_month),
        ] {
            if let Some(v) = value {
                if !(v > 0.0 && v < 1e9) {
                    return Err(format!("{name} must be a positive number"));
                }
            }
        }
        Ok(Pricing {
            editions,
            usd_per_tib,
            usd_per_slot_hour,
            usd_per_gib_month,
        })
    }

    pub fn compute(&self) -> &'static str {
        if self.editions {
            "editions"
        } else {
            "on_demand"
        }
    }

    pub fn priced(&self) -> bool {
        if self.editions {
            self.usd_per_slot_hour.is_some()
        } else {
            self.usd_per_tib.is_some()
        }
    }

    pub fn unit(&self) -> &'static str {
        if self.priced() {
            "usd"
        } else if self.editions {
            "slot_ms"
        } else {
            "bytes_billed"
        }
    }

    pub fn compute_cost(&self, bytes_billed: f64, slot_ms: f64) -> f64 {
        if !self.editions {
            return match self.usd_per_tib {
                Some(rate) => bytes_billed / TIB * rate,
                None => bytes_billed,
            };
        }
        match self.usd_per_slot_hour {
            Some(rate) => slot_ms / 3_600_000.0 * rate,
            None => slot_ms,
        }
    }

    /// A stored byte-day in the compute unit, or `None` when that needs a rate not given.
    pub fn storage_per_byte_day(&self) -> Option<f64> {
        let usd = self.usd_per_gib_month? / GIB / DAYS_PER_MONTH;
        if self.priced() {
            return Some(usd);
        }
        match (self.editions, self.usd_per_tib) {
            (false, Some(rate)) => Some(usd / rate * TIB),
            _ => None,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "compute": self.compute(), "unit": self.unit(), "usd_per_tib": self.usd_per_tib,
            "usd_per_slot_hour": self.usd_per_slot_hour, "usd_per_gib_month": self.usd_per_gib_month,
            "storage_priced": self.storage_per_byte_day().is_some(),
        })
    }
}

/// On-demand bytes billed for a query reading these bytes from each referenced table.
pub fn billed_bytes(per_table_bytes: &[f64]) -> f64 {
    per_table_bytes
        .iter()
        .map(|b| b.max(MIN_BYTES_PER_TABLE))
        .sum()
}

// ---------------------------------------------------------------------------------- fitting

pub fn q_error(predicted: f64, measured: f64) -> f64 {
    let floor = 1e-9;
    let (p, m) = (predicted.max(floor), measured.max(floor));
    (p / m).max(m / p)
}

/// q-error percentiles and the median signed log10 ratio (positive = over-predicted).
pub fn error_summary(predicted: &[f64], measured: &[f64]) -> Value {
    let mut errors: Vec<f64> = predicted
        .iter()
        .zip(measured)
        .map(|(p, m)| q_error(*p, *m))
        .collect();
    if errors.is_empty() {
        return json!({"jobs": 0});
    }
    errors.sort_by(|a, b| a.total_cmp(b));
    let logs: Vec<f64> = predicted
        .iter()
        .zip(measured)
        .map(|(p, m)| (p.max(1e-9) / m.max(1e-9)).log10())
        .collect();
    let pct = |values: &[f64], p: f64| {
        let index = ((p * values.len() as f64).ceil() as usize).saturating_sub(1);
        values[index.min(values.len() - 1)]
    };
    json!({
        "jobs": errors.len(),
        "q_error_p50": round_to(pct(&errors, 0.5), 4),
        "q_error_p90": round_to(pct(&errors, 0.9), 4),
        "q_error_max": round_to(*errors.last().unwrap_or(&0.0), 4),
        "median_log10_ratio": round_to(median(&logs).unwrap_or(0.0), 4),
    })
}

/// Gaussian elimination with partial pivoting; `None` when singular.
fn solve(matrix: &[Vec<f64>], vector: &[f64]) -> Option<Vec<f64>> {
    let n = vector.len();
    let mut a: Vec<Vec<f64>> = matrix
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut r = row.clone();
            r.push(vector[i]);
            r
        })
        .collect();
    for col in 0..n {
        let pivot = (col..n).max_by(|x, y| a[*x][col].abs().total_cmp(&a[*y][col].abs()))?;
        if a[pivot][col].abs() < 1e-300 {
            return None;
        }
        a.swap(col, pivot);
        let (before, rest) = a.split_at_mut(col);
        let (pivot_row, after) = rest.split_first_mut()?;
        for row in before.iter_mut().chain(after) {
            if row[col] != 0.0 {
                let factor = row[col] / pivot_row[col];
                for (value, coefficient) in row[col..=n].iter_mut().zip(&pivot_row[col..=n]) {
                    *value -= factor * coefficient;
                }
            }
        }
    }
    Some((0..n).map(|i| a[i][n] / a[i][i]).collect())
}

/// Non-negative weighted least squares by active-set elimination (few features).
fn nnls(rows: &[Vec<f64>], targets: &[f64], weights: &[f64]) -> Vec<f64> {
    let width = rows.first().map_or(0, Vec::len);
    let mut active: Vec<usize> = (0..width)
        .filter(|&j| rows.iter().zip(weights).any(|(r, w)| w * r[j] * r[j] > 0.0))
        .collect();
    while !active.is_empty() {
        let scale: Vec<f64> = active
            .iter()
            .map(|&j| {
                rows.iter()
                    .zip(weights)
                    .map(|(r, w)| w * r[j] * r[j])
                    .sum::<f64>()
                    .sqrt()
                    .max(1e-300)
            })
            .collect();
        let gram: Vec<Vec<f64>> = active
            .iter()
            .zip(&scale)
            .map(|(&i, si)| {
                active
                    .iter()
                    .zip(&scale)
                    .map(|(&j, sj)| {
                        rows.iter()
                            .zip(weights)
                            .map(|(r, w)| w * r[i] * r[j])
                            .sum::<f64>()
                            / (si * sj)
                    })
                    .collect()
            })
            .collect();
        let rhs: Vec<f64> = active
            .iter()
            .zip(&scale)
            .map(|(&i, si)| {
                rows.iter()
                    .zip(targets)
                    .zip(weights)
                    .map(|((r, t), w)| w * r[i] * t)
                    .sum::<f64>()
                    / si
            })
            .collect();
        let Some(solution) = solve(&gram, &rhs) else {
            active.pop();
            continue;
        };
        let coef: Vec<f64> = solution.iter().zip(&scale).map(|(s, sc)| s / sc).collect();
        if coef.iter().all(|c| *c >= 0.0) {
            let mut out = vec![0.0; width];
            for (i, c) in active.iter().zip(coef) {
                out[*i] = c;
            }
            return out;
        }
        let worst = coef
            .iter()
            .zip(&active)
            .min_by(|a, b| a.0.total_cmp(b.0).then(a.1.cmp(b.1)))
            .map(|(_, i)| *i)
            .expect("a negative coefficient");
        active.retain(|i| *i != worst);
    }
    vec![0.0; width]
}

/// `cost = sum(weight[f] * features[f])`; weights are non-negative.
#[derive(Debug, Clone, PartialEq)]
pub struct LinearCost {
    pub features: Vec<String>,
    pub weights: Vec<f64>,
    pub unit: String,
}

impl LinearCost {
    pub fn predict(&self, values: &BTreeMap<String, f64>) -> f64 {
        self.features
            .iter()
            .zip(&self.weights)
            .map(|(f, w)| w * values.get(f).copied().unwrap_or(0.0))
            .sum()
    }

    pub fn to_json(&self) -> Value {
        json!({"unit": self.unit, "weights": self.features.iter().zip(&self.weights)
            .map(|(f, w)| (f.clone(), json!(w))).collect::<serde_json::Map<_, _>>()})
    }
}

/// One measured job: its features and what it measured.
pub type Sample = (BTreeMap<String, f64>, f64);

/// A fitted model and its errors.
#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    pub model: LinearCost,
    pub fitted: Value,
    pub cross_validated: Value,
    pub folds: usize,
    pub jobs: usize,
    pub notes: Vec<String>,
}

impl Calibration {
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model.to_json(), "jobs": self.jobs,
            "error_on_fitted_jobs": self.fitted, "error_cross_validated": self.cross_validated,
            "folds": self.folds, "notes": self.notes,
        })
    }
}

/// Fit non-negative weights minimising squared relative error.
pub fn fit(samples: &[Sample], features: &[String], unit: &str) -> Result<LinearCost, String> {
    let usable: Vec<&Sample> = samples.iter().filter(|(_, m)| *m > 0.0).collect();
    if usable.is_empty() {
        return Err("no measured jobs to calibrate on".into());
    }
    let rows: Vec<Vec<f64>> = usable
        .iter()
        .map(|(f, _)| {
            features
                .iter()
                .map(|n| f.get(n).copied().unwrap_or(0.0))
                .collect()
        })
        .collect();
    let targets: Vec<f64> = usable.iter().map(|(_, m)| *m).collect();
    let weights: Vec<f64> = targets.iter().map(|m| 1.0 / (m * m)).collect();
    Ok(LinearCost {
        features: features.to_vec(),
        weights: nnls(&rows, &targets, &weights),
        unit: unit.to_string(),
    })
}

/// A small deterministic generator (SplitMix64) for shuffles and bootstraps.
#[derive(Debug, Clone)]
pub struct SplitMix(u64);

impl SplitMix {
    pub fn new(seed: u64) -> Self {
        SplitMix(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

/// Fit on all samples and report fitted and k-fold cross-validated q-errors.
pub fn calibrate(
    samples: &[Sample],
    features: &[String],
    unit: &str,
    folds: usize,
    seed: u64,
) -> Result<Calibration, String> {
    let model = fit(samples, features, unit)?;
    let usable: Vec<Sample> = samples.iter().filter(|(_, m)| *m > 0.0).cloned().collect();
    let measured: Vec<f64> = usable.iter().map(|(_, m)| *m).collect();
    let fitted = error_summary(
        &usable
            .iter()
            .map(|(f, _)| model.predict(f))
            .collect::<Vec<_>>(),
        &measured,
    );
    let folds = folds.min(usable.len()).max(2);
    let mut order: Vec<usize> = (0..usable.len()).collect();
    SplitMix::new(seed).shuffle(&mut order);
    let mut predicted = vec![0.0; usable.len()];
    for k in 0..folds {
        let test: Vec<usize> = order.iter().skip(k).step_by(folds).copied().collect();
        let train: Vec<Sample> = (0..usable.len())
            .filter(|i| !test.contains(i))
            .map(|i| usable[i].clone())
            .collect();
        let part = if train.is_empty() {
            model.clone()
        } else {
            fit(&train, features, unit).unwrap_or_else(|_| model.clone())
        };
        for i in test {
            predicted[i] = part.predict(&usable[i].0);
        }
    }
    let cross = error_summary(&predicted, &measured);
    Ok(Calibration {
        model,
        fitted,
        cross_validated: cross,
        folds,
        jobs: usable.len(),
        notes: Vec::new(),
    })
}

/// `{"value", "basis"}` with nothing invented for a missing figure.
pub fn figure(value: Option<f64>, basis: &str) -> Value {
    json!({"value": opt_num(value), "basis": basis})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_non_negative_weights_and_reports_errors() {
        let features = vec!["rows".to_string(), "bytes".to_string()];
        let samples: Vec<Sample> = (1..=12)
            .map(|i| {
                let rows = i as f64 * 100.0;
                let bytes = (13 - i) as f64 * 10.0;
                let mut f = BTreeMap::new();
                f.insert("rows".into(), rows);
                f.insert("bytes".into(), bytes);
                (f, 2.0 * rows + 0.5 * bytes)
            })
            .collect();
        let calibration = calibrate(&samples, &features, "seconds", 5, 11).unwrap();
        assert!((calibration.model.weights[0] - 2.0).abs() < 1e-6);
        assert!((calibration.model.weights[1] - 0.5).abs() < 1e-6);
        assert_eq!(calibration.fitted["q_error_max"], json!(1.0));
        assert!(calibration.model.weights.iter().all(|w| *w >= 0.0));
    }

    #[test]
    fn pricing_never_fills_in_a_rate() {
        let unpriced = Pricing::default();
        assert_eq!(unpriced.unit(), "bytes_billed");
        assert!(unpriced.storage_per_byte_day().is_none());
        assert!(Pricing::new("flat", None, None, None).is_err());
        assert!(Pricing::new("on_demand", Some(-1.0), None, None).is_err());
        let priced = Pricing::new("on_demand", Some(6.25), None, Some(0.02)).unwrap();
        assert_eq!(priced.unit(), "usd");
        assert!((priced.compute_cost(TIB, 0.0) - 6.25).abs() < 1e-9);
        assert!(priced.storage_per_byte_day().is_some());
        assert_eq!(
            billed_bytes(&[1.0, 2.0 * MIN_BYTES_PER_TABLE]),
            3.0 * MIN_BYTES_PER_TABLE
        );
    }
}
