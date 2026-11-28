//! Primary keys that Markdown docs state for a table or view, read conservatively.
//!
//! Mirrors `kumosql.docs_keys`. Two shapes are read, only inside a section whose heading (or,
//! before any heading, whose file name) names one table:
//!
//! * a line `Primary key: a, b` (also `Primary keys`, `Unique key`, bold or backticked, `:` or `-`);
//! * a column table whose header has a `Primary key` (or `PK`) column: the rows marked `yes`, `x`,
//!   `true`, `pk` or a check mark are the key, in table order.
//!
//! Anything else is ignored: prose that mentions a key, a list that is not plain column names.

use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Bytes per file read at most.
pub const MAX_FILE: u64 = 1_000_000;
/// Files read at most.
pub const MAX_FILES: usize = 500;

/// One stated key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocKey {
    /// The heading text (or file stem) that names the table; the caller resolves it.
    pub table_text: String,
    pub columns: Vec<String>,
    pub file: String,
    pub section: String,
}

fn plain(text: &str) -> String {
    text.replace(['`', '*'], "").trim().to_string()
}

fn name_ok(name: &str) -> bool {
    Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$")
        .expect("valid regex")
        .is_match(name)
}

fn columns(text: &str) -> Option<Vec<String>> {
    let splitter = Regex::new(r"\s*(?:,|\band\b|\+|&)\s*").expect("valid regex");
    let names: Vec<String> = splitter
        .split(text.trim().trim_end_matches('.'))
        .filter(|p| !p.trim().is_empty())
        .map(plain)
        .collect();
    (!names.is_empty() && names.iter().all(|n| name_ok(n))).then_some(names)
}

fn cells(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    if !line.starts_with('|') || line.matches('|').count() < 2 {
        return None;
    }
    Some(
        line.trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect(),
    )
}

/// The keys stated in one Markdown text; `stem` names the table before the first heading.
pub fn keys_in(text: &str, stem: &str, file: &str) -> Vec<DocKey> {
    let line_re = Regex::new(r"(?i)^\s*(?:[-*+]\s+)?(?:\*\*|__)?\s*(?:primary|unique)\s+keys?\s*(?:\*\*|__)?\s*[:\-–]\s*(?:\*\*|__)?\s*(.+?)\s*$")
        .expect("valid regex");
    let heading = Regex::new(r"^\s{0,3}#{1,4}\s+(.+?)\s*#*\s*$").expect("valid regex");
    let rule = Regex::new(r"^:?-{2,}:?$").expect("valid regex");
    let marks = [
        "yes",
        "y",
        "x",
        "true",
        "pk",
        "primary",
        "✓",
        "✔",
        "✅",
        "primary key",
    ];
    let pk_header = ["primary key", "pk", "primary"];
    let mut found = Vec::new();
    let mut section = stem.to_string();
    let lines: Vec<&str> = text.lines().collect();
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence {
            if let Some(h) = heading.captures(line) {
                section = plain(&h[1]);
            } else if let Some(cols) = (!section.is_empty())
                .then(|| line_re.captures(line))
                .flatten()
                .and_then(|m| columns(&m[1]))
            {
                found.push(DocKey {
                    table_text: section.clone(),
                    columns: cols,
                    file: file.to_string(),
                    section: section.clone(),
                });
            } else if let (false, Some(head), Some(sep)) = (
                section.is_empty(),
                cells(line),
                lines.get(i + 1).and_then(|l| cells(l)),
            ) {
                if sep
                    .iter()
                    .filter(|c| !c.is_empty())
                    .all(|c| rule.is_match(c))
                {
                    let marker = head
                        .iter()
                        .position(|c| pk_header.contains(&plain(c).to_lowercase().as_str()));
                    let name = head
                        .iter()
                        .position(|c| {
                            ["column", "name", "field", "column name"]
                                .contains(&plain(c).to_lowercase().as_str())
                        })
                        .unwrap_or(0);
                    let mut j = i + 2;
                    let mut chosen: Vec<String> = Vec::new();
                    while let Some(row) = lines.get(j).and_then(|l| cells(l)) {
                        if let Some(m) = marker {
                            if row.len() > m.max(name)
                                && marks.contains(&plain(&row[m]).to_lowercase().as_str())
                                && name_ok(&plain(&row[name]))
                            {
                                let n = plain(&row[name]);
                                if !chosen.contains(&n) {
                                    chosen.push(n);
                                }
                            }
                        }
                        j += 1;
                    }
                    if !chosen.is_empty() {
                        found.push(DocKey {
                            table_text: section.clone(),
                            columns: chosen,
                            file: file.to_string(),
                            section: section.clone(),
                        });
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    found
}

/// The keys of every `.md` file under `folder`.
pub fn read_folder(folder: &Path) -> Vec<DocKey> {
    let mut found = Vec::new();
    for (relative, text) in crate::column_docs::markdown_files(folder, ".md")
        .into_iter()
        .take(MAX_FILES)
    {
        if text.len() as u64 > MAX_FILE {
            continue;
        }
        let stem = Path::new(&relative)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        found.extend(keys_in(&text, &stem, &relative));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_key_lines_and_tables() {
        let text = "Intro: primary key: nope\n\n## orders\n\n**Primary key:** `order_id`, line_no\n\n## customers\n\n| Column | PK | Notes |\n|---|---|---|\n| id | ✓ | |\n| email | | |\n\n## prose\n\nThe primary key is probably id.\n";
        let keys = keys_in(text, "", "docs/x.md");
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].table_text, "orders");
        assert_eq!(keys[0].columns, ["order_id", "line_no"]);
        assert_eq!(keys[1].table_text, "customers");
        assert_eq!(keys[1].columns, ["id"]);
    }

    #[test]
    fn stem_names_the_table_before_headings() {
        let keys = keys_in("Unique key - a and b\n", "events", "events.md");
        assert_eq!(keys[0].table_text, "events");
        assert_eq!(keys[0].columns, ["a", "b"]);
        assert!(keys_in("Primary key: a b c\n", "t", "t.md").is_empty());
    }
}
