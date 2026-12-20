//! Stable move ids, and moves a caller refuses.
//!
//! Every move the search takes is named by a **move id**: `m-` and ten hexadecimal digits of the
//! SHA-256 of the move's text as the report prints it (`fold stg_orders into fct_sales`). The text
//! names the tables the move touches, so the id does not change between runs of the same
//! project and options, and it does not depend on the order the search tried things in.
//!
//! A caller can exclude moves by id (or by the exact text). The search then never takes them. It
//! does not patch the result afterwards: it goes on from the state before the excluded move and
//! takes the best remaining move there, so every move of the answer was checked against the state
//! it was applied to, and a move that only made sense after the excluded one is simply not
//! offered.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The id of a move: `m-` and ten hexadecimal digits.
pub fn move_id(label: &str) -> String {
    let digest = Sha256::digest(label.as_bytes());
    format!("m-{}", &hex::encode(digest)[..10])
}

fn is_id(text: &str) -> bool {
    text.len() == 12
        && text.starts_with("m-")
        && text[2..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The moves a caller excluded and which of them the search met.
#[derive(Debug, Default)]
pub(super) struct Exclusions {
    /// Id -> the move's text, once the search has met it.
    wanted: BTreeMap<String, RefCell<(Option<String>, bool)>>,
}

impl Exclusions {
    pub(super) fn new(excluded: &[String]) -> Self {
        let wanted = excluded
            .iter()
            .map(|e| {
                let e = e.trim();
                if is_id(e) {
                    (e.to_string(), RefCell::new((None, false)))
                } else {
                    (move_id(e), RefCell::new((Some(e.to_string()), false)))
                }
            })
            .collect();
        Exclusions { wanted }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.wanted.is_empty()
    }

    /// The ids, for the digest of the problem.
    pub(super) fn ids(&self) -> Vec<String> {
        self.wanted.keys().cloned().collect()
    }

    /// Whether the move (as printed) is excluded. Records that it was met.
    pub(super) fn skips(&self, label: &str) -> bool {
        match self.wanted.get(&move_id(label)) {
            Some(seen) => {
                *seen.borrow_mut() = (Some(label.to_string()), true);
                true
            }
            None => false,
        }
    }

    /// [`Exclusions::skips`], where a fold with a shared WITH table is excluded with the fold it
    /// varies (excluding `fold a into b` also excludes `fold a into b (shared WITH)`).
    pub(super) fn skips_variant(&self, label: &str) -> bool {
        self.skips(label)
            || label
                .strip_suffix(super::SHARED_WITH)
                .is_some_and(|base| self.skips(base))
    }

    /// One entry per exclusion: `{id, move, status}` where status is `excluded` when the search
    /// met the move and left it out, `not_found` when it never came up.
    pub(super) fn report(&self) -> Vec<Value> {
        self.wanted
            .iter()
            .map(|(id, seen)| {
                let seen = seen.borrow();
                json!({"id": id, "move": seen.0, "status": if seen.1 { "excluded" } else { "not_found" }})
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_stable_and_names_the_text() {
        let id = move_id("fold stg_orders into fct_sales");
        assert_eq!(id, move_id("fold stg_orders into fct_sales"));
        assert_ne!(id, move_id("fold stg_orders into fct_returns"));
        assert!(is_id(&id), "{id}");
        assert!(!is_id("m-xyz"));
        assert!(!is_id("fold stg_orders"));
    }

    #[test]
    fn an_exclusion_by_id_or_text_is_recorded_when_met() {
        let text = "drop old_report";
        let exclusions = Exclusions::new(&[move_id(text), "m-0123456789".to_string()]);
        assert!(!exclusions.skips("drop other_report"));
        assert!(exclusions.skips(text));
        let report = exclusions.report();
        assert_eq!(report.len(), 2);
        let met = report.iter().find(|e| e["status"] == "excluded").unwrap();
        assert_eq!(met["move"], text);
        assert!(report.iter().any(|e| e["status"] == "not_found"));
        let by_text = Exclusions::new(&[text.to_string()]);
        assert!(by_text.skips(text));
        assert_eq!(by_text.ids(), vec![move_id(text)]);
    }
}
