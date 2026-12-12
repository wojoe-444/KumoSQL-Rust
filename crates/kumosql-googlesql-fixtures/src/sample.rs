//! The offline sample: whole upstream files, unmodified, checked in beside this crate.
//!
//! The files were chosen because each is in the development split of all three historical schemes
//! and together they cover preparation tables, NULLs, nested arrays and structs, duplicate rows in
//! unknown order, NaN and infinities, empty results, expected errors, a nondeterministic result, a
//! file-wide time zone, query parameters, a mixed-case option keyword and protos. Each file's
//! SHA-256 is in the historical manifest, so the sample is verified the same way as a checkout.
//! Licence: Apache-2.0 (`fixtures/sample/LICENSE`); provenance in `fixtures/sample/NOTICE`.

use std::path::PathBuf;

use crate::case::{parse_file, FixtureFile};
use crate::checkout::{read_subset, CheckoutError};
use crate::manifest::Manifest;

/// The sample's files, in name order.
pub const SAMPLE_FILES: &[&str] = &[
    "analytic_rank.test",
    "array_of_arrays.test",
    "concat_function.test",
    "default_timezone_ist.test",
    "is_unknown.test",
    "misc.test",
    "nulliferror.test",
    "numeric.test",
    "proto_extensions.test",
    "unnest_queries.test",
];

/// Where the sample lives.
pub fn sample_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("sample")
}

/// Reads, verifies and parses the sample. Fails when a file is missing, extra or changed.
pub fn load_sample() -> Result<Vec<FixtureFile>, CheckoutError> {
    let files = read_subset(&sample_dir(), &Manifest::historical())?;
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    if names != SAMPLE_FILES {
        let missing = SAMPLE_FILES
            .iter()
            .filter(|f| !names.contains(f))
            .map(|f| crate::checkout::Mismatch::Missing {
                file: f.to_string(),
            })
            .collect();
        return Err(CheckoutError::Mismatch(missing));
    }
    files
        .into_iter()
        .map(|(name, text)| {
            parse_file(&name, &text).map_err(|error| CheckoutError::Format { file: name, error })
        })
        .collect()
}
