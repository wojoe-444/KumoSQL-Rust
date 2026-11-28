use sha2::{Digest, Sha256};

/// Compute a stable lowercase hex SHA-256 hash of a string.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Short 12-character hex digest for redacted placeholders and cache keys.
pub fn short_hash(input: &str) -> String {
    sha256_hex(input)[..12].to_string()
}

/// Redact a model or table name into a deterministic non-identifying placeholder (`model#abc123`).
pub fn redact_model_name(name: &str) -> String {
    format!("model#{}", &sha256_hex(name)[..8])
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
