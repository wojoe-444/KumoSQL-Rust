//! Acknowledged differences: crosswalk `differs` entries that pair two metric columns.

use chrono::NaiveDate;
use serde::Serialize;

use kumosql_pipeline::Pipeline;

use super::{MetricConsistencyOptions, MetricId, PairAcknowledgement};
use crate::equivalences::Equivalence;

/// Whether an acknowledgement still counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AckState {
    Fresh,
    /// Older than the maximum age (or undated while a maximum age is set): reported, and the pair
    /// stays divergent.
    Stale,
}

/// A stale acknowledgement of a pair that currently differs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StaleAcknowledgement {
    pub a: MetricId,
    pub b: MetricId,
    pub explanation: Option<String>,
    pub verified_at: Option<String>,
    pub age_days: Option<i64>,
    pub max_age_days: Option<u32>,
    /// `older_than_max_age` or `no_verified_at`.
    pub reason: &'static str,
}

/// An acknowledgement naming a column that is no longer an output column of its model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrphanedAcknowledgement {
    pub left: String,
    pub right: String,
    pub left_column: String,
    pub right_column: String,
    /// `column_not_found`.
    pub problem: &'static str,
    pub detail: String,
    pub explanation: Option<String>,
    pub verified_at: Option<String>,
}

/// What the crosswalk contributed to a report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AcknowledgementReport {
    /// The date acknowledgements were aged at.
    pub as_of: String,
    pub max_age_days: Option<u32>,
    /// `differs` entries read.
    pub entries: usize,
    /// Pairs of clusters that a crosswalk entry covers (fresh or stale).
    pub covered_pairs: usize,
    pub stale: Vec<StaleAcknowledgement>,
    pub orphaned: Vec<OrphanedAcknowledgement>,
}

pub(super) fn parse_date(text: &str) -> Option<NaiveDate> {
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    if !shaped {
        return None;
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

struct Entry {
    left: String,
    right: String,
    /// Column pairs with both sides named.
    pairs: Vec<(String, String)>,
    explanation: Option<String>,
    evidence: Option<String>,
    verified_at: Option<String>,
}

pub(super) struct Acknowledgements<'a> {
    pipeline: &'a Pipeline,
    entries: Vec<Entry>,
    as_of: NaiveDate,
    max_age_days: Option<u32>,
}

impl<'a> Acknowledgements<'a> {
    pub(super) fn new(
        pipeline: &'a Pipeline,
        saved: &[Equivalence],
        options: &MetricConsistencyOptions<'_>,
    ) -> Self {
        let as_of = options
            .as_of
            .as_deref()
            .and_then(parse_date)
            .unwrap_or_else(|| chrono::Utc::now().date_naive());
        let entries = saved
            .iter()
            .filter(|e| e.status == "differs")
            .filter_map(|e| {
                Some(Entry {
                    left: e.left.clone()?,
                    right: e.right.clone()?,
                    pairs: e
                        .columns
                        .iter()
                        .filter_map(|(a, b)| Some((a.clone()?, b.clone()?)))
                        .collect(),
                    explanation: e.explanation.clone(),
                    evidence: e.evidence.clone(),
                    verified_at: e.verified_at.clone(),
                })
            })
            .collect();
        Acknowledgements {
            pipeline,
            entries,
            as_of,
            max_age_days: options.max_age_days,
        }
    }

    /// Whether an entry's table names the metric's model (a model by its key or by a name that
    /// resolves to exactly it) or, for a BI field, its `asset/container`.
    fn names(&self, table: &str, id: &MetricId) -> bool {
        match id {
            MetricId::Column { model, .. } => {
                table.eq_ignore_ascii_case(model)
                    || self
                        .pipeline
                        .resolve(table)
                        .is_some_and(|key| key.eq_ignore_ascii_case(model))
            }
            MetricId::External { .. } => table.eq_ignore_ascii_case(&id.container()),
        }
    }

    fn column(id: &MetricId) -> String {
        match id {
            MetricId::Column { column, .. } => column.to_lowercase(),
            MetricId::External { field, .. } => field.to_lowercase(),
        }
    }

    /// The acknowledgement of the pair `x`, `y`: a fresh entry when there is one, else a stale one.
    pub(super) fn find(&self, x: &MetricId, y: &MetricId) -> Option<PairAcknowledgement> {
        let (cx, cy) = (Self::column(x), Self::column(y));
        let mut stale = None;
        for entry in &self.entries {
            let hit = entry.pairs.iter().any(|(lc, rc)| {
                (self.names(&entry.left, x)
                    && self.names(&entry.right, y)
                    && *lc == cx
                    && *rc == cy)
                    || (self.names(&entry.left, y)
                        && self.names(&entry.right, x)
                        && *lc == cy
                        && *rc == cx)
            });
            if !hit {
                continue;
            }
            let found = self.state(entry);
            if found.state == AckState::Fresh {
                return Some(found);
            }
            stale.get_or_insert(found);
        }
        stale
    }

    fn state(&self, entry: &Entry) -> PairAcknowledgement {
        let verified = entry.verified_at.as_deref().and_then(parse_date);
        let age_days = verified.map(|d| (self.as_of - d).num_days());
        let stale_reason = match (self.max_age_days, age_days) {
            (None, _) => None,
            (Some(_), None) => Some("no_verified_at"),
            (Some(max), Some(age)) if age > i64::from(max) => Some("older_than_max_age"),
            _ => None,
        };
        PairAcknowledgement {
            state: if stale_reason.is_some() {
                AckState::Stale
            } else {
                AckState::Fresh
            },
            explanation: entry.explanation.clone(),
            evidence: entry.evidence.clone(),
            verified_at: entry.verified_at.clone(),
            age_days,
            max_age_days: self.max_age_days,
            stale_reason,
        }
    }

    /// The report: the stale acknowledgements found while building the clusters, and the entries
    /// between two models of the project that name a column the model no longer has.
    pub(super) fn report(
        &self,
        pipeline: &Pipeline,
        stale: Vec<StaleAcknowledgement>,
        covered_pairs: usize,
    ) -> AcknowledgementReport {
        let resolve = |name: &str| {
            pipeline
                .resolve(name)
                .filter(|k| pipeline.models.contains_key(k))
        };
        let mut orphaned = Vec::new();
        for entry in &self.entries {
            let (Some(left), Some(right)) = (resolve(&entry.left), resolve(&entry.right)) else {
                continue;
            };
            let columns = |key: &str| -> Vec<String> {
                pipeline
                    .output_columns(key)
                    .into_iter()
                    .map(|c| c.to_lowercase())
                    .collect()
            };
            let (left_columns, right_columns) = (columns(&left), columns(&right));
            for (lc, rc) in &entry.pairs {
                let missing = if !left_columns.contains(lc) {
                    Some((lc, &left))
                } else if !right_columns.contains(rc) {
                    Some((rc, &right))
                } else {
                    None
                };
                if let Some((column, model)) = missing {
                    orphaned.push(OrphanedAcknowledgement {
                        left: entry.left.clone(),
                        right: entry.right.clone(),
                        left_column: lc.clone(),
                        right_column: rc.clone(),
                        problem: "column_not_found",
                        detail: format!("`{column}` is not an output column of model {model}"),
                        explanation: entry.explanation.clone(),
                        verified_at: entry.verified_at.clone(),
                    });
                }
            }
        }
        orphaned.sort_by(|a, b| {
            (&a.left, &a.right, &a.left_column, &a.right_column).cmp(&(
                &b.left,
                &b.right,
                &b.left_column,
                &b.right_column,
            ))
        });
        AcknowledgementReport {
            as_of: self.as_of.format("%Y-%m-%d").to_string(),
            max_age_days: self.max_age_days,
            entries: self.entries.len(),
            covered_pairs,
            stale,
            orphaned,
        }
    }
}

/// Today's date as `YYYY-MM-DD`: the date acknowledgements are aged at and recorded with when
/// nobody names another.
pub fn todays_date() -> String {
    chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// The folder the crosswalk is read from and written to by default: the KumoSQL data folder
/// (`KUMOSQL_HOME`, else the platform's).
pub fn default_crosswalk_dir() -> std::path::PathBuf {
    kumosql_core::paths::data_dir()
}

/// What `acknowledge_difference` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcknowledgementRequest {
    /// The two tables (model keys) and the one column pair that differs.
    pub left: String,
    pub right: String,
    pub left_column: String,
    pub right_column: String,
    /// The known-difference rule that explains it.
    pub explanation: String,
    pub evidence: Option<String>,
    /// `YYYY-MM-DD`.
    pub verified_at: String,
    /// Replace an existing entry for exactly this column pair of these two tables (its date and
    /// text are renewed). Without it, an existing entry is an error.
    pub renew: bool,
}

/// What `acknowledge_difference` did.
#[derive(Debug, Clone, PartialEq)]
pub struct AcknowledgementRecord {
    /// The entry as saved, in the store's own JSON.
    pub entry: serde_json::Value,
    /// An older entry for the same pair was replaced.
    pub replaced: bool,
    /// The file written.
    pub file: &'static str,
}

/// Record an intended difference as a crosswalk `differs` entry in the folder `dir`: the same
/// entry `kumosql equivalence add LEFT RIGHT lcol=rcol --status differs --explanation ...` writes,
/// by the same code ([`crate::equivalences::add`]), so its checks (a name, a length, no
/// contradiction with a saved entry) apply. The write is refused, like every write to the user's
/// real data folder, unless the process is a KumoSQL command or has opted in
/// ([`kumosql_core::state::allow_writes`]).
pub fn acknowledge_difference(
    dir: &std::path::Path,
    request: &AcknowledgementRequest,
) -> Result<AcknowledgementRecord, crate::equivalences::EquivalenceError> {
    use crate::equivalences::{self, EquivalenceError, CROSSWALK_FILE};
    kumosql_core::state::require_writes_at(&dir.join(CROSSWALK_FILE), "the crosswalk")
        .map_err(|e| EquivalenceError(e.to_string()))?;
    let item = serde_json::json!({
        "left": request.left,
        "right": request.right,
        "columns": [[request.left_column, request.right_column]],
        "whole": false,
        "status": "differs",
        "explanation": request.explanation,
        "evidence": request.evidence,
        "verified_at": request.verified_at,
    });
    // Validate before anything is removed.
    let wanted = equivalences::parse(&item)?;
    let mut removed: Vec<equivalences::Equivalence> = Vec::new();
    if request.renew {
        let same_pair = |old: &equivalences::Equivalence| {
            old.status == "differs"
                && ((old.left == wanted.left
                    && old.right == wanted.right
                    && old.columns == wanted.columns)
                    || (old.left == wanted.right
                        && old.right == wanted.left
                        && old.columns
                            == wanted
                                .columns
                                .iter()
                                .map(|(a, b)| (b.clone(), a.clone()))
                                .collect::<Vec<_>>()))
        };
        for old in equivalences::load_all(dir).into_iter().filter(&same_pair) {
            if equivalences::remove_entry(dir, &old.to_json())? {
                removed.push(old);
            }
        }
    }
    let saved = match equivalences::add(dir, &item) {
        Ok(saved) => saved,
        Err(error) => {
            // Put the replaced entries back: nothing is lost when the new one is refused.
            for old in &removed {
                let _ = equivalences::add(dir, &old.to_json());
            }
            return Err(error);
        }
    };
    Ok(AcknowledgementRecord {
        entry: saved.to_json(),
        replaced: !removed.is_empty(),
        file: CROSSWALK_FILE,
    })
}
