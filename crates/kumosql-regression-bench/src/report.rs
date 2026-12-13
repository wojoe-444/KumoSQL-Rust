//! Check records, outcomes and the counts the benchmark publishes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The source families, scored apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    /// Public Dataform projects (SQLX).
    Dataform,
    /// Public BigQuery SQL files that are not Dataform.
    BigquerySql,
    /// Engine test suites (SQLite SQLLogicTest), executed in memory.
    Engine,
    /// Synthetic BigQuery edge cases or explicitly supplied local cases, executed in memory.
    BqEdge,
    /// BigQuery Utils UDF unit tests, whose expected values BigQuery computes.
    BqUdf,
}

impl Family {
    pub const ALL: [Family; 5] = [
        Family::Dataform,
        Family::BigquerySql,
        Family::Engine,
        Family::BqEdge,
        Family::BqUdf,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Family::Dataform => "dataform",
            Family::BigquerySql => "bigquery_sql",
            Family::Engine => "engine",
            Family::BqEdge => "bq_edge",
            Family::BqUdf => "bq_udf",
        }
    }

    pub fn parse(name: &str) -> Option<Family> {
        Family::ALL.into_iter().find(|f| f.name() == name)
    }
}

/// Development or held-out. See [`crate::split`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Dev,
    HeldOut,
}

impl Split {
    pub fn name(self) -> &'static str {
        match self {
            Split::Dev => "dev",
            Split::HeldOut => "held_out",
        }
    }
}

/// What kind of evidence a check is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// A property of text or trees: parsing, reparsing, preserved names, graph edges, column names.
    Structural,
    /// Both sides were run by the in-memory evaluator on the fixture's data and compared.
    Executed,
    /// KumoSQL's own verifier accepted or declined a rewrite; nothing was run.
    Proof,
}

/// The result of one check. Failures are [`Outcome::Crash`], [`Outcome::Wrong`] and
/// [`Outcome::UnsafeAcceptance`]; every one must be adjudicated (see [`crate::adjudication`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The check held.
    Pass,
    /// A rewrite changed the text, KumoSQL trusted it, and the check of the change held.
    Handled,
    /// A rewrite left the text unchanged, or changed it without trusting the change.
    Declined,
    /// Outside the benchmark's scope by an explicit rule (the detail names it).
    Excluded,
    /// The input is not GoogleSQL by provenance (an engine suite's dialect) and KumoSQL rejects or reads
    /// it differently. Not a KumoSQL failure.
    ForeignDialect,
    /// The input is valid by provenance (it ran on BigQuery or Dataform) or in scope, and KumoSQL declines
    /// to read, type, trace or evaluate it.
    Unsupported,
    /// KumoSQL panicked.
    Crash,
    /// KumoSQL returned an answer that disagrees with the independent expectation.
    Wrong,
    /// KumoSQL trusted a rewrite whose executed result, or a structural invariant, differs.
    UnsafeAcceptance,
}

impl Outcome {
    pub const ALL: [Outcome; 9] = [
        Outcome::Pass,
        Outcome::Handled,
        Outcome::Declined,
        Outcome::Excluded,
        Outcome::ForeignDialect,
        Outcome::Unsupported,
        Outcome::Crash,
        Outcome::Wrong,
        Outcome::UnsafeAcceptance,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Handled => "handled",
            Outcome::Declined => "declined",
            Outcome::Excluded => "excluded",
            Outcome::ForeignDialect => "foreign_dialect",
            Outcome::Unsupported => "unsupported",
            Outcome::Crash => "crash",
            Outcome::Wrong => "wrong",
            Outcome::UnsafeAcceptance => "unsafe_acceptance",
        }
    }

    pub fn parse(name: &str) -> Option<Outcome> {
        Outcome::ALL.into_iter().find(|o| o.name() == name)
    }

    /// A correctness failure: must be zero or adjudicated.
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            Outcome::Crash | Outcome::Wrong | Outcome::UnsafeAcceptance
        )
    }
}

/// One check of one case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckRecord {
    /// The case ID, `<family>:<source>:<locator>`.
    pub case: String,
    pub family: Family,
    pub split: Split,
    /// The check's name (`parse`, `format_reparse`, `types`, `refs`, `columns`, `rewrite`,
    /// `expected`, `rewrite_exec:<variant>`, ...).
    pub check: String,
    pub evidence: Evidence,
    pub outcome: Outcome,
    /// Why, in a line. Never the case's data.
    pub detail: String,
    /// For a rewrite that changed the text: `layout` (only whitespace, comments or keyword case) or
    /// `semantic`. Counted apart, so a run that only reformats is not mistaken for rewrite coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// The ledger entry that adjudicated a failure or reclassified it, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjudication: Option<String>,
}

/// Counts: family -> split -> check -> outcome -> n.
pub type Counts = BTreeMap<String, BTreeMap<String, BTreeMap<String, BTreeMap<String, usize>>>>;

/// Every record of a run, in case order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub records: Vec<CheckRecord>,
}

impl Report {
    /// Counts by family, split, check family (the part of the name before `:`) and outcome.
    pub fn counts(&self) -> Counts {
        let mut counts = Counts::new();
        for r in &self.records {
            let check = r.check.split(':').next().unwrap_or(&r.check).to_string();
            let outcome = match (&r.change, r.outcome) {
                (
                    Some(change),
                    Outcome::Handled | Outcome::Declined | Outcome::UnsafeAcceptance,
                ) => {
                    format!("{} ({change})", r.outcome.name())
                }
                _ => r.outcome.name().to_string(),
            };
            *counts
                .entry(r.family.name().into())
                .or_default()
                .entry(r.split.name().into())
                .or_default()
                .entry(check)
                .or_default()
                .entry(outcome)
                .or_default() += 1;
        }
        counts
    }

    /// Distinct cases by family and split.
    pub fn case_counts(&self) -> BTreeMap<String, BTreeMap<String, usize>> {
        let mut seen: BTreeMap<(Family, Split), std::collections::BTreeSet<&str>> = BTreeMap::new();
        for r in &self.records {
            seen.entry((r.family, r.split)).or_default().insert(&r.case);
        }
        let mut out: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for ((family, split), cases) in seen {
            out.entry(family.name().into())
                .or_default()
                .insert(split.name().into(), cases.len());
        }
        out
    }

    /// Failures no ledger entry covers.
    pub fn unadjudicated_failures(&self) -> Vec<&CheckRecord> {
        self.records
            .iter()
            .filter(|r| r.outcome.is_failure() && r.adjudication.is_none())
            .collect()
    }

    /// A plain-text table of the counts, for people.
    pub fn summary_text(&self) -> String {
        let mut out = String::new();
        let cases = self.case_counts();
        for (family, splits) in self.counts() {
            for (split, checks) in splits {
                let n = cases
                    .get(&family)
                    .and_then(|s| s.get(&split))
                    .copied()
                    .unwrap_or(0);
                out.push_str(&format!("{family} / {split}: {n} cases\n"));
                for (check, outcomes) in checks {
                    let parts: Vec<String> =
                        outcomes.iter().map(|(o, n)| format!("{o} {n}")).collect();
                    out.push_str(&format!("  {check:<16} {}\n", parts.join(", ")));
                }
            }
        }
        out
    }
}
