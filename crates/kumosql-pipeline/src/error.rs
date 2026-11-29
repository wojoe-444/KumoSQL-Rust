//! Errors of the pipeline crate.
//!
//! Messages describe what kind of failure happened and where. They never echo file contents or SQL
//! text: a project's SQL may be confidential, and an error is often shown or logged far from it.

use thiserror::Error;

/// Every failure a pipeline function can return.
#[derive(Debug, Error)]
pub enum PipelineError {
    /// The whole input is unusable (a missing root, compiled-graph JSON that is not an object).
    #[error("pipeline load error: {0}")]
    Load(String),

    /// A file or folder could not be read.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A JSON document could not be read.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// A YAML document could not be read.
    #[error("YAML error: {0}")]
    Yaml(String),

    /// A git command failed or a remote/branch was refused.
    #[error("git error: {0}")]
    Git(String),

    /// A boundary file cannot be used.
    #[error("boundary error: {0}")]
    Boundary(String),
    /// More than one warehouse table matches a short report-impact target.
    #[error("ambiguous report-impact table {reference:?}; use one of {candidates:?}")]
    AmbiguousReportTable {
        reference: String,
        candidates: Vec<String>,
    },

    /// An argument was out of range or malformed (an unknown change kind, a bad threshold).
    #[error("invalid input: {0}")]
    Invalid(String),

    /// A path was refused (traversal, a drive prefix, a reserved Windows name).
    #[error("invalid path: {0}")]
    Path(String),
}

impl From<kumosql_core::KumoError> for PipelineError {
    fn from(error: kumosql_core::KumoError) -> Self {
        match error {
            kumosql_core::KumoError::InvalidPath(message) => PipelineError::Path(message),
            kumosql_core::KumoError::Io(e) => PipelineError::Io(e),
            kumosql_core::KumoError::Json(e) => PipelineError::Json(e),
            kumosql_core::KumoError::Git(message) => PipelineError::Git(message),
            other => PipelineError::Load(other.to_string()),
        }
    }
}

impl From<serde_yaml::Error> for PipelineError {
    fn from(error: serde_yaml::Error) -> Self {
        PipelineError::Yaml(error.to_string())
    }
}

/// The crate's result type.
pub type Result<T> = std::result::Result<T, PipelineError>;
