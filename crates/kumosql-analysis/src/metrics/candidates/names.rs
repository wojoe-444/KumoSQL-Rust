//! Names and descriptions as comparable tokens.
//!
//! A name is split into words (`snake_case`, `camelCase`, digit runs), lower-cased, abbreviations
//! are expanded (`pct` to `percent`), each word is stemmed by a small deterministic stemmer, and
//! the words `percent`, `percentage`, `rate` and `ratio` are one unit family (written `ratio`).
//! Word order does not matter: a name is a set of words.
//!
//! The stemmer is deliberately tiny and conservative. It strips a plural (`ies` to `y`, `es` after
//! `s x z ch sh`, a trailing `s`), `ed` and `ing`, and undoes a doubled final consonant
//! (`stopped` to `stop`). It has no dictionary: `refunded`, `refunds` and `refunding` meet at
//! `refund`; `cancelled` and `canceled` do not meet.

use std::collections::{BTreeMap, BTreeSet};

/// Abbreviations every comparison expands. A caller's own list is merged over these.
pub const BUILTIN_ABBREVIATIONS: [(&str, &str); 7] = [
    ("cnt", "count"),
    ("amt", "amount"),
    ("pct", "percent"),
    ("qty", "quantity"),
    ("num", "number"),
    ("avg", "average"),
    ("cust", "customer"),
];

/// The weight of a word that says what kind of number this is rather than what it measures.
pub const GENERIC_WEIGHT: f64 = 0.2;

/// The unit family word: `percent`, `percentage`, `rate` and `ratio` all become this.
pub const UNIT_FAMILY: &str = "ratio";

/// Words that describe the shape or the period of a number, not its subject. Compared after
/// expansion and stemming, so `counts`, `cnt` and `count` are one entry. `order_count` and
/// `session_count` share only `count`, which weighs little.
const GENERIC_WORDS: &[&str] = &[
    "count", "total", "amount", "number", "sum", "average", "ratio", "value", "metric", "quantity",
    "daily", "weekly", "monthly", "yearly", "day", "week", "month", "year", "all", "per", "of",
    "by",
];

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "for", "from", "has",
    "have", "if", "in", "into", "is", "it", "its", "of", "on", "or", "per", "such", "that", "the",
    "their", "then", "there", "these", "this", "to", "was", "were", "which", "will", "with",
    "only", "each", "every", "any", "all", "not", "than", "when", "where", "who", "how", "also",
    "other", "used", "using", "use", "value", "values", "column", "field", "metric", "one", "per",
    "over",
];

/// Split `text` into lower-case words at separators, case changes and letter/digit changes.
pub fn split_words(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            flush(&mut current, &mut words);
            continue;
        }
        if let Some(prev) = current.chars().last() {
            let next = chars.get(i + 1).copied();
            let boundary = (prev.is_lowercase() && c.is_uppercase())
                || (prev.is_alphabetic() != c.is_alphabetic())
                || (prev.is_uppercase()
                    && c.is_uppercase()
                    && next.is_some_and(|n| n.is_lowercase()));
            if boundary {
                flush(&mut current, &mut words);
            }
        }
        current.push(c);
    }
    flush(&mut current, &mut words);
    words
}

fn flush(current: &mut String, words: &mut Vec<String>) {
    if !current.is_empty() {
        words.push(current.to_lowercase());
        current.clear();
    }
}

/// The stem of one lower-case word. See the module documentation.
pub fn stem(word: &str) -> String {
    let w = word;
    let n = w.chars().count();
    if !w.chars().all(|c| c.is_ascii_alphabetic()) || n <= 3 {
        return w.to_string();
    }
    let mut s = w.to_string();
    if n > 4 && s.ends_with("ies") {
        s.truncate(s.len() - 3);
        s.push('y');
        return s;
    }
    if n > 4
        && ["sses", "xes", "zes", "ches", "shes"]
            .iter()
            .any(|e| s.ends_with(e))
    {
        s.truncate(s.len() - 2);
        return s;
    }
    if s.ends_with('s') && !s.ends_with("ss") && !s.ends_with("us") && !s.ends_with("is") {
        s.pop();
        return s;
    }
    for suffix in ["ing", "ed"] {
        let min = if suffix == "ing" { 6 } else { 5 };
        if n >= min && s.ends_with(suffix) {
            s.truncate(s.len() - suffix.len());
            let b = s.as_bytes();
            let l = b.len();
            if l >= 3
                && b[l - 1] == b[l - 2]
                && !b"aeiouyls".contains(&b[l - 1])
                && s.chars().all(|c| c.is_ascii_alphabetic())
            {
                s.pop();
            }
            return s;
        }
    }
    s
}

/// `word` as the comparison sees it: stemmed, unit family unified (abbreviations are expanded
/// before, by the caller).
pub fn canonical(word: &str) -> String {
    let stemmed = stem(&word.to_lowercase());
    if matches!(
        stemmed.as_str(),
        "percent" | "percentage" | "rate" | "ratio"
    ) {
        UNIT_FAMILY.to_string()
    } else {
        stemmed
    }
}

/// The built-in abbreviations with `extra` merged over them (keys lower-cased).
pub fn merged_abbreviations(extra: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut all: BTreeMap<String, String> = BUILTIN_ABBREVIATIONS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (k, v) in extra {
        all.insert(k.trim().to_lowercase(), v.trim().to_lowercase());
    }
    all
}

/// Whether a canonical word says what kind of number it is rather than what it measures.
pub fn is_generic(word: &str) -> bool {
    word.chars().count() <= 1 || GENERIC_WORDS.contains(&word)
}

/// The weight of a canonical word in an overlap score.
pub fn weight(word: &str) -> f64 {
    if is_generic(word) {
        GENERIC_WEIGHT
    } else {
        1.0
    }
}

/// What a name says.
#[derive(Debug, Clone, Default)]
pub(super) struct NameInfo {
    /// Canonical words.
    pub words: BTreeSet<String>,
    /// The name has a word of the unit family (`percent`, `pct`, `rate`, `ratio`).
    pub unit_family: bool,
    /// What kind of number the name says it is: `ratio`, `count`, `amount` or `average`.
    pub shapes: BTreeSet<&'static str>,
}

pub(super) fn name_info(name: &str, abbreviations: &BTreeMap<String, String>) -> NameInfo {
    let mut words = BTreeSet::new();
    for raw in split_words(name) {
        // An abbreviation that expands to several words contributes each of them.
        let lower = raw.to_lowercase();
        let expanded = abbreviations.get(&lower).cloned().unwrap_or(lower);
        for part in split_words(&expanded) {
            words.insert(canonical(&part));
        }
    }
    let unit_family = words.contains(UNIT_FAMILY);
    let mut shapes = BTreeSet::new();
    if unit_family {
        shapes.insert("ratio");
    }
    for w in &words {
        match w.as_str() {
            "count" | "number" => {
                shapes.insert("count");
            }
            "amount" | "sum" => {
                shapes.insert("amount");
            }
            "average" => {
                shapes.insert("average");
            }
            _ => {}
        }
    }
    NameInfo {
        words,
        unit_family,
        shapes,
    }
}

/// The content words of a description: lower-case, stemmed, abbreviations expanded, stop words,
/// single letters and numbers removed.
pub(super) fn description_words(
    text: &str,
    abbreviations: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in split_words(text) {
        if raw.chars().all(|c| c.is_ascii_digit()) || STOP_WORDS.contains(&raw.as_str()) {
            continue;
        }
        let lower = raw.to_lowercase();
        let expanded = abbreviations.get(&lower).cloned().unwrap_or(lower);
        for part in split_words(&expanded) {
            let word = canonical(&part);
            if word.chars().count() > 1 && !STOP_WORDS.contains(&word.as_str()) {
                out.insert(word);
            }
        }
    }
    out
}

/// `sum(weight of shared words) / sum(weight of all words)`, 0 when either side is empty.
pub(super) fn weighted_jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let shared: f64 = a.intersection(b).map(|w| weight(w)).sum();
    let all: f64 = a.union(b).map(|w| weight(w)).sum();
    if all == 0.0 {
        0.0
    } else {
        shared / all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(name: &str) -> Vec<String> {
        name_info(name, &merged_abbreviations(&BTreeMap::new()))
            .words
            .into_iter()
            .collect()
    }

    #[test]
    fn splits_snake_camel_and_digits() {
        assert_eq!(split_words("refund_rate"), ["refund", "rate"]);
        assert_eq!(split_words("refundRatePct"), ["refund", "rate", "pct"]);
        assert_eq!(
            split_words("HTTPRequest2xx"),
            ["http", "request", "2", "xx"]
        );
        assert_eq!(
            split_words("net-revenue 30d"),
            ["net", "revenue", "30", "d"]
        );
    }

    #[test]
    fn the_refund_rate_names_meet() {
        let a = words("refund_rate");
        assert_eq!(a, words("pct_refunded"));
        assert_eq!(a, words("refund_pct"));
        assert_eq!(a, words("refundRatio"));
        assert_eq!(a, ["ratio", "refund"]);
    }

    #[test]
    fn stems_are_conservative() {
        for (word, expected) in [
            ("refunds", "refund"),
            ("refunded", "refund"),
            ("refunding", "refund"),
            ("categories", "category"),
            ("taxes", "tax"),
            ("stopped", "stop"),
            ("status", "status"),
            ("address", "address"),
            ("order", "order"),
            ("pass", "pass"),
        ] {
            assert_eq!(stem(word), expected, "{word}");
        }
    }

    #[test]
    fn abbreviations_expand_and_extras_merge_over_the_built_ins() {
        let mut extra = BTreeMap::new();
        extra.insert("rev".to_string(), "revenue".to_string());
        extra.insert("cnt".to_string(), "tally".to_string());
        let merged = merged_abbreviations(&extra);
        assert_eq!(merged["rev"], "revenue");
        assert_eq!(merged["cnt"], "tally");
        assert_eq!(merged["qty"], "quantity");
        let info = name_info("cust_cnt", &merged);
        assert_eq!(
            info.words.iter().cloned().collect::<Vec<_>>(),
            ["customer", "tally"]
        );
    }

    #[test]
    fn generic_words_weigh_little() {
        let a = name_info("order_count", &merged_abbreviations(&BTreeMap::new()));
        let b = name_info("session_count", &merged_abbreviations(&BTreeMap::new()));
        assert!(weighted_jaccard(&a.words, &b.words) < 0.1);
    }
}
