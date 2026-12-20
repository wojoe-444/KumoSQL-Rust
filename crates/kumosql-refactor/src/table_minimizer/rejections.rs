//! Why the search rejected its candidate moves, counted over every move it checked.
//!
//! A rejected move carries free text (`rejected_moves[].why`), kept as a short list of samples. The
//! counts here use a stable code per distinct reason instead, so they hold no SQL, name or data and
//! compare across runs. [`Rejections`] lists them most frequent first, then by code, so equal inputs
//! give equal output.

use std::collections::BTreeMap;

use kumosql_prover::admission::{Admission, AdmissionCode};
use serde::{Deserialize, Serialize};

/// Why one candidate was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RejectionCode {
    /// A table's SQL passed the size cap (see [`super::MinimizeOptions::max_sql_bytes`]).
    SqlTooLarge,
    /// A protected table no longer exists.
    TableMissing,
    /// A protected table reads a table that no longer exists.
    ReadsMissingTable,
    /// Table names that differ only by case would need an unverified resolution assumption.
    AmbiguousNames,
    /// A protected table's output columns are not known to be the same.
    OutputColumnsChanged,
    /// A WITH table would hide the table of that name.
    NameCaptured,
    /// The SQL of a table could not be expanded into one query to prove.
    CouldNotExpand,
    /// The proof was not found or not admitted; the code is the admission's.
    Proof(AdmissionCode),
    /// Counted by an earlier version of a saved state that kept no reason.
    Unclassified,
}

impl RejectionCode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            RejectionCode::SqlTooLarge => "sql_too_large",
            RejectionCode::TableMissing => "table_missing",
            RejectionCode::ReadsMissingTable => "reads_missing_table",
            RejectionCode::AmbiguousNames => "ambiguous_names",
            RejectionCode::OutputColumnsChanged => "output_columns_changed",
            RejectionCode::NameCaptured => "name_captured",
            RejectionCode::CouldNotExpand => "could_not_expand",
            RejectionCode::Unclassified => "unclassified",
            RejectionCode::Proof(code) => match code {
                AdmissionCode::Unchanged => "proof_unchanged",
                AdmissionCode::Proven => "proof_proven",
                AdmissionCode::AuthorizedPremise => "proof_authorized_premise",
                AdmissionCode::Witness => "proof_witness",
                AdmissionCode::ExternalPremise => "proof_external_premise",
                AdmissionCode::UnmetCondition => "proof_unmet_condition",
                AdmissionCode::OutOfScope => "proof_out_of_scope",
                AdmissionCode::Unsupported => "proof_unsupported",
                AdmissionCode::TimedOut => "proof_timed_out",
                AdmissionCode::Inconclusive => "proof_inconclusive",
                AdmissionCode::Refused => "proof_refused",
            },
        }
    }
}

const ADMISSION_CODES: [AdmissionCode; 11] = [
    AdmissionCode::Unchanged,
    AdmissionCode::Proven,
    AdmissionCode::AuthorizedPremise,
    AdmissionCode::Witness,
    AdmissionCode::ExternalPremise,
    AdmissionCode::UnmetCondition,
    AdmissionCode::OutOfScope,
    AdmissionCode::Unsupported,
    AdmissionCode::TimedOut,
    AdmissionCode::Inconclusive,
    AdmissionCode::Refused,
];

/// Every code a rejection can carry, for a reader that validates the `rejections` of a report.
pub fn rejection_codes() -> Vec<&'static str> {
    let mut codes = vec![
        RejectionCode::SqlTooLarge,
        RejectionCode::TableMissing,
        RejectionCode::ReadsMissingTable,
        RejectionCode::AmbiguousNames,
        RejectionCode::OutputColumnsChanged,
        RejectionCode::NameCaptured,
        RejectionCode::CouldNotExpand,
        RejectionCode::Unclassified,
    ]
    .into_iter()
    .map(RejectionCode::as_str)
    .collect::<Vec<_>>();
    codes.extend(
        ADMISSION_CODES
            .into_iter()
            .map(|c| RejectionCode::Proof(c).as_str()),
    );
    codes
}

/// The reason text of a table that grew past the size cap.
pub(super) const GREW_TOO_LARGE: &str = "the SQL grew too large";
/// The reason text of a table that could not be expanded.
pub(super) const COULD_NOT_EXPAND: &str = "could not expand";

/// The code of a proof that failed: the size and expansion refusals are named, every other refusal
/// takes the admission's own code.
pub(super) fn classify_proof(admission: &Admission) -> RejectionCode {
    match admission.reasons.first() {
        Some(r) if r.detail == GREW_TOO_LARGE => RejectionCode::SqlTooLarge,
        Some(r) if r.detail == COULD_NOT_EXPAND => RejectionCode::CouldNotExpand,
        Some(r) => RejectionCode::Proof(r.code),
        None => RejectionCode::Proof(AdmissionCode::Refused),
    }
}

/// One reason and how many rejected moves had it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectionCount {
    /// A stable code, for example `sql_too_large` or `proof_witness`.
    pub code: String,
    pub count: usize,
}

/// Every rejected move of a search, by reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejections {
    /// The rejected moves: equals the sum of the counts.
    pub total: usize,
    /// Most frequent first, then by code.
    pub by_reason: Vec<RejectionCount>,
}

impl Rejections {
    /// Order `counts` (code -> moves).
    pub fn from_counts(counts: &BTreeMap<String, usize>) -> Rejections {
        let mut by_reason: Vec<RejectionCount> = counts
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(code, count)| RejectionCount {
                code: code.clone(),
                count: *count,
            })
            .collect();
        by_reason.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.code.cmp(&b.code)));
        Rejections {
            total: by_reason.iter().map(|r| r.count).sum(),
            by_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_sort_by_count_then_code() {
        let counts: BTreeMap<String, usize> = [
            ("proof_witness".to_string(), 2),
            ("sql_too_large".to_string(), 5),
            ("name_captured".to_string(), 2),
            ("table_missing".to_string(), 0),
        ]
        .into();
        let r = Rejections::from_counts(&counts);
        let codes: Vec<&str> = r.by_reason.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(codes, ["sql_too_large", "name_captured", "proof_witness"]);
        assert_eq!(r.total, 9);
    }

    #[test]
    fn every_code_is_distinct_and_lower_snake_case() {
        let codes = rejection_codes();
        let unique: std::collections::BTreeSet<&str> = codes.iter().copied().collect();
        assert_eq!(unique.len(), codes.len());
        assert!(codes
            .iter()
            .all(|c| c.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_')));
        // the match in `as_str` is exhaustive, so a new admission code must be listed above
        let listed: std::collections::HashSet<AdmissionCode> =
            ADMISSION_CODES.into_iter().collect();
        assert_eq!(listed.len(), ADMISSION_CODES.len());
    }
}
