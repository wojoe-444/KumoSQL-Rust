//! The adjudication ledger (`fixtures/adjudications.json`).
//!
//! Every scored disagreement — a crash, a wrong answer or an unsafe acceptance — is listed by case ID
//! and check with a minimized example and a verdict on who is right. A verdict that the disagreement is
//! not KumoSQL's fault (the expectation was a dialect's, or the hand-written expectation was wrong)
//! reclassifies the record; a verdict that KumoSQL is wrong keeps it a failure but marks it as known.
//! A failure without an entry fails the offline test, and so does an entry that matches nothing.

use serde::{Deserialize, Serialize};

use crate::report::{CheckRecord, Outcome};

/// A minimized reproduction: the smallest SQL and data that show the disagreement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Minimized {
    /// Tables, as DDL-like text or a reference to fixture tables.
    #[serde(default)]
    pub setup: String,
    pub sql: String,
    /// The independent expectation.
    pub expected: String,
    /// What KumoSQL returned.
    pub actual: String,
}

/// One ledger entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    /// The case IDs it covers (exact).
    pub cases: Vec<String>,
    /// The check (exact name, e.g. `expected` or `rewrite_exec:subquery`).
    pub check: String,
    /// The outcome as scored before adjudication.
    pub outcome: Outcome,
    /// `kumosql_bug`, `dialect_difference`, `expectation_error`, ...
    pub verdict: String,
    /// The outcome to report instead, when the disagreement is not a KumoSQL failure.
    #[serde(default)]
    pub reclassify: Option<Outcome>,
    pub minimized: Minimized,
    pub explanation: String,
    /// A tracking issue, when one exists.
    #[serde(default)]
    pub issue: Option<String>,
}

/// The whole ledger.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub about: String,
    pub entries: Vec<Entry>,
}

impl Ledger {
    pub fn load() -> Result<Ledger, String> {
        let path = crate::manifest::fixtures_dir().join("adjudications.json");
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn find(&self, record: &CheckRecord) -> Option<&Entry> {
        self.entries.iter().find(|e| {
            e.check == record.check && e.outcome == record.outcome && e.cases.contains(&record.case)
        })
    }

    /// Mark `record` with the entry that covers it and apply its reclassification.
    pub fn apply(&self, record: &mut CheckRecord) {
        if let Some(entry) = self.find(record) {
            record.adjudication = Some(entry.id.clone());
            if let Some(outcome) = entry.reclassify {
                record.outcome = outcome;
            }
        }
    }

    /// (entry, case) pairs that no record of `records` matched.
    pub fn stale<'a>(&'a self, records: &[CheckRecord]) -> Vec<(&'a str, &'a str)> {
        let mut out = Vec::new();
        for e in &self.entries {
            for case in &e.cases {
                let hit = records.iter().any(|r| {
                    &r.case == case
                        && r.check == e.check
                        && r.adjudication.as_deref() == Some(&e.id)
                });
                if !hit {
                    out.push((e.id.as_str(), case.as_str()));
                }
            }
        }
        out
    }
}
