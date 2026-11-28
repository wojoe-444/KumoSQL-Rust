use thiserror::Error;

/// Top-level error type shared across KumoSQL crates.
#[derive(Debug, Error)]
pub enum KumoError {
    #[error("parse error: {0}")]
    Parse(String),

    #[error("SQLX error: {0}")]
    Sqlx(String),

    #[error("pipeline load error: {0}")]
    PipelineLoad(String),

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("type error: {0}")]
    Type(String),

    #[error("evaluation error: {0}")]
    Eval(String),

    #[error("prover error: {0}")]
    Prover(String),

    #[error("BigQuery error: {0}")]
    BigQuery(String),

    #[error("git error: {0}")]
    Git(String),

    #[error("config/state error: {0}")]
    State(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, KumoError>;
