//! The three ways an evaluation can end without a result.

use thiserror::Error;

/// Why an evaluation produced no rows.
///
/// * [`EvalFailure::Unsupported`]: the evaluator does not implement the construct, or cannot be sure how
///   BigQuery reads it. Never a verdict about the query: the caller falls back to another engine.
/// * [`EvalFailure::AnalysisError`]: BigQuery rejects the query before running it (a type error, an unknown
///   name, a misplaced aggregate).
/// * [`EvalFailure::RuntimeError`]: BigQuery fails while running the query on this data (division by zero,
///   INT64 overflow, an out-of-bounds `OFFSET`, an invalid `CAST`, a scalar subquery with several rows).
///   `SAFE.` calls and `SAFE_CAST` turn errors from the operation into `NULL`. Errors in arguments
///   still propagate. Explicit error handlers such as `IFERROR` may also catch runtime errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EvalFailure {
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("analysis error: {0}")]
    AnalysisError(String),
    #[error("runtime error: {0}")]
    RuntimeError(String),
}

impl EvalFailure {
    /// The message without the kind.
    pub fn message(&self) -> &str {
        match self {
            EvalFailure::Unsupported(m)
            | EvalFailure::AnalysisError(m)
            | EvalFailure::RuntimeError(m) => m,
        }
    }

    pub fn is_unsupported(&self) -> bool {
        matches!(self, EvalFailure::Unsupported(_))
    }

    pub fn is_analysis_error(&self) -> bool {
        matches!(self, EvalFailure::AnalysisError(_))
    }

    pub fn is_runtime_error(&self) -> bool {
        matches!(self, EvalFailure::RuntimeError(_))
    }

    /// BigQuery's error code for the failure (`None` for `Unsupported`, which is no verdict).
    pub fn code(&self) -> Option<&'static str> {
        match self {
            EvalFailure::Unsupported(_) => None,
            EvalFailure::AnalysisError(_) => Some("invalid_argument"),
            EvalFailure::RuntimeError(_) => Some("out_of_range"),
        }
    }

    /// The failure as a `kumosql_core::KumoError::Eval`.
    pub fn into_kumo(self) -> kumosql_core::KumoError {
        kumosql_core::KumoError::Eval(self.to_string())
    }
}

/// Marks a runtime error raised while evaluating an argument of a `SAFE.` call: the failure belongs to the argument
/// and must propagate through the call (see `functions::safe_wrap`).
pub(crate) const ARG_MARK: &str = "\u{0}arg\u{0}";

pub(crate) fn unsup(what: impl Into<String>) -> EvalFailure {
    EvalFailure::Unsupported(what.into())
}

pub(crate) fn anal(what: impl Into<String>) -> EvalFailure {
    EvalFailure::AnalysisError(what.into())
}

pub(crate) fn rt(what: impl Into<String>) -> EvalFailure {
    // Only fresh messages enter here. ERROR(expr) can supply any string,
    // including our argument marker. Double a leading NUL so a fresh
    // message can never begin with ARG_MARK, even after nested guards.
    let mut text = what.into();
    if text.starts_with('\0') {
        text.insert(0, '\0');
    }
    EvalFailure::RuntimeError(text)
}

/// Decode once, either when exposing the failure or when converting
/// it into a different error kind. Never interpret the decoded payload.
pub(crate) fn runtime_text(mut text: &str) -> &str {
    while let Some(rest) = text.strip_prefix(ARG_MARK) {
        text = rest;
    }
    if text.starts_with("\0\0") {
        &text[1..]
    } else {
        text
    }
}

pub type EvalResultOf<T> = Result<T, EvalFailure>;
