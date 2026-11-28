//! Tableau field references: `[Sales]`, `[federated.0a1].[sum:Sales:qk]`, `[Parameters].[Parameter 1]`.
//!
//! A name is written in square brackets with `]` doubled inside it. A reference is one bracketed
//! name, or two joined by a dot (data source, then field or field instance). In a formula, brackets
//! inside string literals and comments are not references, so [`formula_refs`] skips them.
//! Offsets are byte offsets into the text the reference was found in.

use std::sync::OnceLock;

use regex::Regex;

/// One reference found in a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    /// Offset of the first `[`.
    pub start: usize,
    /// Offset just after the last `]`.
    pub end: usize,
    /// The unescaped names, one or two.
    pub parts: Vec<String>,
}

/// `Sales [USD]` -> `[Sales [USD]]]`.
pub fn bracket(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Read `[name]` starting at `text[i] == '['`: the name and the offset after it.
///
/// The same reading as the pattern `\[(?!\[)((?:[^\]]|\]\])*)\]`, backtracking included: when no
/// single `]` closes the name, the last `]]` is read as the closing bracket.
fn read_name(text: &str, i: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(i) != Some(&b'[') || bytes.get(i + 1) == Some(&b'[') {
        return None;
    }
    let mut j = i + 1;
    let mut last_double: Option<usize> = None;
    while j < bytes.len() {
        if bytes[j] == b']' {
            if bytes.get(j + 1) == Some(&b']') {
                last_double = Some(j);
                j += 2;
                continue;
            }
            return Some((text[i + 1..j].replace("]]", "]"), j + 1));
        }
        j += 1;
    }
    let close = last_double?;
    Some((text[i + 1..close].replace("]]", "]"), close + 1))
}

fn read_ref(text: &str, i: usize) -> Option<Ref> {
    let (name, j) = read_name(text, i)?;
    if text[j..].starts_with(".[") {
        if let Some((second, end)) = read_name(text, j + 1) {
            return Some(Ref {
                start: i,
                end,
                parts: vec![name, second],
            });
        }
    }
    Some(Ref {
        start: i,
        end: j,
        parts: vec![name],
    })
}

/// `"[a].[b]"` -> `["a", "b"]`; `"[a]"` -> `["a"]`; `None` unless the whole text is one reference.
pub fn split_ref(text: &str) -> Option<Vec<String>> {
    let text = text.trim();
    if !text.starts_with('[') {
        return None;
    }
    let found = read_ref(text, 0)?;
    (found.end == text.len()).then_some(found.parts)
}

/// The bracketed references of a Tableau formula, outside string literals and comments.
pub fn formula_refs(formula: &str) -> Vec<Ref> {
    let bytes = formula.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let ch = bytes[i];
        if ch == b'"' || ch == b'\'' {
            let mut j = i + 1;
            while j < n {
                if bytes[j] == ch {
                    if bytes.get(j + 1) == Some(&ch) {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            i = j + 1;
            continue;
        }
        if formula[i..].starts_with("//") {
            i = match formula[i..].find('\n') {
                Some(at) => i + at + 1,
                None => n,
            };
            continue;
        }
        if formula[i..].starts_with("/*") {
            i = match formula[i + 2..].find("*/") {
                Some(at) => i + 2 + at + 2,
                None => n,
            };
            continue;
        }
        if ch == b'[' {
            if let Some(found) = read_ref(formula, i) {
                i = found.end;
                out.push(found);
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Every `[a].[b]` in free text (shelves, attribute values, tooltip runs); single names are not
/// reported.
pub fn qualified_refs(text: &str) -> Vec<Ref> {
    let mut out = Vec::new();
    let mut i = text.find('[');
    while let Some(at) = i {
        match read_ref(text, at) {
            Some(found) if found.parts.len() == 2 => {
                let end = found.end;
                out.push(found);
                i = text[end..].find('[').map(|k| end + k);
            }
            _ => i = text[at + 1..].find('[').map(|k| at + 1 + k),
        }
    }
    out
}

/// A field instance is the field with how a sheet uses it: `sum:Sales:qk` (summed, quantitative),
/// `none:Region:nk`, `usr:Calculation_1:qk` (a calculated field as written), `pcto:sum:Sales:qk`
/// (a table calculation over a sum), `yr:Order Date:ok`. Instance names are looked up in the
/// sheet's `<column-instance>` elements first; this pattern is the fallback for an instance the
/// sheet does not declare.
fn instance_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^((?:[a-z][a-z0-9]*:)+)(.+?):([a-z]{2})(?::\d+)?$").expect("valid pattern")
    })
}

/// The field an instance name refers to: `sum:Sales:qk` -> `Sales`; a plain field name is returned
/// as it is.
pub fn instance_field(name: &str) -> String {
    match instance_pattern().captures(name) {
        Some(found) => found[2].to_string(),
        None => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_and_splits() {
        assert_eq!(bracket("Sales [USD]"), "[Sales [USD]]]");
        assert_eq!(
            split_ref("[a].[b]"),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(
            split_ref(" [Sales [USD]]] "),
            Some(vec!["Sales [USD]".into()])
        );
        assert_eq!(split_ref("[a] x"), None);
        assert_eq!(split_ref("[a]]"), None);
    }

    #[test]
    fn formula_refs_skip_strings_and_comments() {
        let found: Vec<Vec<String>> = formula_refs("\"[x]\" + [a] // [c]\n+ [ds].[b] /* [d] */")
            .into_iter()
            .map(|r| r.parts)
            .collect();
        assert_eq!(
            found,
            vec![
                vec!["a".to_string()],
                vec!["ds".to_string(), "b".to_string()]
            ]
        );
    }

    #[test]
    fn instance_names() {
        assert_eq!(instance_field("sum:Sales:qk"), "Sales");
        assert_eq!(instance_field("pcto:sum:Sales:qk"), "Sales");
        assert_eq!(instance_field("none:Order Date:ok:3"), "Order Date");
        assert_eq!(instance_field("Sales"), "Sales");
    }
}
