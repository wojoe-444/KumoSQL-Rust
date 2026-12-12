//! The historical development and held-out assignments.
//!
//! Each archived scorer chose its own split, always by file so that a file's tables, functions and
//! near-identical queries stay on one side. The three rules disagree about many files, so each Rust
//! scorer uses the scheme of the benchmark it ports and reports which one:
//!
//! | Scheme | Rule | Held-out files |
//! | --- | --- | ---: |
//! | [`Scheme::Types`] | `int(sha256(stem), 16) % 4 == 0` | 63 |
//! | [`Scheme::Conformance`] | `int(sha256("googlesql-conformance:" + stem), 16) % 4 == 0` | 85 |
//! | [`Scheme::ExpectedResults`] | `int(sha1(stem), 16) % 5 == 0` | 62 |
//!
//! `manifest/historical-splits.tsv` records the per-file result of each rule; the first two columns
//! were read from the archived fixtures, not recomputed, and a test checks that the rules reproduce
//! them.

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::sha1::sha1;

/// A development or held-out assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Dev,
    HeldOut,
}

impl Split {
    pub fn as_str(self) -> &'static str {
        match self {
            Split::Dev => "dev",
            Split::HeldOut => "heldout",
        }
    }

    /// Reads `dev` or `heldout` (the spelling of the archived fixtures).
    pub fn parse(text: &str) -> Option<Split> {
        match text {
            "dev" => Some(Split::Dev),
            "heldout" => Some(Split::HeldOut),
            _ => None,
        }
    }
}

/// Which historical benchmark's split to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    /// The type-inference benchmark (#305 ports it).
    Types,
    /// The reference-evaluator conformance benchmark (#306 ports it).
    Conformance,
    /// The BigQuery-to-DuckDB expected-results benchmark (#307 ports it).
    ExpectedResults,
}

/// What has been done with a scheme's held-out files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldOutStatus {
    /// Measured once after development froze; any later look makes it tuned on test.
    MeasuredOnce,
    /// Failures in the held-out files were examined and fixed; its score is no longer an unseen estimate.
    TunedOnTest,
}

/// One recorded event in a scheme's exposure history.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Exposure {
    pub date: &'static str,
    pub event: &'static str,
}

const TYPES_EXPOSURE: &[Exposure] = &[Exposure {
    date: "2026-10-05",
    event: "Python checker measured once on the held-out files after development froze: \
            3,299 of 4,647 BigQuery-typed columns exact, 0 wrong. Any later look makes the split tuned on test.",
}];

const CONFORMANCE_EXPOSURE: &[Exposure] = &[
    Exposure {
        date: "2026-10-05",
        event: "Python evaluator run once on the held-out files: 989 of 1,599 claimed cases exact, \
                577 unsupported, 30 mismatches, 3 unscored. This first run is the unseen estimate.",
    },
    Exposure {
        date: "2026-10-05",
        event: "The 30 held-out mismatches (BETWEEN with NaN, seconds equal to 60, GROUPING SETS key \
                matching) and the 3 unreadable results were fixed with the cases in view: tuned on test.",
    },
];

const EXPECTED_RESULTS_EXPOSURE: &[Exposure] = &[
    Exposure {
        date: "2026-10-04",
        event: "Baseline on the Python BigQuery-on-DuckDB layer: 97 wrong (52 development, 45 held-out).",
    },
    Exposure {
        date: "2026-10-04",
        event: "After fixes from the development files only, the held-out files had 38 wrong of 1,385 \
                supported: the unseen estimate.",
    },
    Exposure {
        date: "2026-10-04",
        event: "Those 38 were examined and fixed: tuned on test.",
    },
];

impl Scheme {
    pub const ALL: [Scheme; 3] = [Scheme::Types, Scheme::Conformance, Scheme::ExpectedResults];

    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Types => "types",
            Scheme::Conformance => "conformance",
            Scheme::ExpectedResults => "expected_results",
        }
    }

    /// The split of a file, by its stem (`numeric` for `numeric.test`).
    pub fn assign(self, stem: &str) -> Split {
        let held_out = match self {
            Scheme::Types => sha256_mod(stem.as_bytes(), 4) == 0,
            Scheme::Conformance => {
                let salted = format!("googlesql-conformance:{stem}");
                sha256_mod(salted.as_bytes(), 4) == 0
            }
            // 256 = 1 (mod 5), so a big-endian number is congruent to the sum of its bytes.
            Scheme::ExpectedResults => {
                sha1(stem.as_bytes())
                    .iter()
                    .map(|&b| u32::from(b))
                    .sum::<u32>()
                    % 5
                    == 0
            }
        };
        if held_out {
            Split::HeldOut
        } else {
            Split::Dev
        }
    }

    /// The rule as the archived tools wrote it.
    pub fn rule(self) -> &'static str {
        match self {
            Scheme::Types => "a file is held out when int(sha256(file stem), 16) % 4 == 0",
            Scheme::Conformance => {
                "a file is held out when int(sha256(\"googlesql-conformance:\" + file stem), 16) % 4 == 0"
            }
            Scheme::ExpectedResults => "a file is held out when int(sha1(file stem), 16) % 5 == 0",
        }
    }

    /// The archived page that documents the scheme.
    pub fn historical_doc(self) -> &'static str {
        match self {
            Scheme::Types => "docs/upstream/docs/evals/googlesql-types.md",
            Scheme::Conformance => "docs/upstream/docs/evals/googlesql-conformance.md",
            Scheme::ExpectedResults => "docs/upstream/docs/evals/googlesql-expected-results.md",
        }
    }

    /// The state of the held-out files for the historical (Python) implementation.
    ///
    /// The held-out files are public and were examined during the Python work, so a Rust port must
    /// not call a held-out score "unseen" for a scheme that is [`HeldOutStatus::TunedOnTest`], and
    /// must record any look at held-out results as tuned on test for the others.
    pub fn held_out_status(self) -> HeldOutStatus {
        match self {
            Scheme::Types => HeldOutStatus::MeasuredOnce,
            Scheme::Conformance | Scheme::ExpectedResults => HeldOutStatus::TunedOnTest,
        }
    }

    pub fn exposure(self) -> &'static [Exposure] {
        match self {
            Scheme::Types => TYPES_EXPOSURE,
            Scheme::Conformance => CONFORMANCE_EXPOSURE,
            Scheme::ExpectedResults => EXPECTED_RESULTS_EXPOSURE,
        }
    }
}

fn sha256_mod(data: &[u8], modulus: u8) -> u8 {
    // Only valid for moduli dividing 256: the number's residue is its last byte's residue.
    debug_assert!(256 % u32::from(modulus) == 0);
    let digest = Sha256::digest(data);
    digest[31] % modulus
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_deterministic_and_documented() {
        for scheme in Scheme::ALL {
            assert_eq!(scheme.assign("numeric"), scheme.assign("numeric"));
            assert!(scheme.rule().contains("held out"));
            assert!(!scheme.exposure().is_empty());
        }
    }
}
