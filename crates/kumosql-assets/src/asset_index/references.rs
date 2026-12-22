//! Where a table is named in code, docs, YAML, notebooks and Markdown: the records behind
//! `references(name)` and what a rename acts on.
//!
//! [`scan_text`] reads one file's text and returns a [`Reference`] for every place it names one of
//! the known tables. Each record is exact enough for a rename to act on without searching again:
//!
//! * `path`, `line`, `col`, `end_col`: the file (relative to the source's folder, forward slashes)
//!   and the 1-based line and character columns of the whole reference.
//! * `offset`, `length`, `text`: the **character** offset of the reference in the file's text (as
//!   read as UTF-8, newlines as written) and the exact text there.
//! * `parts`: `(role, start, end)` character offsets of each name part the reference spells, `role`
//!   being `project`, `dataset` or `table` (a dbt `source('raw', 'orders')` spells `source` and
//!   `table`). A rename replaces exactly these spans.
//! * `kind`: `framework_ref` (`${ref("orders")}`, `{{ ref('orders') }}`, and the `dataset` and
//!   `input` names of a Dataform unit test), `framework_source`,
//!   `qualified_name` (`project.dataset.table`, backticks and `project:dataset.table` too),
//!   `partial_name` (`dataset.table`), `config_name` (`name: "orders"` in a SQLX config, a dbt
//!   `alias=`), `yaml_name`, `yaml_key`, `markdown_link` (a link's text, and the file it points
//!   to), `markdown_heading`, `markdown_code` (inline code), `file_name` (a file named after the
//!   table: `offset` and `parts` then count characters in `path`, and `line` is 0) and
//!   `workbook_relation` (a BI workbook data source reads the table).
//! * `form`: which spelling matched: `project.dataset.table`, `dataset.table` or `table`.
//! * `generated`: the file is produced by a tool (dbt's `target/`, a compiled graph, `manifest.json`).
//! * `file_sha256`: the file's hash when it was scanned, so an edit can check it has not changed.
//! * `ambiguity`: how many known tables the same text could name; 1 means unambiguous.
//!
//! Matching ignores case; `text` keeps the spelling found. Bare one-part names are matched only
//! where a tool reads them as a table name (refs, configs, YAML names, Markdown headings, links and
//! inline code, file names), never in prose, so the word "orders" in a sentence is not a reference.

pub use kumosql_core::sha256_bytes_hex as sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

pub const MAX_FILE_BYTES: u64 = 2_000_000;
pub const MAX_FILES: usize = 20_000;
pub const MAX_TOTAL_BYTES: i64 = 200_000_000;

/// The file kind of each suffix read for references.
pub fn file_kind(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let suffix = name.rfind('.').map(|at| name[at..].to_lowercase())?;
    if name.starts_with('.') && name.matches('.').count() == 1 {
        return None; // ".env" has no suffix
    }
    Some(match suffix.as_str() {
        ".sqlx" => "sqlx",
        ".sql" => "sql",
        ".js" => "js",
        ".py" => "python",
        ".yml" | ".yaml" => "yaml",
        ".json" => "json",
        ".md" | ".markdown" => "markdown",
        ".lkml" => "lookml",
        ".malloy" | ".malloysql" | ".malloynb" => "malloy",
        ".txt" => "text",
        ".toml" | ".cfg" | ".ini" => "config",
        ".ipynb" => "notebook",
        ".twb" => "workbook",
        ".sh" => "shell",
        ".tf" => "terraform",
        _ => return None,
    })
}

/// Folders never walked (tools, caches, other repositories).
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    ".venv",
    "venv",
    "env",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    ".idea",
    ".vscode",
    ".dataform",
];
/// Folders a tool writes: scanned, but marked generated.
pub const GENERATED_DIRS: &[&str] = &["target", "dbt_packages", "dbt_modules", "logs", "compiled"];
pub const GENERATED_FILES: &[&str] = &[
    "manifest.json",
    "catalog.json",
    "run_results.json",
    "sources.json",
    "graph.gpickle",
    "semantic_manifest.json",
];
/// YAML keys whose entries name columns, tests, tags or constraints, never tables.
const NOT_TABLES: &[&str] = &[
    "columns",
    "tests",
    "data_tests",
    "tags",
    "constraints",
    "meta",
    "arguments",
    "macros",
    "metrics",
    "dimensions",
    "measures",
    "entities",
];

/// Whether a path is produced by a tool.
pub fn is_generated(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let Some((name, folders)) = parts.split_last() else {
        return false;
    };
    GENERATED_FILES.contains(&name.to_lowercase().as_str())
        || folders
            .iter()
            .any(|f| GENERATED_DIRS.contains(&f.to_lowercase().as_str()))
}

/// One known table and the names a reference may use for it (all folded to lower case).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Target {
    pub asset: String,
    /// `(project, dataset, table)` or fewer, folded.
    pub parts: Vec<String>,
    /// Names a ref() / config / YAML / heading may use: the table, its model names.
    pub ref_names: BTreeSet<String>,
    /// dbt `(source name, table name)`.
    pub sources: BTreeSet<(String, String)>,
}

impl Target {
    pub fn new(asset: &str, parts: &[&str]) -> Self {
        Target {
            asset: asset.to_string(),
            parts: parts.iter().map(|p| p.to_lowercase()).collect(),
            ref_names: BTreeSet::new(),
            sources: BTreeSet::new(),
        }
    }

    pub fn table(&self) -> &str {
        self.parts.last().map(String::as_str).unwrap_or("")
    }
}

/// One place a known table is named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    pub asset: String,
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub end_col: usize,
    pub offset: usize,
    pub length: usize,
    pub text: String,
    pub parts: Vec<(String, usize, usize)>,
    pub kind: String,
    pub form: String,
    pub file_kind: String,
    pub generated: bool,
    pub file_sha256: String,
    pub context: String,
    pub ambiguity: usize,
}

/// Lookups from every spelling to the known tables it may name.
#[derive(Debug, Clone, Default)]
pub struct NameBook {
    pub full: BTreeMap<Vec<String>, BTreeSet<String>>,
    pub pair: BTreeMap<Vec<String>, BTreeSet<String>>,
    pub bare: BTreeMap<String, BTreeSet<String>>,
    pub ref_pair: BTreeMap<Vec<String>, BTreeSet<String>>,
    pub source: BTreeMap<(String, String), BTreeSet<String>>,
}

impl NameBook {
    pub fn new<'a>(targets: impl IntoIterator<Item = &'a Target>) -> Self {
        let mut book = NameBook::default();
        for target in targets {
            let parts = &target.parts;
            if parts.len() == 3 {
                book.full
                    .entry(parts.clone())
                    .or_default()
                    .insert(target.asset.clone());
            }
            if parts.len() >= 2 {
                let tail = parts[parts.len() - 2..].to_vec();
                book.pair
                    .entry(tail.clone())
                    .or_default()
                    .insert(target.asset.clone());
                book.ref_pair
                    .entry(tail)
                    .or_default()
                    .insert(target.asset.clone());
            }
            let mut names: BTreeSet<&str> = target.ref_names.iter().map(String::as_str).collect();
            names.insert(target.table());
            for name in names {
                if !name.is_empty() && !name.contains('*') {
                    book.bare
                        .entry(name.to_string())
                        .or_default()
                        .insert(target.asset.clone());
                }
            }
            for pair in &target.sources {
                book.source
                    .entry(pair.clone())
                    .or_default()
                    .insert(target.asset.clone());
            }
        }
        book
    }

    pub fn is_empty(&self) -> bool {
        self.bare.is_empty() && self.full.is_empty() && self.pair.is_empty()
    }

    fn bare_of(&self, name: &str) -> BTreeSet<String> {
        self.bare
            .get(&name.to_lowercase())
            .cloned()
            .unwrap_or_default()
    }
}

// --------------------------------------------------------------------------- character helpers

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_space(c: char) -> bool {
    c.is_whitespace()
}

fn text_of(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

fn starts_with(chars: &[char], at: usize, word: &str) -> bool {
    (at..)
        .zip(word.chars())
        .all(|(i, c)| chars.get(i) == Some(&c))
}

fn skip_spaces(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && is_space(chars[i]) {
        i += 1;
    }
    i
}

/// `q name q` at `i` with `q` one of `quotes` and the name free of every quote and newline: the
/// name's span and the offset after the closing quote.
fn quoted(chars: &[char], i: usize, quotes: &[char]) -> Option<(usize, usize, usize)> {
    let q = *chars.get(i)?;
    if !quotes.contains(&q) {
        return None;
    }
    let start = i + 1;
    let mut j = start;
    while j < chars.len() && !quotes.contains(&chars[j]) && chars[j] != '\n' {
        j += 1;
    }
    if j == start || chars.get(j) != Some(&q) {
        return None;
    }
    Some((start, j, j + 1))
}

fn lower(text: &str) -> String {
    text.to_lowercase()
}

// ------------------------------------------------------------------------------------- patterns

struct RefMatch {
    start: usize,
    end: usize,
    a: (usize, usize),
    b: Option<(usize, usize)>,
}

/// The tables that a Dataform unit test names: the one it checks (`dataset: "a"`) and those it
/// gives rows for (`input "a" {`, `input "ds", "a" {`). None in another file.
fn unit_test_names(text: &str) -> Vec<RefMatch> {
    static TEST: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    let test = TEST.get_or_init(|| {
        Regex::new(r#"config\s*\{[^{}]*\btype\s*:\s*["']test["']"#).expect("valid regex")
    });
    let name = NAME.get_or_init(|| {
        Regex::new(
            r#"(?m)\bdataset\s*:\s*["']([^"'\n]+)["']|^\s*(input\s+"([^"\n]+)"(?:\s*,\s*"([^"\n]+)")?)\s*\{"#,
        )
        .expect("valid regex")
    });
    if !test.is_match(text) {
        return Vec::new();
    }
    let at = |byte: usize| text[..byte].chars().count();
    let span = |m: regex::Match<'_>| (at(m.start()), at(m.end()));
    name.captures_iter(text)
        .filter_map(|found| {
            let whole = span(found.get(2).or(found.get(0))?);
            Some(RefMatch {
                start: whole.0,
                end: whole.1,
                a: span(found.get(1).or(found.get(3))?),
                b: found.get(4).map(span),
            })
        })
        .collect()
}

/// `ref("a")`, `ref('a', 'b')`, `resolve(...)` not preceded by a word character, `.` or `$`.
fn find_refs(chars: &[char], function: &str, quotes: &[char], two_required: bool) -> Vec<RefMatch> {
    let mut out = Vec::new();
    let mut i = 0;
    let n = chars.len();
    while i < n {
        let open = function.chars().count();
        if !starts_with(chars, i, function) || chars.get(i + open) != Some(&'(') {
            i += 1;
            continue;
        }
        if i > 0 && (is_word(chars[i - 1]) || chars[i - 1] == '.' || chars[i - 1] == '$') {
            i += 1;
            continue;
        }
        let j = skip_spaces(chars, i + open + 1);
        let Some((a_start, a_end, after_a)) = quoted(chars, j, quotes) else {
            i += 1;
            continue;
        };
        // with a second argument
        let mut found: Option<RefMatch> = None;
        let k = skip_spaces(chars, after_a);
        if chars.get(k) == Some(&',') {
            let k = skip_spaces(chars, k + 1);
            if let Some((b_start, b_end, after_b)) = quoted(chars, k, quotes) {
                let close = skip_spaces(chars, after_b);
                if chars.get(close) == Some(&')') {
                    found = Some(RefMatch {
                        start: i,
                        end: close + 1,
                        a: (a_start, a_end),
                        b: Some((b_start, b_end)),
                    });
                }
            }
        }
        if found.is_none() && !two_required {
            let close = skip_spaces(chars, after_a);
            if chars.get(close) == Some(&')') {
                found = Some(RefMatch {
                    start: i,
                    end: close + 1,
                    a: (a_start, a_end),
                    b: None,
                });
            }
        }
        match found {
            Some(m) => {
                i = m.end;
                out.push(m);
            }
            None => i += 1,
        }
    }
    out
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// One segment of a qualified name at `i`: `` `...` `` or an identifier; its end.
fn segment(chars: &[char], i: usize) -> Option<usize> {
    let c = *chars.get(i)?;
    if c == '`' {
        let mut j = i + 1;
        while j < chars.len() && chars[j] != '`' && chars[j] != '\n' {
            j += 1;
        }
        if j == i + 1 || chars.get(j) != Some(&'`') {
            return None;
        }
        return Some(j + 1);
    }
    if !is_ident_start(c) {
        return None;
    }
    let mut j = i + 1;
    while j < chars.len() && is_ident_char(chars[j]) {
        j += 1;
    }
    Some(j)
}

/// Hard-coded names: `a.b.c`, `` `a.b.c` ``, `` `a`.`b`.`c` ``, `a:b.c`, standing alone (not part of
/// a longer dotted name).
fn find_qualified(chars: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if i > 0 {
            let p = chars[i - 1];
            if is_word(p) || matches!(p, '`' | '.' | '-' | '$') {
                i += 1;
                continue;
            }
        }
        let Some(first) = segment(chars, i) else {
            i += 1;
            continue;
        };
        let mut ends = vec![first];
        let mut at = first;
        while ends.len() < 3 {
            match chars.get(at) {
                Some('.') | Some(':') => match segment(chars, at + 1) {
                    Some(end) => {
                        ends.push(end);
                        at = end;
                    }
                    None => break,
                },
                _ => break,
            }
        }
        let ok = |end: usize| {
            let next = chars.get(end).copied();
            if next.is_some_and(|c| is_word(c) || c == '`' || c == '-') {
                return false;
            }
            !(next == Some('.') && chars.get(end + 1).is_some_and(|&c| is_word(c) || c == '`'))
        };
        match ends.iter().rev().find(|&&end| ok(end)) {
            Some(&end) => {
                out.push((i, end));
                i = end;
            }
            None => i += 1,
        }
    }
    out
}

/// `[(name, start, end), ...]` for each part of `a.b.c`, `` `a.b.c` ``, `` `a`.`b`.`c` `` or `a:b.c`.
fn split_qualified(
    chars: &[char],
    start: usize,
    end: usize,
) -> Option<Vec<(String, usize, usize)>> {
    let mut pieces = Vec::new();
    let mut i = start;
    while i < end {
        let c = chars[i];
        if c == '`' {
            let close = (i + 1..end).find(|&j| chars[j] == '`')?;
            let mut j = i + 1;
            while j < close {
                if chars[j] == '.' || chars[j] == ':' {
                    j += 1;
                    continue;
                }
                let begin = j;
                while j < close && chars[j] != '.' && chars[j] != ':' {
                    j += 1;
                }
                let raw = text_of(chars, begin, j);
                let name = raw.trim().to_string();
                pieces.push((name, begin, j));
            }
            i = close + 1;
        } else if c == '.' || c == ':' {
            i += 1;
        } else {
            let begin = i;
            while i < end
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '-')
            {
                i += 1;
            }
            if i == begin {
                return None;
            }
            pieces.push((text_of(chars, begin, i), begin, i));
        }
    }
    if pieces.len() > 3 || pieces.iter().any(|(name, _, _)| name.is_empty()) {
        return None;
    }
    Some(pieces)
}

fn split_names(text: &str) -> Vec<String> {
    text.replace('`', "")
        .split(['.', ':'])
        .filter(|p| !p.is_empty())
        .map(lower)
        .collect()
}

fn form_of(text: &str) -> &'static str {
    match split_names(text).len() {
        3 => "project.dataset.table",
        2 => "dataset.table",
        _ => "table",
    }
}

fn dotted(book: &NameBook, text: &str) -> BTreeSet<String> {
    let names = split_names(text);
    match names.len() {
        3 => book.full.get(&names).cloned().unwrap_or_default(),
        2 => book.pair.get(&names).cloned().unwrap_or_default(),
        1 => book.bare.get(&names[0]).cloned().unwrap_or_default(),
        _ => BTreeSet::new(),
    }
}

/// Tables a heading or link text names: a qualified name, or exactly a table or model name.
fn named(book: &NameBook, text: &str) -> BTreeSet<String> {
    let text = text.trim().trim_matches('`').trim();
    if text.is_empty() || text.contains(' ') {
        return BTreeSet::new();
    }
    if text.contains('.') || text.contains(':') {
        dotted(book, text)
    } else {
        book.bare_of(text)
    }
}

fn parts_of(chars: &[char], start: usize, end: usize) -> Vec<(String, usize, usize)> {
    let pieces = split_qualified(chars, start, end)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| vec![(text_of(chars, start, end), start, end)]);
    let roles: &[&str] = match pieces.len().min(3) {
        3 => &["project", "dataset", "table"],
        2 => &["dataset", "table"],
        _ => &["table"],
    };
    let tail = &pieces[pieces.len().saturating_sub(3)..];
    roles
        .iter()
        .zip(tail)
        .map(|(role, (_, s, e))| (role.to_string(), *s, *e))
        .collect()
}

struct Line {
    start: usize,
    /// Just before the `\n` (or the end of the text).
    end: usize,
}

fn lines(chars: &[char]) -> Vec<Line> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' {
            out.push(Line { start, end: i });
            start = i + 1;
        }
    }
    out.push(Line {
        start,
        end: chars.len(),
    });
    out
}

/// A Markdown link: the whole match, its text and its target, as character spans.
type LinkMatch = ((usize, usize), (usize, usize), (usize, usize));

/// Markdown links `[text](target "title")` not preceded by `!`: the match, the text and the target.
fn find_links(chars: &[char], from: usize, to: usize) -> Vec<LinkMatch> {
    let mut out = Vec::new();
    let mut i = from;
    while i < to {
        if chars[i] != '[' || (i > 0 && chars[i - 1] == '!') {
            i += 1;
            continue;
        }
        let text_start = i + 1;
        let mut j = text_start;
        while j < to && chars[j] != ']' && chars[j] != '\n' && j - text_start < 201 {
            j += 1;
        }
        let text_len = j - text_start;
        if !(1..=200).contains(&text_len)
            || chars.get(j) != Some(&']')
            || chars.get(j + 1) != Some(&'(')
        {
            i += 1;
            continue;
        }
        let target_start = j + 2;
        let mut k = target_start;
        while k < to && chars[k] != ')' && !is_space(chars[k]) && k - target_start < 401 {
            k += 1;
        }
        let target_len = k - target_start;
        if !(1..=400).contains(&target_len) {
            i += 1;
            continue;
        }
        let mut close = k;
        if chars.get(close) != Some(&')') {
            // an optional title: \s+"..."
            let t = skip_spaces(chars, close);
            if t > close && chars.get(t) == Some(&'"') {
                let mut u = t + 1;
                while u < to && chars[u] != '"' && chars[u] != '\n' {
                    u += 1;
                }
                if chars.get(u) == Some(&'"') && chars.get(u + 1) == Some(&')') {
                    close = u + 1;
                }
            }
        }
        if chars.get(close) != Some(&')') {
            i += 1;
            continue;
        }
        out.push(((i, close + 1), (text_start, j), (target_start, k)));
        i = close + 1;
    }
    out
}

/// The target of the Markdown link whose target holds `offset` (a character offset), before any
/// `#anchor`; `None` elsewhere.
pub fn link_target(text: &str, offset: usize) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if offset >= chars.len() {
        return None;
    }
    let start = chars[..offset]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |p| p + 1);
    let end = chars[offset..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(chars.len(), |p| offset + p);
    for (_, _, (ts, te)) in find_links(&chars, start, end) {
        if ts <= offset && offset < te {
            let target = text_of(&chars, ts, te);
            return Some(target.split('#').next().unwrap_or("").to_string());
        }
    }
    None
}

fn file_stem(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(at) if at > 0 => name[..at].to_string(),
        _ => name.to_string(),
    }
}

fn has_scheme(target: &str) -> bool {
    // ^[a-z]+:
    match target.find(':') {
        Some(at) if at > 0 => target[..at].chars().all(|c| c.is_ascii_lowercase()),
        _ => false,
    }
}

// ------------------------------------------------------------------------------ scanning one text

struct Scanner<'a> {
    chars: Vec<char>,
    line_starts: Vec<usize>,
    path: &'a str,
    file_kind: &'a str,
    generated: bool,
    digest: &'a str,
    found: Vec<Reference>,
    taken: Vec<(usize, usize)>,
}

impl Scanner<'_> {
    fn location(&self, offset: usize) -> (usize, usize, String) {
        let line = self.line_starts.partition_point(|&s| s <= offset);
        let start = self.line_starts[line - 1];
        let end = self.chars[start..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(self.chars.len(), |p| start + p);
        let context: String = text_of(&self.chars, start, end)
            .trim()
            .chars()
            .take(160)
            .collect();
        (line, offset - start + 1, context)
    }

    fn add(
        &mut self,
        assets: BTreeSet<String>,
        start: usize,
        end: usize,
        parts: Vec<(String, usize, usize)>,
        kind: &str,
        form: &str,
    ) {
        if assets.is_empty() {
            return;
        }
        let at = self.taken.partition_point(|&(s, _)| s <= start);
        if (at > 0 && self.taken[at - 1].1 > start)
            || (at < self.taken.len() && self.taken[at].0 < end)
        {
            return; // overlaps a reference already reported (a qualified name inside a ref, a link's text)
        }
        self.taken.insert(at, (start, end));
        let (line, col, context) = self.location(start);
        let count = assets.len();
        for asset in assets {
            self.found.push(Reference {
                asset,
                path: self.path.to_string(),
                line,
                col,
                end_col: col + (end - start),
                offset: start,
                length: end - start,
                text: text_of(&self.chars, start, end),
                parts: parts.clone(),
                kind: kind.to_string(),
                form: form.to_string(),
                file_kind: self.file_kind.to_string(),
                generated: self.generated,
                file_sha256: self.digest.to_string(),
                context: context.clone(),
                ambiguity: count,
            });
        }
    }
}

fn inside(position: usize, spans: &[(usize, usize)]) -> bool {
    spans.iter().any(|&(s, e)| s <= position && position < e)
}

/// Every reference to a known table in `text` (one file), in file order.
pub fn scan_text(
    text: &str,
    book: &NameBook,
    path: &str,
    kind_of_file: Option<&str>,
    generated: Option<bool>,
    digest: &str,
) -> Vec<Reference> {
    let kind_of_file = kind_of_file.or_else(|| file_kind(path)).unwrap_or("text");
    let generated = generated.unwrap_or_else(|| is_generated(path));
    let chars: Vec<char> = text.chars().collect();
    let mut line_starts = vec![0];
    line_starts.extend(
        chars
            .iter()
            .enumerate()
            .filter(|(_, &c)| c == '\n')
            .map(|(i, _)| i + 1),
    );
    let mut s = Scanner {
        chars,
        line_starts,
        path,
        file_kind: kind_of_file,
        generated,
        digest,
        found: Vec::new(),
        taken: Vec::new(),
    };
    let markdown = kind_of_file == "markdown";

    // framework refs first: their quoted names would otherwise not be seen as one reference
    if !markdown || text.contains("ref(") {
        let mut refs = find_refs(&s.chars, "ref", &['"', '\'', '`'], false);
        refs.extend(find_refs(&s.chars, "resolve", &['"', '\'', '`'], false));
        if path.to_lowercase().ends_with(".sqlx") {
            refs.extend(unit_test_names(text));
        }
        refs.sort_by_key(|m| m.start);
        for m in refs {
            let a_raw = text_of(&s.chars, m.a.0, m.a.1);
            let a = a_raw.trim().to_string();
            let b =
                m.b.map(|(bs, be)| text_of(&s.chars, bs, be).trim().to_string())
                    .unwrap_or_default();
            if !b.is_empty() {
                let (bs, be) = m.b.expect("present");
                let pair = vec![lower(&a), lower(&b)];
                let assets = book.ref_pair.get(&pair).cloned().unwrap_or_default();
                if !assets.is_empty() {
                    let parts = vec![
                        ("dataset".to_string(), m.a.0, m.a.1),
                        ("table".to_string(), bs, be),
                    ];
                    s.add(
                        assets,
                        m.start,
                        m.end,
                        parts,
                        "framework_ref",
                        "dataset.table",
                    );
                    continue;
                }
                // dbt: ref('package', 'model')
                let assets = book.bare_of(&b);
                s.add(
                    assets,
                    m.start,
                    m.end,
                    vec![("table".to_string(), bs, be)],
                    "framework_ref",
                    "table",
                );
                continue;
            }
            let parts = vec![("table".to_string(), m.a.0, m.a.1)];
            if a.contains('.') {
                s.add(
                    dotted(book, &a),
                    m.start,
                    m.end,
                    parts,
                    "framework_ref",
                    form_of(&a),
                );
                continue;
            }
            s.add(
                book.bare_of(&a),
                m.start,
                m.end,
                parts,
                "framework_ref",
                "table",
            );
        }
        for m in find_refs(&s.chars, "source", &['"', '\''], true) {
            let (bs, be) = m.b.expect("two arguments");
            let pair = (
                lower(text_of(&s.chars, m.a.0, m.a.1).trim()),
                lower(text_of(&s.chars, bs, be).trim()),
            );
            let assets = book.source.get(&pair).cloned().unwrap_or_default();
            let parts = vec![
                ("source".to_string(), m.a.0, m.a.1),
                ("table".to_string(), bs, be),
            ];
            s.add(assets, m.start, m.end, parts, "framework_source", "table");
        }
    }

    let mut links: Vec<(usize, usize)> = Vec::new();
    let mut headings: Vec<(usize, usize)> = Vec::new();
    let mut fenced: Vec<(usize, usize)> = Vec::new();
    let all_lines = lines(&s.chars);
    if markdown {
        let fences: Vec<usize> = all_lines
            .iter()
            .filter(|l| {
                starts_with(&s.chars, l.start, "```") || starts_with(&s.chars, l.start, "~~~")
            })
            .map(|l| l.start)
            .collect();
        fenced = fences
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| (c[0], c[1]))
            .collect();
        let total = s.chars.len();
        for ((ms, me), (ts, te), (gs, ge)) in find_links(&s.chars, 0, total) {
            if inside(ms, &fenced) {
                continue;
            }
            links.push((ms, me));
            let raw = text_of(&s.chars, ts, te);
            let label = raw.trim().trim_matches('`').to_string();
            let label_start = if label.is_empty() {
                ts
            } else {
                ts + raw
                    .find(&label)
                    .map(|b| raw[..b].chars().count())
                    .unwrap_or(0)
            };
            let label_end = label_start + label.chars().count();
            if !label.is_empty() {
                let assets = named(book, &label);
                if !assets.is_empty() {
                    let parts = parts_of(&s.chars, label_start, label_end);
                    s.add(
                        assets,
                        label_start,
                        label_end,
                        parts,
                        "markdown_link",
                        form_of(&label),
                    );
                }
            }
            // the file a link points to as well, even when its text names the table: a rename
            // must change both
            let target_text = text_of(&s.chars, gs, ge);
            let target = target_text.split('#').next().unwrap_or("").to_string();
            let stem = if !target.is_empty() && !has_scheme(&target) {
                file_stem(&target)
            } else {
                String::new()
            };
            if !stem.is_empty() {
                let assets = book.bare_of(&stem);
                if !assets.is_empty() {
                    let byte = target.rfind(&stem).unwrap_or(0);
                    let begin = gs + target[..byte].chars().count();
                    let end = begin + stem.chars().count();
                    s.add(
                        assets,
                        begin,
                        end,
                        vec![("table".to_string(), begin, end)],
                        "markdown_link",
                        "table",
                    );
                }
            }
        }
        for line in &all_lines {
            let Some((text_start, text_end)) = heading(&s.chars, line) else {
                continue;
            };
            if inside(line.start, &fenced) {
                continue;
            }
            headings.push((line.start, line.end));
            let raw = text_of(&s.chars, text_start, text_end);
            let heading = raw.trim().trim_matches('`').trim().to_string();
            if heading.is_empty() {
                continue;
            }
            let begin = text_start
                + raw
                    .find(&heading)
                    .map(|b| raw[..b].chars().count())
                    .unwrap_or(0);
            let end = begin + heading.chars().count();
            let assets = named(book, &heading);
            if !assets.is_empty() {
                let parts = parts_of(&s.chars, begin, end);
                s.add(
                    assets,
                    begin,
                    end,
                    parts,
                    "markdown_heading",
                    form_of(&heading),
                );
            }
        }
    }

    // hard-coded qualified names, everywhere (in Markdown too: prose, tables, code blocks)
    for (start, end) in find_qualified(&s.chars) {
        let written = text_of(&s.chars, start, end);
        if !written.contains('.') && !written.contains(':') && !written.contains('`') {
            continue;
        }
        let Some(pieces) = split_qualified(&s.chars, start, end) else {
            continue;
        };
        if pieces.len() < 2 {
            continue;
        }
        let names: Vec<String> = pieces.iter().map(|(n, _, _)| lower(n)).collect();
        let (assets, roles): (BTreeSet<String>, &[&str]) = if names.len() == 3 {
            (
                book.full.get(&names).cloned().unwrap_or_default(),
                &["project", "dataset", "table"],
            )
        } else {
            let mut found = book.pair.get(&names).cloned().unwrap_or_default();
            // a dataset.table that is the tail of a longer name (other-project.dataset.table) is not this table
            if start > 0 && matches!(s.chars[start - 1], '.' | ':') {
                found.clear();
            }
            (found, &["dataset", "table"])
        };
        if assets.is_empty() {
            continue;
        }
        let mut kind = if names.len() == 3 {
            "qualified_name"
        } else {
            "partial_name"
        };
        if inside(start, &links) {
            kind = "markdown_link";
        } else if inside(start, &headings) {
            kind = "markdown_heading";
        }
        let parts = roles
            .iter()
            .zip(&pieces)
            .map(|(role, (_, ps, pe))| (role.to_string(), *ps, *pe))
            .collect();
        let form = if names.len() == 3 {
            "project.dataset.table"
        } else {
            "dataset.table"
        };
        s.add(assets, start, end, parts, kind, form);
    }

    if matches!(kind_of_file, "sqlx" | "js" | "sql") {
        // a SQLX config's name:, a dbt config(alias=...); never a Python keyword argument
        for (vs, ve) in find_config_names(&s.chars) {
            let value = text_of(&s.chars, vs, ve);
            let assets = book.bare_of(value.trim());
            s.add(
                assets,
                vs,
                ve,
                vec![("table".to_string(), vs, ve)],
                "config_name",
                "table",
            );
        }
    }

    if kind_of_file == "yaml" {
        let mut keyed: Vec<(usize, String)> = Vec::new();
        for line in &all_lines {
            let Some(y) = yaml_line(&s.chars, line) else {
                continue;
            };
            let raw_key = text_of(&s.chars, y.key.0, y.key.1);
            let key = raw_key.trim_matches(['"', '\'']).to_string();
            let value_raw = y
                .value
                .map(|(vs, ve)| text_of(&s.chars, vs, ve))
                .unwrap_or_default();
            let value = value_raw.trim().trim_matches(['"', '\'']).to_string();
            while keyed.last().is_some_and(|(i, _)| *i >= y.indent) {
                keyed.pop();
            }
            let parent = keyed.last().map(|(_, k)| lower(k)).unwrap_or_default();
            keyed.push((y.indent, key.clone()));
            if NOT_TABLES.contains(&parent.as_str()) {
                continue; // a column, test or tag named like a table is not a reference to it
            }
            if !value.is_empty()
                && ["name", "identifier", "alias", "table", "model"].contains(&lower(&key).as_str())
            {
                let (vs, _) = y.value.expect("a value");
                let begin = vs
                    + value_raw
                        .find(&value)
                        .map(|b| value_raw[..b].chars().count())
                        .unwrap_or(0);
                let end = begin + value.chars().count();
                let assets = if value.contains('.') {
                    dotted(book, &value)
                } else {
                    book.bare_of(&value)
                };
                let parts = parts_of(&s.chars, begin, end);
                s.add(assets, begin, end, parts, "yaml_name", form_of(&value));
            } else if value.is_empty() {
                let assets = book.bare_of(&key);
                if !assets.is_empty() {
                    let begin = y.key.0 + usize::from(raw_key.starts_with(['"', '\'']));
                    let end = begin + key.chars().count();
                    s.add(
                        assets,
                        begin,
                        end,
                        vec![("table".to_string(), begin, end)],
                        "yaml_key",
                        "table",
                    );
                }
            }
        }
    }

    if markdown {
        for (cs, ce, match_start) in find_inline_code(&s.chars) {
            let raw = text_of(&s.chars, cs, ce);
            let code = raw.trim();
            if code.contains('.') || code.is_empty() || inside(match_start, &fenced) {
                continue;
            }
            let assets = book.bare_of(code);
            s.add(
                assets,
                cs,
                ce,
                vec![("table".to_string(), cs, ce)],
                "markdown_code",
                "table",
            );
        }
    }

    let mut found = s.found;
    found.sort_by(|a, b| (a.offset, &a.asset).cmp(&(b.offset, &b.asset)));
    found
}

/// `^#{1,6}[ \t]+(text)[ \t]*#*[ \t]*$` on one line: the span of the heading's text.
fn heading(chars: &[char], line: &Line) -> Option<(usize, usize)> {
    let mut i = line.start;
    while i < line.end && chars[i] == '#' {
        i += 1;
    }
    let marks = i - line.start;
    if !(1..=6).contains(&marks) || i >= line.end || !matches!(chars[i], ' ' | '\t') {
        return None;
    }
    while i < line.end && matches!(chars[i], ' ' | '\t') {
        i += 1;
    }
    if i >= line.end {
        // only blanks after the marks: the text is the last blank
        return Some((line.end - 1, line.end));
    }
    let mut end = line.end;
    while end > i && matches!(chars[end - 1], ' ' | '\t') {
        end -= 1;
    }
    while end > i && chars[end - 1] == '#' {
        end -= 1;
    }
    while end > i && matches!(chars[end - 1], ' ' | '\t') {
        end -= 1;
    }
    if end == i {
        end = i + 1;
    }
    Some((i, end))
}

struct YamlLine {
    indent: usize,
    key: (usize, usize),
    value: Option<(usize, usize)>,
}

/// `^(indent)(key)[ \t]*:(?:[ \t]+(value))?[ \t]*(#...)?\r?$` on one line.
fn yaml_line(chars: &[char], line: &Line) -> Option<YamlLine> {
    let end = if line.end > line.start && chars[line.end - 1] == '\r' {
        line.end - 1
    } else {
        line.end
    };
    let mut i = line.start;
    while i < end && matches!(chars[i], ' ' | '\t') {
        i += 1;
    }
    if i < end && chars[i] == '-' && i + 1 < end && matches!(chars[i + 1], ' ' | '\t') {
        i += 1;
        while i < end && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
    }
    let indent = i - line.start;
    let key_start = i;
    let key_end = match chars.get(i) {
        Some(&q) if q == '"' || q == '\'' => {
            let mut j = i + 1;
            while j < end && chars[j] != q {
                j += 1;
            }
            if j >= end || j == i + 1 {
                return None;
            }
            j + 1
        }
        _ => {
            let mut j = i;
            while j < end && (is_word(chars[j]) || chars[j] == '-') {
                j += 1;
            }
            if j == i {
                return None;
            }
            j
        }
    };
    let mut j = key_end;
    while j < end && matches!(chars[j], ' ' | '\t') {
        j += 1;
    }
    if chars.get(j) != Some(&':') || j >= end {
        return None;
    }
    j += 1;
    let rest_start = j;
    let hash = (rest_start..end).find(|&k| chars[k] == '#').unwrap_or(end);
    let mut value = None;
    if rest_start < end && matches!(chars[rest_start], ' ' | '\t') {
        let mut v = rest_start;
        while v < hash && matches!(chars[v], ' ' | '\t') {
            v += 1;
        }
        let mut ve = hash;
        while ve > v && matches!(chars[ve - 1], ' ' | '\t') {
            ve -= 1;
        }
        value = Some((v, ve));
    } else {
        // no blank after the colon: only blanks or a comment may follow
        let mut k = rest_start;
        while k < end && matches!(chars[k], ' ' | '\t') {
            k += 1;
        }
        if k < end && chars[k] != '#' {
            return None;
        }
    }
    Some(YamlLine {
        indent,
        key: (key_start, key_end),
        value,
    })
}

/// `(name|alias)\s*[:=]\s*(q)(value)(q)` not preceded by a word character, `$` or `.`: value spans.
fn find_config_names(chars: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let key_len = if starts_with(chars, i, "name") {
            4
        } else if starts_with(chars, i, "alias") {
            5
        } else {
            i += 1;
            continue;
        };
        if i > 0 && (is_word(chars[i - 1]) || chars[i - 1] == '$' || chars[i - 1] == '.') {
            i += 1;
            continue;
        }
        let j = skip_spaces(chars, i + key_len);
        if !matches!(chars.get(j), Some(':') | Some('=')) {
            i += 1;
            continue;
        }
        let k = skip_spaces(chars, j + 1);
        match quoted(chars, k, &['"', '\'']) {
            Some((vs, ve, after)) => {
                out.push((vs, ve));
                i = after;
            }
            None => i += 1,
        }
    }
    out
}

/// Inline code `` `code` `` (not part of a longer run of backticks): the code span and the match start.
fn find_inline_code(chars: &[char]) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' || (i > 0 && chars[i - 1] == '`') {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut j = start;
        while j < chars.len() && chars[j] != '`' && chars[j] != '\n' && j - start < 201 {
            j += 1;
        }
        let len = j - start;
        if (1..=200).contains(&len) && chars.get(j) == Some(&'`') && chars.get(j + 1) != Some(&'`')
        {
            out.push((start, j, i));
            i = j + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// A file named after a table (`definitions/orders.sqlx`, `models/orders.sql`, `docs/orders.md`).
pub fn file_name_references(
    path: &str,
    book: &NameBook,
    kind_of_file: &str,
    generated: bool,
    digest: &str,
) -> Vec<Reference> {
    if !matches!(
        kind_of_file,
        "sqlx" | "sql" | "yaml" | "markdown" | "python" | "js"
    ) {
        return Vec::new();
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = file_stem(path);
    let assets = book.bare_of(&stem);
    if assets.is_empty() {
        return Vec::new();
    }
    let begin = path.chars().count() - name.chars().count();
    let length = stem.chars().count();
    let count = assets.len();
    assets
        .into_iter()
        .map(|asset| Reference {
            asset,
            path: path.to_string(),
            line: 0,
            col: 0,
            end_col: 0,
            offset: begin,
            length,
            text: name.to_string(),
            parts: vec![("table".to_string(), begin, begin + length)],
            kind: "file_name".into(),
            form: "table".into(),
            file_kind: kind_of_file.to_string(),
            generated,
            file_sha256: digest.to_string(),
            context: String::new(),
            ambiguity: count,
        })
        .collect()
}

// ------------------------------------------------------------------------------- walking folders

/// One file a walk saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSeen {
    /// Relative to the root, forward slashes (absolute for a root outside the source's folder).
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub kind: String,
    pub generated: bool,
    pub scanned: bool,
}

/// What a walk found.
#[derive(Debug, Clone, Default)]
pub struct Walk {
    pub files: Vec<FileSeen>,
    pub references: Vec<Reference>,
    pub too_large: Vec<String>,
    pub unreadable: Vec<String>,
    pub truncated: bool,
}

/// The files under `root` (or `root` itself), with their paths relative to it: each folder's files
/// in name order, then its subfolders in name order; tool folders are skipped.
pub fn files_under(root: &Path) -> Vec<(PathBuf, String)> {
    walk_files(root, true)
}

/// Workbook and notebook folder scans must not follow file links outside the
/// selected tree. The general reference walker also supports linked files.
pub(super) fn walk_files(root: &Path, follow_file_links: bool) -> Vec<(PathBuf, String)> {
    if root.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return vec![(root.to_path_buf(), name)];
    }
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = stack.pop() {
        let Ok(entries) = kumosql_core::fs_paths::read_dir(&folder) else {
            continue;
        };
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with(".git") {
                    dirs.push(name);
                }
            } else if kind.is_file() || (follow_file_links && entry.path().is_file()) {
                files.push(name);
            }
        }
        files.sort();
        dirs.sort();
        for name in files {
            out.push((folder.join(&name), format!("{prefix}{name}")));
        }
        for name in dirs.into_iter().rev() {
            stack.push((folder.join(&name), format!("{prefix}{name}/")));
        }
    }
    out
}

/// The text of a file's bytes: UTF-8 (invalid bytes replaced), a byte order mark dropped.
pub fn decode_text(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
}

pub(super) fn normalize_in_memory_path(raw: &str) -> String {
    let slash = raw.replace('\\', "/");
    let mut trimmed = slash.as_str();
    loop {
        if let Some(rest) = trimmed.strip_prefix("./") {
            trimmed = rest;
        } else if let Some(rest) = trimmed.strip_prefix('/') {
            trimmed = rest;
        } else {
            break;
        }
    }
    trimmed.to_string()
}

pub(super) fn in_skipped_dir(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let Some((_, folders)) = parts.split_last() else {
        return false;
    };
    folders
        .iter()
        .any(|f| SKIP_DIRS.contains(f) || f.starts_with(".git"))
}

#[allow(clippy::too_many_arguments)]
fn scan_decoded_into_walk(
    result: &mut Walk,
    text: &str,
    book: &NameBook,
    label: &str,
    kind: &str,
    generated: bool,
    size: u64,
    digest: &str,
) {
    result.files.push(FileSeen {
        path: label.to_string(),
        size,
        sha256: digest.to_string(),
        kind: kind.into(),
        generated,
        scanned: true,
    });
    if kind == "workbook" {
        return; // a workbook's tables come from its data sources (workbook_relation), not its XML text
    }
    result.references.extend(scan_text(
        text,
        book,
        label,
        Some(kind),
        Some(generated),
        digest,
    ));
    result
        .references
        .extend(file_name_references(label, book, kind, generated, digest));
}

/// Scan every text file under `root` (a folder or one file); paths are relative to `root`, after
/// `label_prefix`. `budget` is the bytes left to read across walks.
pub fn walk_and_scan(root: &Path, book: &NameBook, label_prefix: &str, budget: &mut i64) -> Walk {
    let mut result = Walk::default();
    for (file, relative) in files_under(root) {
        if result.files.len() >= MAX_FILES || *budget <= 0 {
            result.truncated = true;
            break;
        }
        let label = format!("{label_prefix}{relative}");
        let Some(kind) = file_kind(&relative) else {
            continue;
        };
        let generated = is_generated(&relative);
        let size = match kumosql_core::fs_paths::metadata(&file) {
            Ok(meta) => meta.len(),
            Err(_) => {
                result.unreadable.push(label);
                continue;
            }
        };
        if size > MAX_FILE_BYTES {
            result.too_large.push(label.clone());
            result.files.push(FileSeen {
                path: label,
                size,
                sha256: String::new(),
                kind: kind.into(),
                generated,
                scanned: false,
            });
            continue;
        }
        let Ok(data) = kumosql_core::fs_paths::read(&file) else {
            result.unreadable.push(label);
            continue;
        };
        *budget -= data.len() as i64;
        let digest = sha256(&data);
        let text = decode_text(&data);
        scan_decoded_into_walk(
            &mut result,
            &text,
            book,
            &label,
            kind,
            generated,
            size,
            &digest,
        );
    }
    result
}

/// Scan every text file in an in-memory `path -> text` map with zero filesystem I/O, matching
/// [`walk_and_scan`]'s filtering, path normalization, and size/budget limits.
pub fn scan_files_in_memory(
    files: &BTreeMap<String, String>,
    book: &NameBook,
    label_prefix: &str,
    budget: &mut i64,
) -> Walk {
    let mut result = Walk::default();
    let mut entries: Vec<(String, &str)> = files
        .iter()
        .map(|(path, text)| (normalize_in_memory_path(path), text.as_str()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (relative, raw_text) in entries {
        if relative.is_empty() || in_skipped_dir(&relative) || !seen.insert(relative.clone()) {
            continue;
        }
        if result.files.len() >= MAX_FILES || *budget <= 0 {
            result.truncated = true;
            break;
        }
        let label = format!("{label_prefix}{relative}");
        let Some(kind) = file_kind(&relative) else {
            continue;
        };
        let generated = is_generated(&relative);
        let data = raw_text.as_bytes();
        let size = data.len() as u64;
        if size > MAX_FILE_BYTES {
            result.too_large.push(label.clone());
            result.files.push(FileSeen {
                path: label,
                size,
                sha256: String::new(),
                kind: kind.into(),
                generated,
                scanned: false,
            });
            continue;
        }
        *budget -= data.len() as i64;
        let digest = sha256(data);
        let text = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
        scan_decoded_into_walk(
            &mut result,
            text,
            book,
            &label,
            kind,
            generated,
            size,
            &digest,
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book_of(targets: Vec<Target>) -> NameBook {
        NameBook::new(targets.iter())
    }

    fn orders() -> Target {
        let mut t = Target::new("p.ds.orders", &["p", "ds", "orders"]);
        t.ref_names.insert("orders".into());
        t.sources.insert(("raw".into(), "orders".into()));
        t
    }

    fn kinds(found: &[Reference]) -> Vec<(String, String)> {
        found
            .iter()
            .map(|r| (r.kind.clone(), r.form.clone()))
            .collect()
    }

    #[test]
    fn a_unit_test_names_its_tables() {
        let book = book_of(vec![orders()]);
        let test = "config {\n  type: \"test\",\n  dataset: \"orders\"\n}\ninput \"orders\" {\n  SELECT 1 AS é\n}\ninput \"ds\", \"orders\" {\n  SELECT 1\n}\nSELECT 1\n";
        let found = scan_text(test, &book, "definitions/t.sqlx", None, None, "");
        let texts: Vec<&str> = found.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "dataset: \"orders\"",
                "input \"orders\"",
                "input \"ds\", \"orders\""
            ]
        );
        assert!(found.iter().all(|r| r.kind == "framework_ref"));
        // in another action `dataset` is a dataset
        let table = test.replace("\"test\"", "\"table\"");
        assert!(scan_text(&table, &book, "definitions/t.sqlx", None, None, "").is_empty());
    }

    #[test]
    fn scanner_reads_every_reference_form() {
        let book = book_of(vec![orders()]);
        let sql = "SELECT * FROM `p.ds.orders` JOIN `p`.`ds`.`orders` USING (id) JOIN p:ds.orders USING (id) JOIN ds.orders USING (id)\n-- ${ref(\"orders\")} ${ref(\"ds\", \"orders\")} {{ ref('pkg', 'orders') }} {{ source('raw', 'orders') }}\nSELECT other.ds.orders, x.p.ds.orders.y FROM p.ds.orders_v2\n";
        let found = scan_text(sql, &book, "q.sql", None, None, "");
        let expected: Vec<(String, String)> = [
            ("qualified_name", "project.dataset.table"),
            ("qualified_name", "project.dataset.table"),
            ("qualified_name", "project.dataset.table"),
            ("partial_name", "dataset.table"),
            ("framework_ref", "table"),
            ("framework_ref", "dataset.table"),
            ("framework_ref", "table"),
            ("framework_source", "table"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        assert_eq!(kinds(&found), expected);
        let chars: Vec<char> = sql.chars().collect();
        for r in &found {
            assert_eq!(text_of(&chars, r.offset, r.offset + r.length), r.text);
        }
        let yaml = "models:\n  - name: orders\n    columns:\n      - name: id\n  orders:\n    +materialized: table\n";
        let found = scan_text(yaml, &book, "models/schema.yml", None, None, "");
        assert_eq!(
            found.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
            ["yaml_name", "yaml_key"]
        );
        let md = "## orders\n\nSee [the table](models/orders.md) or `orders`. Orders are counted.\n```\nds.orders\n```\n";
        let found = scan_text(md, &book, "README.md", None, None, "");
        assert_eq!(
            found.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
            [
                "markdown_heading",
                "markdown_link",
                "markdown_code",
                "partial_name"
            ]
        );
        assert_eq!(
            scan_text(
                "config { name: \"orders\" }",
                &book,
                "definitions/x.sqlx",
                None,
                None,
                ""
            )[0]
            .kind,
            "config_name"
        );
        assert!(
            scan_text(
                "`p.ds.orders`",
                &book,
                "target/compiled/x.sql",
                None,
                None,
                ""
            )[0]
            .generated
        );
    }

    #[test]
    fn yaml_keys_are_found_in_crlf_files_and_links_record_their_text_and_target() {
        let mut t = Target::new("p.ds.orders", &["p", "ds", "orders"]);
        t.ref_names.insert("orders".into());
        let book = book_of(vec![t]);
        for newline in ["\n", "\r\n"] {
            let yaml = [
                "models:",
                "  shop:",
                "    orders:",
                "      +materialized: table",
                "  - name: orders  # the model",
                "",
            ]
            .join(newline);
            let found = scan_text(&yaml, &book, "dbt_project.yml", None, None, "");
            let got: Vec<(String, String)> = found
                .iter()
                .map(|r| (r.kind.clone(), r.text.clone()))
                .collect();
            assert_eq!(
                got,
                [
                    ("yaml_key".to_string(), "orders".to_string()),
                    ("yaml_name".into(), "orders".into())
                ],
                "{newline:?}"
            );
        }
        let md = "[orders](definitions/orders.sqlx) and [orders](https://example.com/orders)\n";
        let found = scan_text(md, &book, "README.md", None, None, "");
        let got: Vec<(String, usize)> = found.iter().map(|r| (r.kind.clone(), r.col)).collect();
        assert_eq!(
            got,
            [
                ("markdown_link".to_string(), 2),
                ("markdown_link".into(), 22),
                ("markdown_link".into(), 40)
            ]
        );
    }

    #[test]
    fn columns_tags_and_python_keywords_named_like_a_table_are_not_references() {
        let book = book_of(vec![Target::new("p.ds.orders", &["p", "ds", "orders"])]);
        let yaml = [
            "models:",
            "  - name: customers",
            "    columns:",
            "      - name: orders",
            "        tests: [not_null]",
            "    tags:",
            "      - orders",
            "",
        ]
        .join("\n");
        assert!(scan_text(&yaml, &book, "models/schema.yml", None, None, "").is_empty());
        assert!(scan_text(
            "report(name=\"orders\", alias=\"orders\")",
            &book,
            "tools/report.py",
            None,
            None,
            ""
        )
        .is_empty());
        let found = scan_text(
            "{{ config(alias='orders') }}",
            &book,
            "models/x.sql",
            None,
            None,
            "",
        );
        assert_eq!(
            found.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
            ["config_name"]
        );
    }

    #[test]
    fn two_tables_with_one_name_mark_a_bare_ref_ambiguous() {
        let book = book_of(vec![
            Target::new("p.a.orders", &["p", "a", "orders"]),
            Target::new("p.b.orders", &["p", "b", "orders"]),
        ]);
        let found = scan_text("${ref(\"orders\")}", &book, "x.sqlx", None, None, "");
        let assets: BTreeSet<&str> = found.iter().map(|r| r.asset.as_str()).collect();
        assert_eq!(assets, ["p.a.orders", "p.b.orders"].into_iter().collect());
        assert!(found.iter().all(|r| r.ambiguity == 2));
    }

    #[test]
    fn offsets_count_characters_not_bytes() {
        let book = book_of(vec![orders()]);
        let text = "-- résumé\nSELECT * FROM `p.ds.orders`";
        let found = scan_text(text, &book, "x.sql", None, None, "");
        assert_eq!(found[0].offset, 24); // 26 in bytes
        assert_eq!(found[0].parts[2], ("table".to_string(), 30, 36));
    }
}
