//! Development-only access to the pinned GoogleSQL compliance fixtures.
//!
//! The GoogleSQL compliance tests (`googlesql/compliance/testdata/*.test` in
//! [google/googlesql](https://github.com/google/googlesql), Apache-2.0) give a query, the tables it
//! reads and the result Google's reference implementation returns. KumoSQL-Rust's type, evaluator and
//! translation scorers all read them through this crate so that they share one parser, one set of
//! case IDs, one manifest and one record of the historical splits.
//!
//! * [`pin`]: the upstream revision, path and licence.
//! * [`manifest`]: the recovered per-file SHA-256 manifest and the per-file historical splits.
//! * [`checkout`]: opening an explicit local checkout and refusing one whose files differ.
//! * [`fbtd`]: the file-based-test-driver block format (`==`, `--`, comments, escapes, options).
//! * [`case`]: cases, preparation blocks and fixture tables, with stable case IDs.
//! * [`types`] and [`value`]: the typed result text (`ARRAY<STRUCT<a INT64>>[known order:{1}]`).
//! * [`classify`]: explicit reasons a case is outside the BigQuery subset (never a silent drop).
//! * [`split`]: the three historical development/held-out assignments and their exposure history.
//! * [`inventory`]: counts by file, split and reason, and cross-split leakage checks.
//! * [`sample`]: the small offline sample checked in beside this crate.
//!
//! Nothing here reads the network or runs a system under test: values are built from the printed
//! fixture text only, so a scorer's inputs never depend on the engine it scores. Refreshing the
//! checkout is a separate, manual step (see the crate README).

pub mod case;
pub mod checkout;
pub mod classify;
pub mod fbtd;
pub mod inventory;
pub mod manifest;
pub mod pin;
pub mod sample;
mod sha1;
pub mod split;
pub mod types;
pub mod value;

pub use case::{parse_file, Case, CaseId, FixtureFile, FixtureTable, PrepareBlock};
pub use checkout::{load_checkout, Checkout, Corpus, Revision};
pub use classify::{Classification, Flag, Reason};
pub use inventory::Inventory;
pub use manifest::{HistoricalSplits, Manifest};
pub use split::{Scheme, Split};
pub use types::FixtureType;
pub use value::{Expected, RowSet, Value};
