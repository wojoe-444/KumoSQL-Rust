//! A small reader for Malloy semantic models: which warehouse table each source reads, which
//! columns it references and which `primary_key` it states.
//!
//! Mirrors `kumosql.malloy_reader` and `kumosql.malloy_keys`. [`read_malloy`] lists the sources of
//! one `.malloy` file:
//!
//! ```text
//! source: sales is duckdb.table('ds.orders') extend {
//!   primary_key: order_id
//!   join_one: customers with customer_id
//!   dimension: week is order_week
//!   measure: revenue is amount.sum()
//!   where: status = 'paid'
//! }
//! source: big_sales is sales extend { where: amount > 100 }
//! ```
//!
//! It is an approximation, not a Malloy compiler: `columns` holds every name an expression uses
//! that the source does not define itself, so a caller intersects it with known columns. What it
//! cannot read (a source from `sql(...)` or a query, a parent not in the file, an unclosed string)
//! is listed in [`MalloySources::unknown`], never skipped silently, and the reader never panics.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Bytes per file read at most.
pub const MAX_FILE: u64 = 1_000_000;
/// Files read at most.
pub const MAX_FILES: usize = 500;
/// Sources followed at most along one chain of `extends` and joins while resolving; a longer
/// chain is cut there and listed in `unknown`.
pub const MAX_CHAIN: usize = 100;
/// The reason a source (or a source it extends) with `rename:`, `accept:`, `except:` or an
/// `include` block carries: the reader does not apply them, so which columns and inherited
/// fields the source still has is not known.
pub const RESHAPED: &str = "rename:, accept:, except: or include changes which fields the source has and is not applied: its columns and inherited fields are not confirmed";

pub(crate) const STATEMENTS: &[&str] = &["source", "query", "run", "import", "explore"];
pub(crate) const BLOCK_KEYWORDS: &[&str] = &[
    "primary_key",
    "dimension",
    "measure",
    "join_one",
    "join_many",
    "join_cross",
    "where",
    "view",
    "rename",
    "accept",
    "except",
    "timezone",
    "declare",
    "query",
    "index",
];
pub(crate) const WORDS: &[&str] = &[
    "is",
    "extend",
    "include",
    "refine",
    "on",
    "with",
    "and",
    "or",
    "not",
    "true",
    "false",
    "null",
    "pick",
    "when",
    "else",
    "then",
    "for",
    "to",
    "in",
    "like",
    "desc",
    "asc",
    "ungrouped",
    "all",
    "exclude",
    "now",
    "from",
    "number",
    "string",
    "date",
    "timestamp",
    "boolean",
    "year",
    "quarter",
    "month",
    "week",
    "day",
    "hour",
    "minute",
    "second",
    "private",
    "public",
    "internal",
    "table",
    "sql",
    "duckdb",
    "bigquery",
    "postgres",
    "snowflake",
    "mysql",
    "trino",
    "presto",
    "motherduck",
    "by",
    "that",
    "this",
    "is_null",
];

/// The `on` or `with` condition of a join as tokens, for planners that read join keys. Never
/// serialized, and ignored when records are compared (a record read back from JSON has none).
#[derive(Debug, Clone, Default)]
pub struct JoinCondition {
    /// The tokens in order (numbers are not kept).
    pub tokens: Vec<String>,
    /// The condition follows `with` (the joined source's primary key), not `on`.
    pub with_key: bool,
}

impl PartialEq for JoinCondition {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for JoinCondition {}

/// A join of a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyJoin {
    pub name: String,
    /// `one`, `many` or `cross`.
    pub kind: String,
    pub table: Option<String>,
    pub source: Option<String>,
    /// Columns read from the joined side.
    pub columns: Vec<String>,
    /// Every column the `on`/`with` condition reads, as written (`customer_id`, `c.id`), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_columns: Vec<String>,
    /// The ancestor source that defines the join; `None` for the source's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
    /// The condition as tokens. Never serialized.
    #[serde(skip)]
    pub condition: JoinCondition,
}

/// One Malloy source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloySource {
    pub name: String,
    /// The table inside `table('...')` (connection prefix removed), or the parent's.
    pub table: Option<String>,
    pub extends: Option<String>,
    pub primary_key: Option<String>,
    /// Names its expressions use that it does not define (sorted, case-insensitively).
    pub columns: Vec<String>,
    pub joins: Vec<MalloyJoin>,
    /// What could not be read about this source.
    pub unknown: Vec<String>,
    pub defines: Vec<String>,
    /// Each `dimension:` and `measure:` definition, a source's own replacing an inherited one of
    /// the same name.
    #[serde(default)]
    pub fields: Vec<MalloyField>,
    /// The source's `where:` conditions as written, inherited ones first.
    #[serde(default)]
    pub filters: Vec<String>,
    /// The query of a source built from `conn.sql("...")` (or inherited from one), as written.
    /// Never serialized: a query may be confidential.
    #[serde(skip)]
    pub sql: Option<String>,
    /// The names of its `view:` (and older `query:`) definitions, inherited ones first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<String>,
}

/// One `dimension:` or `measure:` definition of a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyField {
    /// `dimension` or `measure`.
    pub kind: String,
    pub name: String,
    /// The expression as written, on one line, comments removed.
    pub expression: String,
    pub line: usize,
    /// The ancestor source that defines the field; `None` for the source's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
}

/// The sources of a file and what could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloySources {
    pub sources: Vec<MalloySource>,
    /// `(what, reason)`.
    pub unknown: Vec<(String, String)>,
    pub imports: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: &'static str,
    pub(crate) text: String,
    pub(crate) line: usize,
    /// Where the token sits in the file's text, so a definition can be quoted as written.
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl Token {
    pub(crate) fn is(&self, text: &str) -> bool {
        (self.kind == "punct" || self.kind == "word") && self.text == text
    }
}

pub(crate) fn token_re() -> Regex {
    Regex::new(
        r#"(?P<ws>\s+)|(?P<comment>//[^\n]*|--[^\n]*|\#[^\n]*|/\*(?s:.*?)\*/)|(?P<tstring>'''(?s:.*?)'''|"""(?s:.*?)""")|(?P<string>'(?:\\.|[^'\\\n])*'|"(?:\\.|[^"\\\n])*")|(?P<quoted>`[^`\n]*`)|(?P<word>[A-Za-z_][A-Za-z0-9_]*)|(?P<number>\d+(?:\.\d+)?)|(?P<punct>(?s:.))"#,
    )
    .expect("valid regex")
}

pub(crate) fn tokens(text: &str, unknown: &mut Vec<(String, String)>) -> Vec<Token> {
    let re = token_re();
    let mut found = Vec::new();
    let mut pos = 0;
    let mut line = 1;
    while pos < text.len() {
        let Some(caps) = re.captures_at(text, pos) else {
            break;
        };
        let whole = caps.get(0).expect("match");
        if whole.start() != pos {
            break;
        }
        let chunk = whole.as_str();
        let kind = [
            "ws", "comment", "tstring", "string", "quoted", "word", "number", "punct",
        ]
        .into_iter()
        .find(|k| caps.name(k).is_some())
        .unwrap_or("punct");
        match kind {
            "ws" | "comment" | "number" => {}
            "punct" if chunk == "'" || chunk == "\"" => {
                unknown.push((
                    format!("line {line}"),
                    "a string that never closes; the rest of the file was not read".into(),
                ));
                break;
            }
            "punct" if chunk == "/" && text[pos..].starts_with("/*") => {
                unknown.push((
                    format!("line {line}"),
                    "a comment that never closes; the rest of the file was not read".into(),
                ));
                break;
            }
            "tstring" => found.push(Token {
                kind: "string",
                text: chunk[3..chunk.len() - 3].to_string(),
                line,
                start: whole.start(),
                end: whole.end(),
            }),
            "string" => found.push(Token {
                kind: "string",
                text: chunk[1..chunk.len() - 1].to_string(),
                line,
                start: whole.start(),
                end: whole.end(),
            }),
            "quoted" => found.push(Token {
                kind: "word",
                text: chunk[1..chunk.len() - 1].to_string(),
                line,
                start: whole.start(),
                end: whole.end(),
            }),
            other => found.push(Token {
                kind: if other == "word" { "word" } else { "punct" },
                text: chunk.to_string(),
                line,
                start: whole.start(),
                end: whole.end(),
            }),
        }
        line += chunk.matches('\n').count();
        pos = whole.end();
    }
    found
}

pub(crate) fn depths(tokens: &[Token]) -> Option<Vec<i32>> {
    let mut depth = 0;
    let mut out = Vec::with_capacity(tokens.len());
    for t in tokens {
        if t.kind == "punct" && [")", "]", "}"].contains(&t.text.as_str()) {
            depth -= 1;
            if depth < 0 {
                return None;
            }
        }
        out.push(depth);
        if t.kind == "punct" && ["(", "[", "{"].contains(&t.text.as_str()) {
            depth += 1;
        }
    }
    (depth == 0).then_some(out)
}

#[derive(Debug, Clone, Default)]
struct Raw {
    table: Option<String>,
    extends: Option<String>,
    primary_key: Option<String>,
    columns: BTreeSet<String>,
    joins: Vec<MalloyJoin>,
    defined: BTreeSet<String>,
    self_read: BTreeSet<String>,
    unknown: Vec<String>,
    fields: Vec<MalloyField>,
    filters: Vec<String>,
    sql: Option<String>,
    views: Vec<String>,
}

/// The sources of one Malloy text. `known` holds sources of other files this one may extend.
pub fn read_malloy(text: &str, known: &BTreeMap<String, MalloySource>) -> MalloySources {
    let mut result = MalloySources::default();
    let tokens = tokens(text, &mut result.unknown);
    let Some(depth) = depths(&tokens) else {
        result.unknown.push((
            "file".into(),
            "brackets or braces that do not balance; its sources were not read".into(),
        ));
        return result;
    };
    let starts: Vec<usize> = (0..tokens.len())
        .filter(|&i| {
            let t = &tokens[i];
            depth[i] == 0
                && t.kind == "word"
                && STATEMENTS.contains(&t.text.as_str())
                && (t.text == "import" || tokens.get(i + 1).is_some_and(|n| n.is(":")))
                && !(i > 0 && tokens[i - 1].is("."))
        })
        .collect();
    let mut raw: BTreeMap<String, Raw> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
        let statement = &tokens[start..end];
        let keyword = statement[0].text.as_str();
        if keyword == "import" {
            result.imports.extend(
                statement
                    .iter()
                    .filter(|t| t.kind == "string")
                    .map(|t| t.text.clone()),
            );
        } else if keyword == "source" || keyword == "explore" {
            read_source(
                &statement[2.min(statement.len())..],
                statement[0].line,
                &mut raw,
                &mut order,
                &mut result,
                text,
            );
        } else if statement
            .windows(2)
            .any(|w| w[0].is("table") && w[1].is("("))
        {
            result.unknown.push((
                format!("line {}", statement[0].line),
                format!("a {keyword}: over an inline table() is not analysed"),
            ));
        }
    }
    let mut done: BTreeMap<String, MalloySource> = BTreeMap::new();
    for name in &order {
        resolve(
            name,
            &raw,
            known,
            &mut done,
            &mut result.unknown,
            &BTreeSet::new(),
        );
    }
    result.sources = order.iter().filter_map(|n| done.get(n).cloned()).collect();
    result
}

pub(crate) fn base(head: &[Token]) -> (&'static str, String) {
    for (i, t) in head.iter().enumerate() {
        if t.is("table") && head.get(i + 1).is_some_and(|n| n.is("(")) {
            if let Some(path) = head.get(i + 2).filter(|p| p.kind == "string") {
                let path = path.text.trim();
                if !path.is_empty() {
                    return (
                        "table",
                        path.rsplit(':').next().unwrap_or(path).trim().to_string(),
                    );
                }
            }
        }
    }
    let words: Vec<&str> = head
        .iter()
        .filter(|t| t.kind == "word")
        .map(|t| t.text.as_str())
        .collect();
    if head
        .iter()
        .any(|t| t.is("sql") || t.is("from") || t.is("-") || t.is(">"))
    {
        return (
            "unknown",
            "a source built from sql(...) or a query: the tables it reads are not extracted".into(),
        );
    }
    if !head.is_empty() && head.iter().all(|t| t.kind == "word" || t.is(".")) && !words.is_empty() {
        return ("source", words.join("."));
    }
    (
        "unknown",
        "a source whose definition the reader does not recognise".into(),
    )
}

/// The query of a head that is only `conn.sql("...")` (or `sql("...")`).
fn sql_text(head: &[Token]) -> Option<String> {
    let i = head.iter().position(|t| t.is("sql"))?;
    let call = head.get(i + 1..)?;
    let leading_ok =
        head[..i].iter().all(|t| t.kind == "word" || t.is(".")) && (i == 0 || head[i - 1].is("."));
    match call {
        [open, text, close]
            if leading_ok && open.is("(") && text.kind == "string" && close.is(")") =>
        {
            Some(text.text.clone())
        }
        _ => None,
    }
}

fn read_source(
    tokens: &[Token],
    line: usize,
    raw: &mut BTreeMap<String, Raw>,
    order: &mut Vec<String>,
    result: &mut MalloySources,
    source: &str,
) {
    if tokens.len() < 3 || tokens[0].kind != "word" || !tokens[1].is("is") {
        result.unknown.push((
            format!("line {line}"),
            "a source statement that is not `name is ...`".into(),
        ));
        return;
    }
    let name = tokens[0].text.clone();
    let depth = depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let brace = (0..tokens.len()).find(|&i| depth[i] == 0 && tokens[i].is("{"));
    let head: Vec<Token> = tokens[2..brace.unwrap_or(tokens.len())]
        .iter()
        .filter(|t| {
            !(t.kind == "word" && ["extend", "include", "refine"].contains(&t.text.as_str()))
                && !t.is("+")
        })
        .cloned()
        .collect();
    let mut entry = Raw {
        sql: sql_text(&head),
        ..Raw::default()
    };
    match base(&head) {
        ("table", path) => entry.table = Some(path),
        ("source", parent) => entry.extends = Some(parent),
        (_, reason) => {
            entry.unknown.push(reason.clone());
            result.unknown.push((name.clone(), reason));
        }
    }
    if let Some(b) = brace {
        read_block(&mut entry, &tokens[b..], source);
    }
    let include = tokens[2..brace.unwrap_or(tokens.len())]
        .iter()
        .any(|t| t.is("include"));
    if include && !entry.unknown.iter().any(|r| r == RESHAPED) {
        entry.unknown.push(RESHAPED.to_string());
    }
    if raw.contains_key(&name) {
        result.unknown.push((
            name.clone(),
            "defined twice in the file; the later definition was used".into(),
        ));
    } else {
        order.push(name.clone());
    }
    raw.insert(name, entry);
}

pub(crate) fn starts_line(tokens: &[Token], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let prev = &tokens[i - 1];
    if tokens[i].line == prev.line {
        return false;
    }
    !(prev.kind == "punct" && ",=<>+-*/(&|!".contains(prev.text.as_str()))
        && !(prev.kind == "word"
            && ["on", "with", "and", "or", "not", "is"].contains(&prev.text.as_str()))
}

pub(crate) fn split(keyword: &str, body: &[Token]) -> Vec<(Option<String>, Vec<Token>)> {
    let depth = depths(body).unwrap_or_else(|| vec![0; body.len()]);
    let mut marks: Vec<usize> = (0..body.len())
        .filter(|&i| {
            depth[i] == 0
                && body[i].kind == "word"
                && body.get(i + 1).is_some_and(|n| n.is("is"))
                && !(i > 0 && body[i - 1].is("."))
        })
        .collect();
    if marks.is_empty() && keyword.starts_with("join_") {
        marks = (0..body.len())
            .filter(|&i| {
                depth[i] == 0 && body[i].kind == "word" && (i == 0 || starts_line(body, i))
            })
            .collect();
        if !marks.is_empty() {
            return marks
                .iter()
                .enumerate()
                .map(|(k, &m)| {
                    (
                        Some(body[m].text.clone()),
                        body[m + 1..marks.get(k + 1).copied().unwrap_or(body.len())].to_vec(),
                    )
                })
                .collect();
        }
    }
    if marks.is_empty() {
        return vec![(None, body.to_vec())];
    }
    marks
        .iter()
        .enumerate()
        .map(|(k, &m)| {
            let end = marks.get(k + 1).copied().unwrap_or(body.len());
            (
                Some(body[m].text.clone()),
                body[(m + 2).min(end)..end].to_vec(),
            )
        })
        .collect()
}

pub(crate) fn references(tokens: &[Token]) -> Vec<String> {
    let mut found = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if t.kind != "word" || WORDS.contains(&t.text.to_lowercase().as_str()) {
            continue;
        }
        let before = i.checked_sub(1).map(|j| &tokens[j]);
        let after = tokens.get(i + 1);
        if before.is_some_and(|b| b.is(".")) {
            continue;
        }
        if before.is_some_and(|b| b.is(":")) && i >= 2 && tokens[i - 2].is(":") {
            continue;
        }
        if after.is_some_and(|a| a.is("(") || a.is("is")) {
            continue;
        }
        if after.is_some_and(|a| a.is(":")) && !tokens.get(i + 2).is_some_and(|n| n.is(":")) {
            continue;
        }
        found.push(t.text.clone());
    }
    found
}

fn read_join(entry: &mut Raw, keyword: &str, name: Option<&str>, rhs: &[Token]) -> MalloyJoin {
    let mut join = MalloyJoin {
        name: name.unwrap_or("").to_string(),
        kind: keyword.trim_start_matches("join_").to_string(),
        ..MalloyJoin::default()
    };
    let cut = rhs
        .iter()
        .position(|t| t.is("on") || t.is("with"))
        .unwrap_or(rhs.len());
    let (head, condition) = (
        &rhs[..cut],
        if cut < rhs.len() {
            &rhs[cut + 1..]
        } else {
            &[][..]
        },
    );
    let (kind, value) = if head.is_empty() {
        ("source", name.unwrap_or("").to_string())
    } else {
        base(head)
    };
    match kind {
        "table" => join.table = Some(value),
        "source" => join.source = Some(value),
        _ => entry.unknown.push(value),
    }
    let mut joined = BTreeSet::new();
    for (i, t) in condition.iter().enumerate() {
        if let Some(n) = name {
            if t.kind == "word" && t.text == n && condition.get(i + 1).is_some_and(|d| d.is(".")) {
                if let Some(c) = condition.get(i + 2).filter(|c| c.kind == "word") {
                    joined.insert(c.text.clone());
                }
            }
        }
    }
    join.columns = joined.into_iter().collect();
    join.on_columns = condition_paths(condition);
    join.condition.tokens = condition.iter().map(|t| t.text.clone()).collect();
    join.condition.with_key = cut < rhs.len() && rhs[cut].is("with");
    for w in references(condition) {
        if Some(w.as_str()) != name {
            entry.columns.insert(w);
        }
    }
    join
}

/// Every column path a join condition reads, as written (`customer_id`, `c.id`), sorted and
/// without repeats: names and dotted names that are not keywords, function calls or method calls.
fn condition_paths(condition: &[Token]) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i < condition.len() {
        let t = &condition[i];
        let after_dot = i > 0 && condition[i - 1].is(".");
        if t.kind != "word" || after_dot {
            i += 1;
            continue;
        }
        let mut parts = vec![t.text.clone()];
        let mut j = i + 1;
        while j + 1 < condition.len() && condition[j].is(".") && condition[j + 1].kind == "word" {
            parts.push(condition[j + 1].text.clone());
            j += 2;
        }
        // `amount.sum()`: the last part is a method, not a column
        if condition.get(j).is_some_and(|n| n.is("(")) {
            parts.pop();
        }
        let keyword = parts.len() == 1 && WORDS.contains(&parts[0].to_lowercase().as_str());
        if !parts.is_empty() && !keyword {
            found.insert(parts.join("."));
        }
        i = j;
    }
    found.into_iter().collect()
}

/// The text between two offsets on one line: comments gone, runs of white space one space, a
/// trailing separator dropped.
fn written(source: &str, start: usize, stop: usize) -> String {
    let piece = source.get(start..stop.min(source.len())).unwrap_or("");
    let re = token_re();
    let mut out = String::new();
    let mut pos = 0;
    while pos < piece.len() {
        let Some(caps) = re.captures_at(piece, pos) else {
            break;
        };
        let whole = caps.get(0).expect("match");
        if whole.start() != pos {
            break;
        }
        if caps.name("ws").is_some() || caps.name("comment").is_some() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push_str(whole.as_str());
        }
        pos = whole.end();
    }
    out.trim().trim_end_matches([',', ';']).trim().to_string()
}

/// Each `dimension:` and `measure:` definition and each `where:` filter of a block, as written.
fn record_texts(
    entry: &mut Raw,
    keyword: &str,
    colon: &Token,
    body: &[Token],
    stop: usize,
    source: &str,
) {
    if keyword == "where" {
        let text = written(source, colon.end, stop);
        if !text.is_empty() {
            entry.filters.push(text);
        }
        return;
    }
    if keyword != "dimension" && keyword != "measure" {
        return;
    }
    let depth = depths(body).unwrap_or_else(|| vec![0; body.len()]);
    let marks: Vec<usize> = (0..body.len())
        .filter(|&i| {
            depth[i] == 0
                && body[i].kind == "word"
                && body.get(i + 1).is_some_and(|n| n.is("is"))
                && !(i > 0 && body[i - 1].is("."))
        })
        .collect();
    for (k, &m) in marks.iter().enumerate() {
        let end = marks.get(k + 1).map(|&n| body[n].start).unwrap_or(stop);
        entry.fields.push(MalloyField {
            kind: keyword.to_string(),
            name: body[m].text.clone(),
            expression: written(source, body[m + 1].end, end),
            line: body[m].line,
            inherited_from: None,
        });
    }
}

fn read_block(entry: &mut Raw, block: &[Token], source: &str) {
    let inner: &[Token] = if block.last().is_some_and(|t| t.is("}")) {
        &block[1..block.len() - 1]
    } else {
        &block[1.min(block.len())..]
    };
    let depth = depths(inner).unwrap_or_else(|| vec![0; inner.len()]);
    let starts: Vec<usize> = (0..inner.len())
        .filter(|&i| {
            depth[i] == 0
                && inner[i].kind == "word"
                && BLOCK_KEYWORDS.contains(&inner[i].text.as_str())
                && inner.get(i + 1).is_some_and(|n| n.is(":"))
        })
        .collect();
    let reshapes = starts
        .iter()
        .any(|&i| ["rename", "accept", "except"].contains(&inner[i].text.as_str()));
    if reshapes && !entry.unknown.iter().any(|r| r == RESHAPED) {
        entry.unknown.push(RESHAPED.to_string());
    }
    if !source.is_empty() {
        let block_end = match block.last() {
            Some(t) if t.is("}") => t.start,
            _ => source.len(),
        };
        for (n, &s) in starts.iter().enumerate() {
            let next = starts.get(n + 1).copied();
            let stop = next.map(|i| inner[i].start).unwrap_or(block_end);
            let body_end = next.unwrap_or(inner.len());
            let keyword = inner[s].text.clone();
            let colon = inner[s + 1].clone();
            let body: Vec<Token> = inner[(s + 2).min(body_end)..body_end].to_vec();
            record_texts(entry, &keyword, &colon, &body, stop, source);
        }
    }
    let mut definitions: Vec<(String, Option<String>, Vec<Token>)> = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(inner.len());
        let keyword = inner[s].text.clone();
        for (name, rhs) in split(&keyword, &inner[(s + 2).min(end)..end]) {
            if let Some(n) = &name {
                if ![
                    "join_one",
                    "join_many",
                    "join_cross",
                    "where",
                    "primary_key",
                ]
                .contains(&keyword.as_str())
                {
                    entry.defined.insert(n.clone());
                }
            }
            definitions.push((keyword.clone(), name, rhs));
        }
    }
    let mut joins: Vec<MalloyJoin> = Vec::new();
    for (keyword, name, rhs) in &definitions {
        if keyword == "primary_key" {
            if let Some(first) = rhs.iter().find(|t| t.kind == "word") {
                entry.primary_key = Some(first.text.clone());
                entry.columns.insert(first.text.clone());
            }
        } else if keyword.starts_with("join_") {
            joins.push(read_join(entry, keyword, name.as_deref(), rhs));
        } else {
            if let ("view" | "query", Some(n)) = (keyword.as_str(), name) {
                entry.views.push(n.clone());
            }
            let words = references(rhs);
            if let Some(n) = name {
                if words.contains(n) {
                    entry.self_read.insert(n.clone());
                }
            }
            entry.columns.extend(words);
        }
    }
    entry.joins.extend(joins);
    for (keyword, name, _) in &definitions {
        if let (true, Some(n)) = (keyword.starts_with("join_"), name) {
            entry.defined.insert(n.clone());
        }
    }
    let defined = entry.defined.clone();
    let self_read = entry.self_read.clone();
    entry
        .columns
        .retain(|c| !defined.contains(c) || self_read.contains(c));
}

fn resolve(
    name: &str,
    raw: &BTreeMap<String, Raw>,
    known: &BTreeMap<String, MalloySource>,
    done: &mut BTreeMap<String, MalloySource>,
    unknown: &mut Vec<(String, String)>,
    trail: &BTreeSet<String>,
) -> MalloySource {
    if let Some(found) = done.get(name) {
        return found.clone();
    }
    let entry = &raw[name];
    let mut columns: BTreeSet<String> = entry.columns.clone();
    let mut defines: BTreeSet<String> = entry.defined.clone();
    let mut joins = entry.joins.clone();
    let mut table = entry.table.clone();
    let mut primary = entry.primary_key.clone();
    let mut reasons = entry.unknown.clone();
    let mut fields = entry.fields.clone();
    let mut filters = entry.filters.clone();
    let mut sql = entry.sql.clone();
    let mut views = entry.views.clone();
    if let Some(parent_name) = &entry.extends {
        let mut next_trail = trail.clone();
        next_trail.insert(name.to_string());
        let too_deep = trail.len() >= MAX_CHAIN;
        let parent =
            if raw.contains_key(parent_name) && !trail.contains(parent_name) && parent_name != name
            {
                (!too_deep).then(|| resolve(parent_name, raw, known, done, unknown, &next_trail))
            } else {
                known.get(parent_name).cloned()
            };
        match parent {
            None => {
                let reason = if too_deep && raw.contains_key(parent_name) {
                    format!(
                        "extends {parent_name} through a chain of more than {MAX_CHAIN} sources; not followed"
                    )
                } else if raw.contains_key(parent_name) {
                    format!("extends {parent_name} in a cycle")
                } else {
                    format!("extends {parent_name}, which is not defined in the file")
                };
                unknown.push((name.to_string(), reason.clone()));
                reasons.push(reason);
            }
            Some(parent) => {
                if table.is_none() {
                    table = parent.table.clone();
                    if sql.is_none() {
                        sql = parent.sql.clone();
                    }
                }
                if primary.is_none() {
                    primary = parent.primary_key.clone();
                }
                let inherited: BTreeSet<String> = parent.defines.iter().cloned().collect();
                columns.retain(|c| !inherited.contains(c) || entry.self_read.contains(c));
                columns.extend(parent.columns.iter().cloned());
                defines.extend(inherited);
                let mut all: Vec<MalloyJoin> = parent
                    .joins
                    .iter()
                    .cloned()
                    .map(|mut j| {
                        j.inherited_from.get_or_insert_with(|| parent_name.clone());
                        j
                    })
                    .collect();
                all.extend(joins);
                joins = all;
                let own: BTreeSet<String> = fields.iter().map(|f| f.name.clone()).collect();
                let mut inherited_fields: Vec<MalloyField> = parent
                    .fields
                    .iter()
                    .filter(|f| !own.contains(&f.name))
                    .cloned()
                    .map(|mut f| {
                        f.inherited_from.get_or_insert_with(|| parent_name.clone());
                        f
                    })
                    .collect();
                inherited_fields.extend(fields);
                fields = inherited_fields;
                let mut inherited_filters = parent.filters.clone();
                inherited_filters.extend(filters);
                filters = inherited_filters;
                let mut inherited_views = parent.views.clone();
                inherited_views.extend(views);
                views = inherited_views;
                if parent.table.is_none() {
                    reasons.push(format!("the table of {parent_name} is unknown"));
                }
                if parent.unknown.iter().any(|r| r == RESHAPED)
                    && !reasons.iter().any(|r| r == RESHAPED)
                {
                    reasons.push(RESHAPED.to_string());
                }
            }
        }
    }
    let mut out_joins = Vec::new();
    for mut join in joins {
        if let Some(target) = join.source.clone() {
            let followed = raw.contains_key(&target) && target != name && !trail.contains(&target);
            if followed && trail.len() >= MAX_CHAIN {
                if join.table.is_none() {
                    unknown.push((
                        name.to_string(),
                        format!(
                            "joins {target} through a chain of more than {MAX_CHAIN} sources, so its table is unknown"
                        ),
                    ));
                }
            } else if followed {
                let mut next_trail = trail.clone();
                next_trail.insert(name.to_string());
                let other = resolve(&target, raw, known, done, unknown, &next_trail);
                if join.table.is_none() {
                    join.table = other.table.clone();
                }
            } else if raw.contains_key(&target) && trail.contains(&target) {
                // sources that join each other: the table it names itself
                if join.table.is_none() {
                    join.table = raw[&target].table.clone();
                }
            } else if let Some(other) = known.get(&target) {
                if join.table.is_none() {
                    join.table = other.table.clone();
                }
            } else if join.table.is_none() {
                unknown.push((
                    name.to_string(),
                    format!(
                        "joins {target}, which is not defined in the file, so its table is unknown"
                    ),
                ));
            }
        }
        out_joins.push(join);
    }
    let mut columns: Vec<String> = columns.into_iter().collect();
    columns.sort_by_key(|c| c.to_lowercase());
    let source = MalloySource {
        name: name.to_string(),
        table,
        extends: entry.extends.clone(),
        primary_key: primary,
        columns,
        joins: out_joins,
        unknown: reasons,
        defines: defines.into_iter().collect(),
        fields,
        filters,
        sql,
        views,
    };
    done.insert(name.to_string(), source.clone());
    source
}

/// One stated key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyKey {
    pub source: String,
    /// The table as written, without a connection prefix (`dataset.orders`).
    pub table: String,
    pub column: String,
    pub file: String,
}

/// Every source of `text` that reads a table and states a `primary_key` (not built on another source).
pub fn keys_in(text: &str, file: &str) -> Vec<MalloyKey> {
    read_malloy(text, &BTreeMap::new())
        .sources
        .into_iter()
        .filter(|s| s.extends.is_none())
        .filter_map(|s| {
            Some(MalloyKey {
                table: s.table?,
                column: s.primary_key?,
                source: s.name,
                file: file.to_string(),
            })
        })
        .collect()
}

/// The keys of every `.malloy` file under `folder`.
pub fn read_folder(folder: &Path) -> Vec<MalloyKey> {
    let mut found = Vec::new();
    for (relative, text) in crate::column_docs::markdown_files(folder, ".malloy")
        .into_iter()
        .take(MAX_FILES)
    {
        if text.len() as u64 > MAX_FILE {
            continue;
        }
        found.extend(keys_in(&text, &relative));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = r#"
import "other.malloy"
source: sales is duckdb.table('ds.orders') extend {
  primary_key: order_id
  join_one: customers with customer_id
  dimension: week is order_week
  measure: revenue is amount.sum()
  where: status = 'paid'
}
source: big_sales is sales extend { where: amount > 100 }
source: custom is duckdb.sql("select 1")
source: customers is bigquery.table('shop:ds.customers') extend { primary_key: id }
"#;

    #[test]
    fn reads_sources_keys_and_joins() {
        let read = read_malloy(MODEL, &BTreeMap::new());
        assert_eq!(read.imports, ["other.malloy"]);
        let sales = read.sources.iter().find(|s| s.name == "sales").unwrap();
        assert_eq!(sales.table.as_deref(), Some("ds.orders"));
        assert_eq!(sales.primary_key.as_deref(), Some("order_id"));
        assert!(sales.columns.contains(&"amount".to_string()));
        assert!(sales.columns.contains(&"status".to_string()));
        assert!(sales.columns.contains(&"customer_id".to_string()));
        assert!(!sales.columns.contains(&"week".to_string()));
        assert_eq!(sales.joins[0].table.as_deref(), Some("ds.customers"));
        let big = read.sources.iter().find(|s| s.name == "big_sales").unwrap();
        assert_eq!(big.table.as_deref(), Some("ds.orders"));
        assert!(read
            .unknown
            .iter()
            .any(|(w, r)| w == "custom" && r.contains("sql")));
        let keys = keys_in(MODEL, "m.malloy");
        let pairs: Vec<(&str, &str)> = keys
            .iter()
            .map(|k| (k.table.as_str(), k.column.as_str()))
            .collect();
        assert_eq!(pairs, [("ds.orders", "order_id"), ("ds.customers", "id")]);
    }

    #[test]
    fn join_conditions_ancestors_and_sql_text() {
        let text = r#"
source: a is bigquery.table('ds.a') extend {
  join_one: c is bigquery.table('ds.c') on c.id = c_id and upper(c.kind) = 'X'
  dimension: d is x
}
source: b is a extend { measure: m is count() }
source: q is bigquery.sql("SELECT 1 AS one")
source: q2 is q extend { where: one > 0 }
"#;
        let read = read_malloy(text, &BTreeMap::new());
        let a = &read.sources[0];
        assert_eq!(a.joins[0].on_columns, ["c.id", "c.kind", "c_id"]);
        assert_eq!(a.joins[0].inherited_from, None);
        // the condition is kept for planners, never serialized
        assert_eq!(a.joins[0].condition.tokens[..4], ["c", ".", "id", "="]);
        assert!(!a.joins[0].condition.with_key);
        assert!(!serde_json::to_string(&read).unwrap().contains("with_key"));
        let b = &read.sources[1];
        assert_eq!(b.joins[0].inherited_from.as_deref(), Some("a"));
        assert_eq!(b.fields[0].inherited_from.as_deref(), Some("a"));
        assert_eq!(b.fields[1].inherited_from, None);
        assert_eq!(read.sources[2].sql.as_deref(), Some("SELECT 1 AS one"));
        assert_eq!(read.sources[3].sql.as_deref(), Some("SELECT 1 AS one"));
        // the query text is never serialized
        assert!(!serde_json::to_string(&read).unwrap().contains("SELECT"));
    }

    #[test]
    fn never_panics_on_broken_text() {
        for text in [
            "source: x is t extend {",
            "source: 'oops",
            "/* never closed",
            "}}}",
            "source: a is b extend { join_one: }",
        ] {
            let read = read_malloy(text, &BTreeMap::new());
            let _ = read.sources.len();
        }
        assert!(!read_malloy("source: a is b extend {", &BTreeMap::new())
            .unknown
            .is_empty());
        let cycle = read_malloy("source: a is b\nsource: b is a\n", &BTreeMap::new());
        assert!(cycle.unknown.iter().any(|(_, r)| r.contains("cycle")));
    }

    #[test]
    fn long_chains_are_cut_not_overflowed() {
        // children written before their parents, and each source joining the next: resolving
        // the first one walks the whole chain
        let n = 5000;
        let mut text = String::new();
        for i in (1..n).rev() {
            text.push_str(&format!(
                "source: s{i} is s{} extend {{ join_one: s{} on x = s{}.x }}\n",
                i - 1,
                i + 1,
                i + 1
            ));
        }
        text.push_str("source: s0 is bigquery.table('ds.t')\n");
        // a 1 MiB stack, as the main thread has on Windows
        let read = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || read_malloy(&text, &BTreeMap::new()))
            .unwrap()
            .join()
            .expect("no stack overflow");
        assert_eq!(read.sources.len(), n);
        assert!(read
            .unknown
            .iter()
            .any(|(_, r)| r.contains(&format!("more than {MAX_CHAIN} sources"))));
        // a short chain still resolves in full
        let short = read_malloy(
            "source: c is b\nsource: b is a\nsource: a is bigquery.table('ds.a')\n",
            &BTreeMap::new(),
        );
        assert!(short
            .sources
            .iter()
            .all(|s| s.table.as_deref() == Some("ds.a")));
    }
}
