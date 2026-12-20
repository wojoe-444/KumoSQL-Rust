//! Deterministic SHA-256 hashing helpers shared across KumoSQL crates.

use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Compute a lowercase 64-character hex SHA-256 digest of raw bytes.
pub fn sha256_bytes_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Compute a lowercase 64-character hex SHA-256 digest of UTF-8 text.
pub fn sha256_hex(input: &str) -> String {
    sha256_bytes_hex(input.as_bytes())
}

/// Compute a lowercase hex SHA-256 prefix of `hex_len` characters (clamped to 64).
pub fn sha256_prefix(data: &[u8], hex_len: usize) -> String {
    let full = sha256_bytes_hex(data);
    full[..hex_len.min(full.len())].to_string()
}

/// Compute a domain-separated lowercase hex SHA-256 prefix (`domain + '\0' + text`).
pub fn sha256_domain_prefix(domain: &str, text: &str, hex_len: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    hasher.update(text.as_bytes());
    let full = hex::encode(hasher.finalize());
    full[..hex_len.min(full.len())].to_string()
}

/// Stream a file through SHA-256 in 64 KiB chunks and return the lowercase 64-char hex digest.
pub fn sha256_file_hex(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_helpers_agree_and_clamp_prefix() {
        let full = sha256_hex("hello");
        assert_eq!(full.len(), 64);
        assert_eq!(sha256_bytes_hex(b"hello"), full);
        assert_eq!(sha256_prefix(b"hello", 16), &full[..16]);
        assert_eq!(sha256_prefix(b"hello", 100), full);
        assert_ne!(
            sha256_domain_prefix("a", "hello", 16),
            sha256_domain_prefix("b", "hello", 16)
        );
    }

    #[test]
    fn sha256_file_matches_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        let payload = vec![b'x'; 100_000];
        std::fs::write(&path, &payload).unwrap();
        assert_eq!(sha256_file_hex(&path).unwrap(), sha256_bytes_hex(&payload));
    }
}
