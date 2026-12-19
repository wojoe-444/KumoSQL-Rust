//! Finds the line of a fragment in a model's file. The syntax tree has no source positions, so
//! the printed fragment is searched for in the file text with whitespace, case and backticks
//! ignored. A fragment that occurs more than once (or not at all) has no line: never a wrong one.

use std::collections::HashMap;
use std::rc::Rc;

use kumosql_pipeline::Pipeline;

use super::definition::SourceLocation;

struct Prepared {
    file: String,
    text: String,
    /// The 1-based line of each byte of `text`.
    lines: Vec<u32>,
}

/// Whitespace, backticks and case removed; the line of each kept byte.
fn squash(raw: &str) -> (String, Vec<u32>) {
    let mut text = String::new();
    let mut lines = Vec::new();
    let mut line: u32 = 1;
    for ch in raw.chars() {
        if ch == '\n' {
            line = line.saturating_add(1);
        }
        if ch.is_whitespace() || ch == '`' {
            continue;
        }
        for lower in ch.to_lowercase() {
            let before = text.len();
            text.push(lower);
            lines.extend(std::iter::repeat_n(line, text.len() - before));
        }
    }
    (text, lines)
}

pub(crate) struct Locator<'a> {
    pipeline: &'a Pipeline,
    cache: HashMap<String, Option<Rc<Prepared>>>,
}

impl<'a> Locator<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        Locator {
            pipeline,
            cache: HashMap::new(),
        }
    }

    fn prepared(&mut self, model: &str) -> Option<Rc<Prepared>> {
        if let Some(found) = self.cache.get(model) {
            return found.clone();
        }
        let prepared = self.pipeline.models.get(model).and_then(|m| {
            let file = m.path.clone()?;
            let (text, lines) = squash(&m.raw_text);
            Some(Rc::new(Prepared { file, text, lines }))
        });
        self.cache.insert(model.to_string(), prepared.clone());
        prepared
    }

    /// The line of `fragment` in `model`'s file, when it occurs exactly once.
    pub fn find(&mut self, model: &str, fragment: &str) -> Option<SourceLocation> {
        let prepared = self.prepared(model)?;
        let (needle, _) = squash(fragment);
        if needle.is_empty() {
            return None;
        }
        let first = prepared.text.find(&needle)?;
        // A second occurrence, even overlapping the first, makes the place ambiguous.
        let next = first + prepared.text[first..].chars().next()?.len_utf8();
        if prepared.text[next..].contains(&needle) {
            return None;
        }
        let line = *prepared.lines.get(first)?;
        Some(SourceLocation {
            file: prepared.file.clone(),
            line,
        })
    }

    /// The first of `fragments` that has a line.
    pub fn find_any(&mut self, model: &str, fragments: &[String]) -> Option<SourceLocation> {
        fragments.iter().find_map(|f| self.find(model, f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squash_ignores_space_case_and_ticks() {
        let (a, lines) = squash("SELECT  `x`\n  AS y");
        assert_eq!(a, "selectxasy");
        assert_eq!(lines[0], 1);
        assert_eq!(*lines.last().unwrap(), 2);
    }
}
