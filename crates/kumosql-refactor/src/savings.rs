//! Ledger of accepted changes and the savings they are validated to deliver.
//!
//! Success is validated savings from accepted changes, never a count of suggestions. A saving claim
//! is one of three bases: `estimate` (a planner figure recorded at acceptance), `upper_bound` (a
//! ceiling, not a forecast) or `measured` (before and after windows, each with at least one run).
//! Savings are `before - after`: regressions are kept, never clamped, and measured and unmeasured
//! figures are never added into one total.

use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::workspace::Workspace;

pub const SECTION: &str = "savings";
pub const MAX_ENTRIES: usize = 1000;
pub const DEFAULT_UNIT: &str = "bytes_scanned";
pub const BASES: &[&str] = &["measured", "estimate", "upper_bound"];
pub const STATES: &[&str] = &["accepted", "deployed", "reverted"];
pub const BLOCKED_EVIDENCE: &[&str] = &["unproven", "failed"];

/// Measured cost over a window of runs.
#[derive(Debug, Clone, PartialEq)]
pub struct CostWindow {
    pub value: f64,
    pub n_runs: u64,
    pub window: String,
}

impl CostWindow {
    pub fn validate(&self) -> Result<(), String> {
        if self.n_runs < 1 {
            return Err("a measured window needs at least one run".into());
        }
        if self.window.is_empty() {
            return Err("a measured window needs a window label".into());
        }
        if self.value < 0.0 {
            return Err("a measured cost cannot be negative".into());
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({"value": self.value, "n_runs": self.n_runs, "window": self.window})
    }

    pub fn from_json(data: &Value) -> Result<CostWindow, String> {
        Ok(CostWindow {
            value: data.get("value").and_then(Value::as_f64).ok_or("value")?,
            n_runs: data.get("n_runs").and_then(Value::as_u64).ok_or("n_runs")?,
            window: data
                .get("window")
                .and_then(Value::as_str)
                .ok_or("window")?
                .to_string(),
        })
    }
}

/// A claimed saving and what it rests on.
#[derive(Debug, Clone, PartialEq)]
pub struct SavingClaim {
    pub basis: String,
    pub unit: String,
    pub method: String,
    /// `before - after`.
    pub value: f64,
    pub before: Option<CostWindow>,
    pub after: Option<CostWindow>,
    pub caveats: Vec<String>,
}

impl SavingClaim {
    /// A validated claim; a measured one takes its value from its windows.
    pub fn new(
        basis: &str,
        unit: &str,
        method: &str,
        value: f64,
        before: Option<CostWindow>,
        after: Option<CostWindow>,
        caveats: Vec<String>,
    ) -> Result<SavingClaim, String> {
        if !BASES.contains(&basis) {
            return Err(format!("unknown basis '{basis}'"));
        }
        let mut value = value;
        if basis == "measured" {
            let (Some(b), Some(a)) = (&before, &after) else {
                return Err("a measured saving needs before and after windows".into());
            };
            b.validate()?;
            a.validate()?;
            value = b.value - a.value;
        }
        Ok(SavingClaim {
            basis: basis.into(),
            unit: unit.into(),
            method: method.into(),
            value,
            before,
            after,
            caveats,
        })
    }

    /// An estimate in `unit`.
    pub fn estimate(value: f64, unit: &str, method: &str) -> SavingClaim {
        SavingClaim {
            basis: "estimate".into(),
            unit: unit.into(),
            method: method.into(),
            value,
            before: None,
            after: None,
            caveats: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({"basis": self.basis, "unit": self.unit, "method": self.method,
                             "value": self.value, "caveats": self.caveats});
        if let Some(b) = &self.before {
            out["before"] = b.to_json();
        }
        if let Some(a) = &self.after {
            out["after"] = a.to_json();
        }
        out
    }

    pub fn from_json(data: &Value) -> Result<SavingClaim, String> {
        let window = |key: &str| -> Result<Option<CostWindow>, String> {
            match data.get(key) {
                Some(v) if crate::util::truthy(v) => CostWindow::from_json(v).map(Some),
                _ => Ok(None),
            }
        };
        SavingClaim::new(
            data.get("basis").and_then(Value::as_str).ok_or("basis")?,
            data.get("unit")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_UNIT),
            data.get("method").and_then(Value::as_str).unwrap_or(""),
            data.get("value").and_then(Value::as_f64).unwrap_or(0.0),
            window("before")?,
            window("after")?,
            data.get("caveats")
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        )
    }

    /// UI shape: `{value, basis}` (no range is invented).
    pub fn short_json(&self) -> Value {
        json!({"value": self.value, "basis": self.basis})
    }
}

/// One accepted change.
#[derive(Debug, Clone, PartialEq)]
pub struct AcceptedChange {
    pub id: String,
    pub recommendation_id: String,
    pub models: Vec<String>,
    pub accepted_at: String,
    pub source_ref: String,
    pub state: String,
    pub estimate: Option<SavingClaim>,
    pub measured: Option<SavingClaim>,
}

impl AcceptedChange {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "recommendation_id": self.recommendation_id, "models": self.models,
            "accepted_at": self.accepted_at, "source_ref": self.source_ref, "state": self.state,
            "estimate": self.estimate.as_ref().map(SavingClaim::to_json),
            "measured": self.measured.as_ref().map(SavingClaim::to_json),
        })
    }

    pub fn from_json(data: &Value) -> Result<AcceptedChange, String> {
        let claim = |key: &str| -> Result<Option<SavingClaim>, String> {
            match data.get(key) {
                Some(v) if crate::util::truthy(v) => SavingClaim::from_json(v).map(Some),
                _ => Ok(None),
            }
        };
        let text = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let state = data
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("accepted")
            .to_string();
        if !STATES.contains(&state.as_str()) {
            return Err(format!("unknown state '{state}'"));
        }
        Ok(AcceptedChange {
            id: data
                .get("id")
                .and_then(Value::as_str)
                .ok_or("id")?
                .to_string(),
            recommendation_id: data
                .get("recommendation_id")
                .and_then(Value::as_str)
                .ok_or("recommendation_id")?
                .to_string(),
            models: data
                .get("models")
                .and_then(Value::as_array)
                .map(|m| {
                    m.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            accepted_at: text("accepted_at"),
            source_ref: text("source_ref"),
            state,
            estimate: claim("estimate")?,
            measured: claim("measured")?,
        })
    }
}

/// In-memory ledger; [`load`] and [`save`] persist it in `state.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ledger {
    changes: IndexMap<String, AcceptedChange>,
}

impl Ledger {
    pub fn new(changes: Vec<AcceptedChange>) -> Self {
        Ledger {
            changes: changes.into_iter().map(|c| (c.id.clone(), c)).collect(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &AcceptedChange> {
        self.changes.values()
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub fn get(&self, id: &str) -> Result<&AcceptedChange, String> {
        self.changes
            .get(id)
            .ok_or_else(|| format!("no accepted change '{id}'"))
    }

    /// Record an accepted change with the estimate made at proposal time. A change whose evidence
    /// is unproven or failed cannot carry a saving claim.
    pub fn accept(
        &mut self,
        id: &str,
        recommendation_id: &str,
        models: Vec<String>,
        estimate: Option<SavingClaim>,
        evidence: &str,
        source_ref: &str,
        accepted_at: Option<&str>,
    ) -> Result<&AcceptedChange, String> {
        if self.changes.contains_key(id) {
            return Err(format!("change '{id}' is already accepted"));
        }
        if estimate.as_ref().is_some_and(|e| e.basis == "measured") {
            return Err("an estimate recorded at accept time cannot be measured".into());
        }
        if estimate.is_some() && BLOCKED_EVIDENCE.contains(&evidence) {
            return Err(format!(
                "a change with {evidence} evidence cannot carry a savings claim"
            ));
        }
        let change = AcceptedChange {
            id: id.into(),
            recommendation_id: recommendation_id.into(),
            models,
            accepted_at: accepted_at
                .map(str::to_string)
                .unwrap_or_else(crate::util::now_isoformat),
            source_ref: source_ref.into(),
            state: "accepted".into(),
            estimate,
            measured: None,
        };
        self.changes.insert(id.into(), change);
        Ok(&self.changes[id])
    }

    fn set_state(&mut self, id: &str, state: &str) -> Result<&AcceptedChange, String> {
        let change = self
            .changes
            .get_mut(id)
            .ok_or_else(|| format!("no accepted change '{id}'"))?;
        if change.state == "reverted" {
            return Err("a reverted change cannot change state".into());
        }
        change.state = state.into();
        Ok(&self.changes[id])
    }

    pub fn mark_deployed(&mut self, id: &str) -> Result<&AcceptedChange, String> {
        self.set_state(id, "deployed")
    }

    pub fn revert(&mut self, id: &str) -> Result<&AcceptedChange, String> {
        self.set_state(id, "reverted")
    }

    /// Attach measured before/after cost; only a deployed change qualifies.
    pub fn record_measurement(
        &mut self,
        id: &str,
        before: CostWindow,
        after: CostWindow,
        unit: &str,
        method: &str,
        caveats: Vec<String>,
    ) -> Result<&AcceptedChange, String> {
        let state = self.get(id)?.state.clone();
        if state != "deployed" {
            return Err("only a deployed change can be measured".into());
        }
        let claim = SavingClaim::new(
            "measured",
            unit,
            method,
            0.0,
            Some(before),
            Some(after),
            caveats,
        )?;
        let change = self.changes.get_mut(id).expect("checked above");
        change.measured = Some(claim);
        Ok(&self.changes[id])
    }

    /// The `validated` payload: validated savings from deployed, measured changes (at least
    /// `min_runs` runs each side), and pending estimates kept apart.
    pub fn summary(&self, unit: &str, min_runs: u64) -> Value {
        let mut validated = 0.0;
        let mut pending = 0.0;
        let mut accepted = 0;
        let mut validated_count = 0;
        let mut regressions = Vec::new();
        let mut other_units = Vec::new();
        for change in self.iter() {
            if change.state == "reverted" {
                continue;
            }
            accepted += 1;
            if let Some(m) = &change.measured {
                let runs_ok = m.before.as_ref().is_some_and(|b| b.n_runs >= min_runs)
                    && m.after.as_ref().is_some_and(|a| a.n_runs >= min_runs);
                if change.state == "deployed" && m.unit == unit && runs_ok {
                    validated += m.value;
                    validated_count += 1;
                    if m.value < 0.0 {
                        regressions.push(change.id.clone());
                    }
                    continue;
                }
            }
            let Some(estimate) = &change.estimate else {
                continue;
            };
            if estimate.unit != unit {
                other_units.push(change.id.clone());
                continue;
            }
            pending += estimate.value;
        }
        json!({
            "accepted_changes": accepted, "validated_savings": validated, "pending_estimates": pending,
            "unit": unit, "validated_changes": validated_count, "regressions": regressions,
            "other_units": other_units,
        })
    }

    pub fn to_json(&self) -> Value {
        Value::Array(self.iter().map(AcceptedChange::to_json).collect())
    }
}

/// The saved ledger (entries that no longer read are skipped).
pub fn load(ws: &Workspace) -> Ledger {
    let raw = ws.section(SECTION, json!([]));
    Ledger::new(
        raw.as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| AcceptedChange::from_json(item).ok())
            .collect(),
    )
}

/// Save the ledger, keeping the newest [`MAX_ENTRIES`].
pub fn save(ws: &Workspace, ledger: &Ledger) -> Result<(), String> {
    let items: Vec<Value> = ledger.iter().map(AcceptedChange::to_json).collect();
    let start = items.len().saturating_sub(MAX_ENTRIES);
    ws.set_section(SECTION, Value::Array(items[start..].to_vec()))
}
