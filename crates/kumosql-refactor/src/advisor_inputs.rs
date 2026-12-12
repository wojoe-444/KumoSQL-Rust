//! Shared in-memory SQLX loading for the two advisors.

use std::collections::BTreeMap;

use kumosql_pipeline::{load_from_files, Pipeline, PipelineError, Result};

/// Give the static SQLX loader a stem for each action. It resolves refs and reads
/// config overrides exactly as for uploaded text, without consulting a directory.
pub(crate) fn sqlx_models(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
) -> Result<Pipeline> {
    let mut files = BTreeMap::new();
    for (name, text) in models {
        let name = name.as_ref();
        if name.trim().is_empty() || name.contains(['/', '\\']) {
            return Err(PipelineError::Invalid("expected a SQLX model name".into()));
        }
        if files.insert(format!("{name}.sqlx"), text.into()).is_some() {
            return Err(PipelineError::Invalid("duplicate SQLX model name".into()));
        }
    }
    let pipeline = load_from_files(&files, None)?;
    // These APIs return advice alone. Never silently drop a malformed action
    // or let a duplicate target replace the model the caller meant to analyse.
    if let Some(d) = pipeline.diagnostics.iter().find(|d| {
        matches!(
            d.code.as_str(),
            "sqlx_parse_error"
                | "duplicate_model"
                | "config_unreadable"
                | "dynamic_config"
                | "invalid_config"
        )
    }) {
        return Err(PipelineError::Invalid(format!("SQLX input: {}", d.code)));
    }
    Ok(pipeline)
}
