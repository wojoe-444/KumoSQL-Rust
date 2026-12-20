//! BigQuery names are case-insensitive. These helpers are the one place that says how two
//! spellings of a column (or table) name are compared, so a schema that spells a column
//! `UserId` and a query that reads `userid` agree without either spelling being rewritten.

use std::collections::BTreeSet;

/// The comparison key of a name: two names are the same when their keys are equal.
pub fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// Whether two names are the same once case is ignored.
pub fn same(a: &str, b: &str) -> bool {
    a == b || fold(a) == fold(b)
}

/// The spelling in `names` that equals `wanted` once case is ignored, preferring an exact match.
/// With several case-variants and no exact one, the first listed wins.
pub fn find<'a, I>(names: I, wanted: &str) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut folded_hit = None;
    for name in names {
        if name == wanted {
            return Some(name);
        }
        if folded_hit.is_none() && same(name, wanted) {
            folded_hit = Some(name);
        }
    }
    folded_hit
}

/// `names` without a repeat under case folding: the first spelling of each name stays, in order.
pub fn dedup<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in names {
        let name = name.as_ref();
        if seen.insert(fold(name)) {
            out.push(name.to_string());
        }
    }
    out
}

/// The names that appear more than once under case folding with at least two different
/// spellings (`a` and `A`), each folded name once, sorted.
pub fn clashes<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut spellings: std::collections::BTreeMap<String, BTreeSet<String>> = Default::default();
    for name in names {
        let name = name.as_ref();
        spellings
            .entry(fold(name))
            .or_default()
            .insert(name.to_string());
    }
    spellings
        .into_iter()
        .filter(|(_, s)| s.len() > 1)
        .map(|(k, _)| k)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_without_case() {
        assert!(same("UserId", "USERID"));
        assert!(!same("UserId", "user_id"));
        assert_eq!(find(["a", "UserId"], "userid"), Some("UserId"));
        assert_eq!(find(["UserId", "userid"], "userid"), Some("userid"));
        assert_eq!(find(["a"], "b"), None);
    }

    #[test]
    fn dedup_keeps_the_first_spelling() {
        assert_eq!(dedup(["UserId", "amount", "userid"]), ["UserId", "amount"]);
    }

    #[test]
    fn clashes_need_two_spellings() {
        assert_eq!(clashes(["a", "A", "b", "b"]), ["a"]);
        assert!(clashes(["a", "a"]).is_empty());
    }
}
