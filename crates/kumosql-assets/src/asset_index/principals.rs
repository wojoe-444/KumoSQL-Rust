//! Who ran a job: how a warehouse principal is stored in the index and how much of it an answer shows.
//!
//! Job history names the person or service account behind every job. The asset index answers
//! "who read this table?" for the person who exported the job history and keeps the index on their
//! own machine, so it separates two decisions:
//!
//! **Storage** (chosen once, when the index file is created):
//!
//! * `raw` (default): the principal as the export spells it. The index file then holds the same
//!   identities as the export it was built from, and should be kept like that export.
//! * `hashed`: only `sha256:` plus a salted digest is stored, so the file can be shared without the
//!   names in it. No answer can show a name the file does not hold; `show` then shows the pseudonym.
//!
//! **Exposure** (chosen per answer):
//!
//! * `show` (the local command line's default): the stored principal.
//! * `redact` (the agent-facing server's default): service accounts are shown in full (they name
//!   jobs and pipelines, not people); a person becomes `user:<8 hex>` plus the domain of their
//!   address, stable within one index but not who it is. The pseudonym is a salted hash whose salt
//!   lives only in the index file.
//! * `hide`: no principal at all; answers count readers by project only.
//!
//! A tool argument can make an answer stricter (`hide`) but never looser than the server's setting
//! ([`stricter`]). Git authors are names from the repository's own history; they are shown by name,
//! never with an e-mail address, in every mode.

use sha2::{Digest, Sha256};

pub const MODES: &[&str] = &["show", "redact", "hide"];

fn strictness(mode: &str) -> Option<u8> {
    match mode {
        "show" => Some(0),
        "redact" => Some(1),
        "hide" => Some(2),
        _ => None,
    }
}

/// `service_account`, `user`, `group` or `unknown` for a principal as job history spells it.
pub fn kind(principal: &str) -> &'static str {
    let text = principal.trim().to_lowercase();
    if text.is_empty() || text.starts_with("sha256:") {
        return "unknown";
    }
    if text.starts_with("group:") {
        return "group";
    }
    if text.starts_with("serviceaccount:") || text.ends_with("gserviceaccount.com") {
        return "service_account";
    }
    if text.contains('@') {
        return "user";
    }
    "unknown"
}

/// The principal without a `user:` / `serviceAccount:` / `group:` prefix.
pub fn normalise(principal: &str) -> String {
    let text = principal.trim();
    let lowered = text.to_lowercase();
    for prefix in ["serviceaccount:", "user:", "group:"] {
        if lowered.starts_with(prefix) {
            return text[prefix.len()..].to_string();
        }
    }
    text.to_string()
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// What the index keeps for `principal` under `storage` (`raw` or `hashed`).
pub fn stored(principal: &str, storage: &str, salt: &str) -> String {
    if principal.is_empty() || storage != "hashed" {
        return principal.to_string();
    }
    let digest = sha256_hex(&format!("{salt}\0{}", principal.to_lowercase()));
    format!("sha256:{}", &digest[..32])
}

/// The mode an answer uses: the server's, or a stricter one an argument asked for (never a looser one).
pub fn stricter(server_mode: &str, asked: Option<&str>) -> String {
    match (asked.and_then(strictness), strictness(server_mode)) {
        (Some(a), Some(s)) if a >= s => asked.unwrap_or(server_mode).to_string(),
        (Some(_), None) => asked.unwrap_or(server_mode).to_string(),
        _ => server_mode.to_string(),
    }
}

/// How an answer names `principal` under `mode`; `None` under `hide`.
pub fn shown(principal: &str, principal_kind: &str, mode: &str, salt: &str) -> Option<String> {
    if mode == "hide" {
        return None;
    }
    if principal.is_empty() {
        return Some("(no principal recorded)".into());
    }
    if let Some(hash) = principal.strip_prefix("sha256:") {
        // stored hashed: the pseudonym is all there is, in every mode
        let short: String = hash.chars().take(8).collect();
        let prefix = if principal_kind == "service_account" {
            "serviceAccount:"
        } else {
            "user:"
        };
        return Some(format!("{prefix}{short}"));
    }
    if mode == "show" || principal_kind == "service_account" {
        return Some(principal.to_string());
    }
    let digest = sha256_hex(&format!("{salt}\0shown\0{}", principal.to_lowercase()));
    let digest = &digest[..8];
    match principal.rsplit_once('@') {
        Some((_, domain)) => Some(format!("user:{digest}@{domain}")),
        None => Some(format!("user:{digest}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_modes_can_only_get_stricter() {
        assert_eq!(stricter("redact", Some("show")), "redact");
        assert_eq!(stricter("redact", Some("hide")), "hide");
        assert_eq!(stricter("show", Some("redact")), "redact");
        assert_eq!(stricter("redact", None), "redact");
        assert_eq!(
            kind("serviceAccount:x@p.iam.gserviceaccount.com"),
            "service_account"
        );
        assert_eq!(kind("user:ana@acme.example"), "user");
        assert_eq!(kind(""), "unknown");
        assert_eq!(normalise("user:ana@acme.example"), "ana@acme.example");
    }

    #[test]
    fn redacted_people_keep_their_domain_and_a_stable_pseudonym() {
        let a = shown("ana@acme.example", "user", "redact", "salt").unwrap();
        assert!(a.starts_with("user:") && a.ends_with("@acme.example") && !a.contains("ana"));
        assert_eq!(
            shown("ana@acme.example", "user", "redact", "salt").unwrap(),
            a
        );
        assert_eq!(
            shown(
                "etl@p.iam.gserviceaccount.com",
                "service_account",
                "redact",
                "s"
            )
            .unwrap(),
            "etl@p.iam.gserviceaccount.com"
        );
        assert_eq!(shown("x", "user", "hide", "s"), None);
        assert!(stored("ana@acme.example", "hashed", "s").starts_with("sha256:"));
    }
}
