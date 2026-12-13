//! Scoring the reference evaluator against the GoogleSQL compliance tests (issue #306).
//!
//! * [`convert`]: printed fixture values and types to evaluator values and types, independently
//!   of the evaluator.
//! * [`compare`]: typed comparison with explicit order, NULL, NaN and FLOAT64 rules.
//! * [`score`]: runs one case or a whole corpus, with a time limit, and classifies the outcome.
//! * [`report`]: summaries by split, family and overlap label, and the wrong answers.
//! * [`baseline`]: the checked-in record that a run must reproduce.
//!
//! See `docs/googlesql-conformance.md`.

#![allow(dead_code)]

pub mod baseline;
pub mod compare;
pub mod convert;
pub mod report;
pub mod score;
