//! UTF-8 safe text clipping and truncation helpers.

/// Collapse runs of Unicode whitespace into single ASCII spaces and clip to `limit` chars,
/// appending `...` when truncated.
///
/// Preserves the legacy `limit.saturating_sub(3).max(1)` prefix rule so very small limits
/// still retain at least one leading character before `...`.
pub fn clip_ellipsis(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let keep = limit.saturating_sub(3).max(1);
    let mut out: String = flat.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Truncate `text` without collapsing whitespace, keeping at most `limit` characters
/// (including the single-character `…` suffix when truncated; returns `""` when `limit == 0`).
pub fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_ellipsis_collapses_whitespace_and_handles_small_limits() {
        assert_eq!(clip_ellipsis("  hello   world  ", 20), "hello world");
        assert_eq!(clip_ellipsis("hello world", 8), "hello...");
        assert_eq!(clip_ellipsis("abcdef", 2), "a...");
        assert_eq!(clip_ellipsis("αβγδεζηθ", 6), "αβγ...");
    }

    #[test]
    fn truncate_chars_respects_unicode_boundaries() {
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello world", 5), "hell…");
        assert_eq!(truncate_chars("αβγδε", 3), "αβ…");
        assert_eq!(truncate_chars("abc", 0), "");
    }
}
