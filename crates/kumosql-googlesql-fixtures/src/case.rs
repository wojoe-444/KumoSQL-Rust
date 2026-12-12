//! Cases, preparation blocks and fixture tables of one compliance file.
//!
//! Options follow the driver: `[default key=value]` sets `key` for its own block and is the default
//! for every later block of the file; a block's own `[key=value]` overrides the default for that
//! block only. `default_time_zone` is sticky as the compliance files describe
//! (`timestamp_with_default_time_zone.test`: it "acts like the default default (applies to all
//! queries after it)").
//!
//! Case IDs are `<stem>/<name>`. An unnamed block is `<stem>/#<ordinal>` and a name used more than
//! once in a file is `<stem>/<name>#<ordinal>`, where the ordinal is the 0-based position of the
//! block in the file; both are stable because the file bytes are pinned.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::fbtd::{self, FormatError, RawOption};
use crate::value::{Expected, RowSet, ValueError};

/// A stable case ID.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct CaseId(pub String);

impl fmt::Display for CaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lower-cased option keys to values (`None` for a flag).
pub type Options = BTreeMap<String, Option<String>>;

/// The expected output of a block.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExpectedState {
    /// The block has no output part.
    Missing,
    Parsed {
        expected: Expected,
    },
    /// The output part could not be read; the case is kept and classified, never dropped.
    Unreadable {
        error: ValueError,
    },
}

impl ExpectedState {
    pub fn parsed(&self) -> Option<&Expected> {
        match self {
            ExpectedState::Parsed { expected } => Some(expected),
            _ => None,
        }
    }
}

/// What kind of statement a case runs, from its first keyword.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementKind {
    /// `SELECT`, `WITH`, `FROM` (pipe syntax) or a parenthesised query.
    Query,
    /// `INSERT`, `UPDATE`, `DELETE`, `MERGE`.
    Dml,
    /// `CREATE`, `DROP`, `ALTER`, ...
    Ddl,
    /// Any other first keyword (`GRAPH`, `TABLE`, `CALL`, a script, ...), upper-cased.
    Other(String),
    /// No SQL at all.
    Empty,
}

/// One test case (a block that is not `[prepare_database]`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Case {
    pub id: CaseId,
    /// File stem (`numeric` for `numeric.test`).
    pub file: String,
    pub ordinal: usize,
    /// 1-based line where the block starts.
    pub line: usize,
    pub name: Option<String>,
    /// The query, exactly as the driver passes it (options removed, trailing whitespace trimmed).
    pub sql: String,
    pub statement: StatementKind,
    /// The block's options merged with the file's defaults.
    pub options: Options,
    /// The block's own options as written.
    pub raw_options: Vec<RawOption>,
    pub expected: ExpectedState,
    /// The first output part's text, as written.
    pub expected_text: Option<String>,
    /// Further output parts (coverage labels in some files); recorded, not read.
    pub extra_outputs: Vec<String>,
    /// Names of the file's prepared tables and functions that appear as words in the SQL.
    pub prepared_references: Vec<String>,
}

fn feature_set(options: &Options, key: &str) -> BTreeSet<String> {
    options
        .get(key)
        .and_then(|v| v.as_deref())
        .map(|v| {
            v.split(',')
                .map(|f| f.trim().to_string())
                .filter(|f| !f.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

impl Case {
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).and_then(|v| v.as_deref())
    }

    pub fn required_features(&self) -> BTreeSet<String> {
        feature_set(&self.options, "required_features")
    }

    pub fn forbidden_features(&self) -> BTreeSet<String> {
        feature_set(&self.options, "forbidden_features")
    }

    /// The `[parameters=...]` text (SQL expressions with aliases), if any.
    pub fn parameters(&self) -> Option<&str> {
        self.option("parameters").filter(|p| !p.is_empty())
    }

    /// The time zone the driver uses for this case: the file's or the case's `default_time_zone`,
    /// or `None` for the driver default ([`crate::pin::COMPLIANCE_DEFAULT_TIME_ZONE`]).
    pub fn time_zone(&self) -> Option<&str> {
        self.option("default_time_zone")
    }

    pub fn nondeterministic(&self) -> bool {
        matches!(
            self.expected.parsed(),
            Some(Expected::Value {
                nondeterministic: true,
                ..
            })
        )
    }

    /// The expected rows, when the case expects an array of rows.
    pub fn expected_rows(&self) -> Option<RowSet> {
        self.expected.parsed().and_then(Expected::rows)
    }
}

/// What a `[prepare_database]` block creates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrepareStatement {
    Table {
        name: String,
    },
    Function {
        name: String,
        aggregate: bool,
        table_valued: bool,
    },
    PropertyGraph {
        name: String,
    },
    Other {
        first_words: String,
    },
}

/// One `[prepare_database]` block.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PrepareBlock {
    pub ordinal: usize,
    pub line: usize,
    pub sql: String,
    pub statement: PrepareStatement,
    pub options: Options,
    pub expected: ExpectedState,
}

/// A table built from a preparation block's printed rows (never by running its SQL).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FixtureTable {
    pub name: String,
    /// Ordinal of the preparation block.
    pub source: usize,
    /// The table's columns and rows, or why they could not be read.
    pub contents: Result<RowSet, String>,
}

/// One parsed compliance file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FixtureFile {
    /// `numeric.test`.
    pub name: String,
    pub stem: String,
    pub sha256: String,
    pub blocks: usize,
    /// Blocks with options only (such as `[default_time_zone=...]`), by ordinal.
    pub option_blocks: Vec<usize>,
    /// Blocks with only comments or blank lines, by ordinal.
    pub empty_blocks: Vec<usize>,
    pub cases: Vec<Case>,
    pub prepare: Vec<PrepareBlock>,
    /// Option keys written in a case other than lower case (the driver ignores case).
    pub unusual_option_spellings: Vec<(CaseId, String)>,
}

impl FixtureFile {
    /// The tables the preparation blocks create, in file order.
    pub fn tables(&self) -> Vec<FixtureTable> {
        self.prepare
            .iter()
            .filter_map(|p| {
                let PrepareStatement::Table { name } = &p.statement else {
                    return None;
                };
                let contents = match &p.expected {
                    ExpectedState::Parsed { expected } => expected
                        .rows()
                        .ok_or_else(|| "the block does not print rows".to_string()),
                    ExpectedState::Unreadable { error } => Err(error.0.clone()),
                    ExpectedState::Missing => Err("the block has no output".to_string()),
                };
                Some(FixtureTable {
                    name: name.clone(),
                    source: p.ordinal,
                    contents,
                })
            })
            .collect()
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Parses one file. `name` is the file name (`numeric.test`). A structural error rejects the
/// file, as the upstream driver does.
pub fn parse_file(name: &str, text: &str) -> Result<FixtureFile, FormatError> {
    let stem = name.strip_suffix(".test").unwrap_or(name).to_string();
    let blocks = fbtd::parse_blocks(text)?;
    let mut defaults = Options::new();
    let mut sticky_time_zone: Option<String> = None;
    let mut option_blocks = Vec::new();
    let mut empty_blocks = Vec::new();
    let mut prepare = Vec::new();
    let mut pending = Vec::new();

    for block in &blocks {
        if block.is_empty() {
            empty_blocks.push(block.ordinal);
            continue;
        }
        let (raw_options, sql) =
            fbtd::extract_options(&block.input.text).map_err(|message| FormatError {
                line: block.input.start_line,
                message,
            })?;
        let sql = sql.trim_end().to_string();
        for option in raw_options.iter().filter(|o| o.is_default) {
            defaults.insert(option.key.clone(), option.value.clone());
        }
        let mut options = defaults.clone();
        for option in raw_options.iter().filter(|o| !o.is_default) {
            options.insert(option.key.clone(), option.value.clone());
        }
        if let Some(Some(zone)) = options.get("default_time_zone") {
            sticky_time_zone = Some(zone.clone());
        } else if let Some(zone) = &sticky_time_zone {
            options.insert("default_time_zone".into(), Some(zone.clone()));
        }
        if sql.is_empty() && block.outputs.is_empty() {
            option_blocks.push(block.ordinal);
            continue;
        }
        let expected_text = block.outputs.first().map(|p| p.text.trim_end().to_string());
        let expected = match &expected_text {
            None => ExpectedState::Missing,
            Some(text) => match Expected::parse(text) {
                Ok(expected) => ExpectedState::Parsed { expected },
                Err(error) => ExpectedState::Unreadable { error },
            },
        };
        let own_name = raw_options
            .iter()
            .rev()
            .find(|o| !o.is_default && o.key == "name")
            .and_then(|o| o.value.clone())
            .filter(|n| !n.is_empty());
        if raw_options
            .iter()
            .any(|o| !o.is_default && o.key == "prepare_database")
        {
            prepare.push(PrepareBlock {
                ordinal: block.ordinal,
                line: block.start_line,
                statement: prepare_statement(&sql),
                sql,
                options,
                expected,
            });
            continue;
        }
        pending.push((
            block,
            own_name,
            raw_options,
            sql,
            options,
            expected,
            expected_text,
        ));
    }

    let mut name_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_, own_name, ..) in &pending {
        if let Some(n) = own_name {
            *name_counts.entry(n.clone()).or_insert(0) += 1;
        }
    }
    let prepared_names: BTreeSet<String> = prepare
        .iter()
        .filter_map(|p| match &p.statement {
            PrepareStatement::Table { name }
            | PrepareStatement::Function { name, .. }
            | PrepareStatement::PropertyGraph { name } => Some(name.to_ascii_lowercase()),
            PrepareStatement::Other { .. } => None,
        })
        .collect();

    let mut cases = Vec::new();
    let mut unusual_option_spellings = Vec::new();
    for (block, own_name, raw_options, sql, options, expected, expected_text) in pending {
        let id = match &own_name {
            Some(n) if name_counts[n] == 1 => format!("{stem}/{n}"),
            Some(n) => format!("{stem}/{n}#{}", block.ordinal),
            None => format!("{stem}/#{}", block.ordinal),
        };
        let id = CaseId(id);
        for option in &raw_options {
            if option.key_as_written != option.key {
                unusual_option_spellings.push((id.clone(), option.key_as_written.clone()));
            }
        }
        let words = identifier_words(&sql);
        let prepared_references = prepared_names
            .iter()
            .filter(|n| words.contains(*n))
            .cloned()
            .collect();
        cases.push(Case {
            id,
            file: stem.clone(),
            ordinal: block.ordinal,
            line: block.start_line,
            name: own_name,
            statement: statement_kind(&sql),
            sql,
            options,
            raw_options,
            expected,
            expected_text,
            extra_outputs: block
                .outputs
                .iter()
                .skip(1)
                .map(|p| p.text.trim_end().to_string())
                .collect(),
            prepared_references,
        });
    }

    Ok(FixtureFile {
        name: name.to_string(),
        stem,
        sha256: sha256_hex(text.as_bytes()),
        blocks: blocks.len(),
        option_blocks,
        empty_blocks,
        cases,
        prepare,
        unusual_option_spellings,
    })
}

/// Lower-cased identifier words of a SQL text (the last part of a dotted name is its own word).
fn identifier_words(sql: &str) -> BTreeSet<String> {
    sql.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// The SQL with leading whitespace, comments, statement hints (`@{...}`) and opening parentheses
/// removed.
fn skip_leading_noise(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        let trimmed = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if trimmed.starts_with('#') || trimmed.starts_with("--") {
            rest = trimmed.split_once('\n').map_or("", |(_, r)| r);
        } else if let Some(after) = trimmed.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, r)| r);
        } else if let Some(after) = trimmed.strip_prefix("@{") {
            rest = after.split_once('}').map_or("", |(_, r)| r);
        } else {
            return trimmed;
        }
    }
}

fn first_words(sql: &str, n: usize) -> Vec<String> {
    skip_leading_noise(sql)
        .split(|c: char| c.is_whitespace() || c == '(')
        .filter(|w| !w.is_empty())
        .take(n)
        .map(|w| w.to_string())
        .collect()
}

pub fn statement_kind(sql: &str) -> StatementKind {
    let stripped = sql.trim_start();
    if stripped.is_empty() {
        return StatementKind::Empty;
    }
    if stripped.starts_with('(') {
        return StatementKind::Query;
    }
    let Some(word) = first_words(sql, 1).into_iter().next() else {
        return StatementKind::Empty;
    };
    match word.to_ascii_uppercase().as_str() {
        "SELECT" | "WITH" | "FROM" => StatementKind::Query,
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" => StatementKind::Dml,
        "CREATE" | "DROP" | "ALTER" | "DEFINE" | "RENAME" | "TRUNCATE" => StatementKind::Ddl,
        other => StatementKind::Other(other.to_string()),
    }
}

fn prepare_statement(sql: &str) -> PrepareStatement {
    let words = first_words(sql, 10);
    let upper: Vec<String> = words.iter().map(|w| w.to_ascii_uppercase()).collect();
    let other = || PrepareStatement::Other {
        first_words: words.iter().take(4).cloned().collect::<Vec<_>>().join(" "),
    };
    if upper.first().map(String::as_str) != Some("CREATE") {
        return other();
    }
    let mut i = 1;
    let skip = [
        "OR",
        "REPLACE",
        "TEMP",
        "TEMPORARY",
        "PUBLIC",
        "PRIVATE",
        "IF",
        "NOT",
        "EXISTS",
    ];
    while i < upper.len() && skip.contains(&upper[i].as_str()) {
        i += 1;
    }
    let mut aggregate = false;
    let mut table_valued = false;
    if upper.get(i).map(String::as_str) == Some("AGGREGATE") {
        aggregate = true;
        i += 1;
    }
    let name_at = |j: usize| -> Option<String> {
        let mut name = words.get(j)?.trim_matches('`').to_string();
        if skip.contains(&name.to_ascii_uppercase().as_str()) {
            return None;
        }
        if let Some(cut) = name.find(['(', ';']) {
            name.truncate(cut);
        }
        (!name.is_empty()).then_some(name)
    };
    match upper.get(i).map(String::as_str) {
        Some("TABLE") if upper.get(i + 1).map(String::as_str) == Some("FUNCTION") => {
            table_valued = true;
            name_at(i + 2).map_or_else(other, |name| PrepareStatement::Function {
                name,
                aggregate,
                table_valued,
            })
        }
        Some("TABLE") => {
            let mut j = i + 1;
            while j < upper.len() && skip.contains(&upper[j].as_str()) {
                j += 1;
            }
            name_at(j).map_or_else(other, |name| PrepareStatement::Table { name })
        }
        Some("FUNCTION") => name_at(i + 1).map_or_else(other, |name| PrepareStatement::Function {
            name,
            aggregate,
            table_valued,
        }),
        Some("PROPERTY") if upper.get(i + 1).map(String::as_str) == Some("GRAPH") => {
            name_at(i + 2).map_or_else(other, |name| PrepareStatement::PropertyGraph { name })
        }
        _ => other(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "\
[default required_features=A]
[prepare_database]
CREATE TABLE T AS SELECT 1 AS x UNION ALL SELECT 1
--
ARRAY<STRUCT<x INT64>>[unknown order:{1}, {1}]
==
[default_time_zone=Asia/Kolkata]
==
[name=q]
SELECT x FROM t
--
ARRAY<STRUCT<x INT64>>[unknown order:{1}, {1}]
==
[name=q]
[required_features=B]
SELECT 2
--
ARRAY<STRUCT<INT64>>[{2}]
==
SELECT 3
--
ERROR: generic::out_of_range: no
==
# only a comment
";

    #[test]
    fn defaults_ids_tables_and_time_zone() {
        let file = parse_file("demo.test", FILE).unwrap();
        assert_eq!(file.blocks, 6);
        assert_eq!(file.option_blocks, vec![1]);
        assert_eq!(file.empty_blocks, vec![5]);
        let ids: Vec<&str> = file.cases.iter().map(|c| c.id.0.as_str()).collect();
        assert_eq!(ids, ["demo/q#2", "demo/q#3", "demo/#4"]);
        assert_eq!(
            file.cases[0].required_features(),
            BTreeSet::from(["A".to_string()])
        );
        assert_eq!(
            file.cases[1].required_features(),
            BTreeSet::from(["B".to_string()])
        );
        assert_eq!(file.cases[0].time_zone(), Some("Asia/Kolkata"));
        assert_eq!(file.cases[0].prepared_references, vec!["t".to_string()]);
        let tables = file.tables();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "T");
        assert_eq!(tables[0].contents.as_ref().unwrap().rows.len(), 2);
        assert!(matches!(
            file.cases[2].expected.parsed(),
            Some(Expected::Error { .. })
        ));
    }

    #[test]
    fn statement_kinds() {
        assert_eq!(statement_kind("  (SELECT 1)"), StatementKind::Query);
        assert_eq!(
            statement_kind("# c\n-- d\nWITH x AS (SELECT 1) SELECT * FROM x"),
            StatementKind::Query
        );
        assert_eq!(statement_kind("FROM t |> SELECT x"), StatementKind::Query);
        assert_eq!(statement_kind("@{key=1} SELECT 1"), StatementKind::Query);
        assert_eq!(statement_kind("delete t where true"), StatementKind::Dml);
        assert_eq!(
            statement_kind("GRAPH g MATCH (n) RETURN n"),
            StatementKind::Other("GRAPH".into())
        );
        assert_eq!(statement_kind(""), StatementKind::Empty);
    }

    #[test]
    fn prepare_statements() {
        assert_eq!(
            prepare_statement("CREATE TEMP AGGREGATE FUNCTION f(x INT64) AS (SUM(x))"),
            PrepareStatement::Function {
                name: "f".into(),
                aggregate: true,
                table_valued: false
            }
        );
        assert_eq!(
            prepare_statement("CREATE TABLE FUNCTION tvf(t TABLE<x INT64>) AS (SELECT * FROM t)"),
            PrepareStatement::Function {
                name: "tvf".into(),
                aggregate: false,
                table_valued: true
            }
        );
        assert_eq!(
            prepare_statement("CREATE TABLE `T1` AS SELECT 1"),
            PrepareStatement::Table { name: "T1".into() }
        );
    }
}
