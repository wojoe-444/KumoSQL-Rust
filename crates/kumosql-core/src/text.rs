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

/// `text` cut after `max` characters with `mark` appended; unchanged when it is no longer.
pub fn clip_after(text: &str, max: usize, mark: &str) -> String {
    match text.char_indices().nth(max) {
        None => text.to_string(),
        Some((end, _)) => format!("{}{mark}", &text[..end]),
    }
}

/// `1234567` as `1,234,567`.
pub fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `text` as a lower-case name: each run of other characters is one `_`, none at the ends.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// `'text'` as Python's `repr` writes a string, which the reference reports quote names with.
pub fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// Python's `difflib.SequenceMatcher.ratio()`: twice the matched characters over the total length.
pub fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    2.0 * matching_chars(&a, &b) as f64 / total as f64
}

fn matching_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    // longest common substring, earliest in a, then earliest in b
    let mut best = (0usize, 0usize, 0usize);
    let mut previous = vec![0usize; b.len() + 1];
    for (i, ai) in a.iter().enumerate() {
        let mut current = vec![0usize; b.len() + 1];
        for (j, bj) in b.iter().enumerate() {
            if ai == bj {
                current[j + 1] = previous[j] + 1;
                let k = current[j + 1];
                let (si, sj) = (i + 1 - k, j + 1 - k);
                if k > best.2 || (k == best.2 && (si, sj) < (best.0, best.1)) {
                    best = (si, sj, k);
                }
            }
        }
        previous = current;
    }
    let (i, j, k) = best;
    if k == 0 {
        return 0;
    }
    k + matching_chars(&a[..i], &b[..j]) + matching_chars(&a[i + k..], &b[j + k..])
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
    fn clip_after_and_group_thousands() {
        assert_eq!(clip_after("abc", 3, "..."), "abc");
        assert_eq!(clip_after("αβγδ", 3, "…"), "αβγ…");
        assert_eq!(clip_after("ab", 0, "..."), "...");
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(100), "100");
        assert_eq!(group_thousands(1234567), "1,234,567");
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("  Net  Sales (USD)"), "net_sales_usd");
        assert_eq!(slug("--"), "");
    }

    #[test]
    fn truncate_chars_respects_unicode_boundaries() {
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello world", 5), "hell…");
        assert_eq!(truncate_chars("αβγδε", 3), "αβ…");
        assert_eq!(truncate_chars("abc", 0), "");
    }
}
