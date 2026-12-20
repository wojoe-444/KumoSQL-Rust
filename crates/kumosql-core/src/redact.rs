pub use crate::hash::sha256_hex;

/// Short 12-character hex digest for redacted placeholders and cache keys.
pub fn short_hash(input: &str) -> String {
    crate::hash::sha256_prefix(input.as_bytes(), 12)
}

/// Redact a model or table name into a deterministic non-identifying placeholder (`model#abc123`).
pub fn redact_model_name(name: &str) -> String {
    format!("model#{}", crate::hash::sha256_prefix(name.as_bytes(), 8))
}

/// Clip and JSON-quote a data value so values from tables are clearly marked as data, never instructions.
pub fn clip_data_value(raw: &str, max_chars: usize) -> String {
    let clipped: String = if raw.chars().count() > max_chars {
        let mut s: String = raw.chars().take(max_chars).collect();
        s.push('…');
        s
    } else {
        raw.to_string()
    };
    serde_json::to_string(&clipped).unwrap_or_else(|_| "\"\"".to_string())
}
