//! Bounded answers, re-exported from [`kumosql_assets::answer`] with MCP-specific helpers.
//!
//! Uses [`kumosql_assets::answer::render_j`] as [`render`] so MCP answers keep insertion order.

use indexmap::IndexMap;

pub use kumosql_assets::answer::{
    clip, clip_strings, cursor, hard_cap, plural, render_j as render, render_j_for as render_for,
    Answer, Listing, ToolError, Unit, DEFAULT_BYTES, MAX_BYTES, MAX_CLIP, MAX_REFERENCES,
    MIN_BYTES,
};

/// `max_bytes` of the arguments, within the bounds.
pub fn bytes_wanted(value: Option<i64>) -> usize {
    let asked = value.map(|v| v.clamp(MIN_BYTES as i64, MAX_BYTES as i64) as usize);
    kumosql_assets::answer::bytes_wanted(asked)
}

/// Group `(item, reason)` pairs: one unknown per reason with up to three examples, the most common reason first.
pub fn group_unknown(answer: &mut Answer, pairs: &[(String, String)], what: &str) {
    let mut by_reason: IndexMap<String, Vec<String>> = IndexMap::new();
    for (item, reason) in pairs {
        by_reason
            .entry(reason.clone())
            .or_default()
            .push(item.clone());
    }
    let mut groups: Vec<(String, Vec<String>)> = by_reason.into_iter().collect();
    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    for (reason, items) in groups {
        let mut examples = items.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if items.len() > 3 {
            examples.push_str(", ...");
        }
        answer.unknown(
            format!("{} {what}{}: {examples}", items.len(), plural(items.len())),
            crate::reasons::explain(&reason),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_are_bounded() {
        assert_eq!(bytes_wanted(None), 2000);
        assert_eq!(bytes_wanted(Some(5)), 1000);
        assert_eq!(bytes_wanted(Some(99_999)), 20000);
    }
}
