//! Can Malloy queries serve a table? Compile a file's `run:` statements offline, stack them and
//! compare the result with a target table: columns, types, grain, additivity, layout and,
//! on request, equivalence.
//!
//! ```text
//! source: orders is bigquery.table('proj.raw.orders') extend {
//!   join_one: regions is bigquery.table('proj.raw.regions') on region_id = regions.id
//!   dimension: status_group is pick 'open' when status = 'new' else 'closed'
//!   measure: revenue is amount.sum()
//!   measure: order_count is count()
//! }
//! run: orders -> { group_by: regions.name; aggregate: revenue, order_count }
//! run: orders -> { group_by: status_group; aggregate: revenue }
//! ```
//!
//! [`check_serving`] reads the sources with [`kumosql_pipeline::malloy::read_malloy`] (the run
//! file and its imports, read through a caller-supplied loader such as
//! [`kumosql_pipeline::malloy_check::import_loader`]), compiles every run to BigQuery SQL and
//! stacks the runs as `UNION ALL BY NAME`. There is no Malloy compiler in the workspace, so this
//! is a small, honest one for the common subset:
//!
//! * `run: src -> { group_by: ..., aggregate: ..., where: ..., having: ..., order_by: ...,
//!   limit: ... }`, `run: src -> view_name` (a `view:` of the source), `run: named_query`;
//! * dimension and measure references, expanded recursively, and join paths `alias.field` with
//!   the `LEFT JOIN`s the source declares (`join_one: x with fk`, `join_one: x is ... on ...`);
//! * aggregates `count()`, `count(x)` and `count(distinct x)` (both distinct counts),
//!   `x.count()`, `sum(x)`, `x.sum()`, `avg`, `min`, `max`, filtered aggregates
//!   `agg { where: ... }`, literals, arithmetic, comparisons, `and`/`or`/`not`, `is null`,
//!   simple `pick ... when ... else ...`, a few scalar functions and casts to `string`, `date`,
//!   `timestamp` and `boolean`. `!=` and `not` keep Malloy's null handling
//!   (`COALESCE(a != b, TRUE)`); a sum keeps Malloy's 0 for no values (`COALESCE(SUM(x), 0)`);
//!   `%` is `MOD`.
//!
//! Anything else (`nest:`, `calculate:`, `select:`, multi-stage pipelines, refinements, `?`
//! alternations and pattern matches, time truncation `.day`, time literals, `join_many` and
//! `join_cross`, `sum`/`avg` across a join (Malloy computes those at the joined source's grain),
//! `rename:`, `accept:` and `except:` in the source or a joined source, definitions that refer to
//! each other in a cycle,
//! `limit` without `order_by` (Malloy's default ordering)) makes that run `unknown` with the
//! reason; the rest of the report is still produced. `join_one` joins are read as many-to-one on
//! the joined source's key, as Malloy assumes; that assumption is listed in the report.
//!
//! The report ([`ServingReport`]) holds per run the SQL, output columns (type, dimension or
//! measure, additivity) and grain; the stacked SQL; the column comparison with the target
//! (missing either way, type mismatches where both types are known from the schema snapshot or
//! simple aggregate rules, never guessed); layout-only differences apart from semantic ones; and,
//! when [`ServingOptions::equivalence`] or [`ServingOptions::synthetic`] is set, a static proof
//! attempt by `kumosql-prover` and a comparison over seeded synthetic data. Neither claims more
//! than it found: only the prover can say `proved`, a disagreement on synthetic data is a
//! refutation, an agreement only evidence.
//!
//! Additivity tells whether a measure can be summed across stacked rows: `additive` (`sum`,
//! `count`, and sums, differences and constant multiples of those), `non_additive` (distinct
//! counts, averages, ratios), `reaggregable` (`min`/`max`: not summable, but the min of mins and
//! the max of maxes are right) or `unknown`. Dimensions have none.
//!
//! Everything runs locally; nothing is written. Reasons name fields and constructs, never quote
//! SQL, Malloy text or data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use kumosql_pipeline::malloy::{read_malloy, MalloySource};
use kumosql_pipeline::malloy_check::{import_loader, read_files, ImportLoader, MalloyInputError};
use kumosql_pipeline::{Pipeline, SchemaField, SchemaFile};
use kumosql_prover::synthetic::{
    check_result_equivalence_with_runner, synthetic_schema_for, BuiltinRunner, QueryOutput,
    QueryRunner, ResultEquivalenceStatus, RunnerError, SyntheticDataset,
};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use serde::{Deserialize, Serialize};

use crate::table_profile::{profile_query, DeclaredGrains};

/// Files read at most (the run file and its imports).
pub const MAX_FILES: usize = 200;
/// How deep field references may expand.
const MAX_DEPTH: usize = 32;
/// How deep one expression may nest (brackets, `not`, `-`, filters) before it is not read.
const MAX_PARSE_DEPTH: usize = 128;

// ================================================================================ public types

/// How far to go.
#[derive(Debug, Clone, PartialEq)]
pub struct ServingOptions {
    /// Try a static proof with `kumosql-prover` that the stacked runs equal the target's SQL.
    pub equivalence: bool,
    /// Compare the stacked runs and the target's SQL over seeded synthetic data.
    pub synthetic: bool,
    /// Seeds of the synthetic comparison.
    pub seeds: Vec<u64>,
    /// Time limit of each proof attempt (`None`: none).
    pub timeout: Option<Duration>,
}

impl Default for ServingOptions {
    fn default() -> Self {
        ServingOptions {
            equivalence: false,
            synthetic: false,
            seeds: (0..8).collect(),
            timeout: Some(Duration::from_secs(20)),
        }
    }
}

/// What to check.
pub struct ServingInput<'a> {
    /// The Malloy file holding the `run:` statements, `(name, text)`.
    pub run_file: (String, String),
    /// Other Malloy files `(name, text)` whose sources the runs may use, read before the run file
    /// (imports are followed through `load_import` either way).
    pub files: Vec<(String, String)>,
    /// Reads an imported file: `(importing file, import text)` -> `(name, text)`.
    pub load_import: Option<ImportLoader<'a>>,
    /// The table the runs should serve: a model of `pipeline`, or a table of `schema`.
    pub target: String,
    /// The loaded project: the target model's SQL, output columns and grain.
    pub pipeline: Option<&'a Pipeline>,
    /// Column types of base tables and of the target.
    pub schema: Option<&'a SchemaFile>,
    /// Optional target SQL when `pipeline` is `None` or lacks the target model.
    pub target_sql: Option<String>,
    /// Optional declared grain keys for the target, used when no grain is derived from SQL.
    pub target_grain: Option<Vec<String>>,
    pub options: ServingOptions,
}

impl<'a> ServingInput<'a> {
    /// A run file and a target, nothing else.
    pub fn new(
        run_file_name: impl Into<String>,
        run_file_text: impl Into<String>,
        target: impl Into<String>,
    ) -> Self {
        ServingInput {
            run_file: (run_file_name.into(), run_file_text.into()),
            files: Vec::new(),
            load_import: None,
            target: target.into(),
            pipeline: None,
            schema: None,
            target_sql: None,
            target_grain: None,
            options: ServingOptions::default(),
        }
    }

    /// Supply the target query SQL directly when no [`Pipeline`] holds it.
    pub fn with_target_sql(mut self, sql: impl Into<String>) -> Self {
        self.target_sql = Some(sql.into());
        self
    }

    /// Declare the target's grain keys explicitly when they cannot be derived from SQL.
    pub fn with_target_grain(mut self, keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.target_grain = Some(keys.into_iter().map(Into::into).collect());
        self
    }
}

/// Whether a run was compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Compiled,
    Unknown,
}

/// A `group_by:` output or an `aggregate:` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    Dimension,
    Measure,
}

/// Whether a measure can be summed across stacked rows (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Additivity {
    Additive,
    NonAdditive,
    /// `min`/`max`: not summable, but re-aggregable with `MIN`/`MAX`.
    Reaggregable,
    Unknown,
}

/// One output column of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputColumn {
    pub name: String,
    /// The BigQuery type, when known.
    #[serde(rename = "type")]
    pub column_type: Option<String>,
    pub kind: ColumnKind,
    /// `None` for dimensions.
    pub additivity: Option<Additivity>,
}

/// One `run:` statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    /// Position among the file's runs, from 0.
    pub index: usize,
    /// The source the run reads, when read.
    pub source: Option<String>,
    pub line: usize,
    pub status: RunStatus,
    /// Why the run is `unknown`.
    pub reason: Option<String>,
    pub compiled_sql: Option<String>,
    pub output_columns: Vec<OutputColumn>,
    /// Whether `output_columns` lists every output (false when part of the run was not read).
    pub outputs_complete: bool,
    /// The `group_by:` output names: the run's grain.
    pub group_by: Vec<String>,
}

/// A column whose run type and target type differ.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypeMismatch {
    pub column: String,
    pub run_type: String,
    pub target_type: String,
    /// The runs producing the column with `run_type`.
    pub runs: Vec<usize>,
}

/// One column of the stacked result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnSummary {
    pub name: String,
    pub kind: ColumnKind,
    /// The type the runs produce, when every producing run's type is known and they agree.
    #[serde(rename = "type")]
    pub column_type: Option<String>,
    pub target_type: Option<String>,
    /// Across the producing runs: one value when they agree, else `unknown`; `None` for
    /// dimensions.
    pub additivity: Option<Additivity>,
    /// The runs producing it.
    pub runs: Vec<usize>,
    pub in_target: Option<bool>,
}

/// The runs' columns against the target's.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColumnComparison {
    /// The target's columns, in order, when known.
    pub target_columns: Option<Vec<String>>,
    /// Columns the runs produce and the target lacks (`None`: not known).
    pub missing_in_target: Option<Vec<String>>,
    /// Columns the target has and no run produces (`None`: not known).
    pub missing_in_runs: Option<Vec<String>>,
    pub type_mismatches: Vec<TypeMismatch>,
    pub per_column: Vec<ColumnSummary>,
}

/// The keys of one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunGrain {
    pub index: usize,
    pub keys: Vec<String>,
}

/// Which runs group by which columns, and the target's grain.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GrainReport {
    pub runs: Vec<RunGrain>,
    /// Every run key, first spelling kept.
    pub union_keys: Vec<String>,
    /// The target's grain keys, when known.
    pub target: Option<Vec<String>>,
    /// `derived`, `declared` or `unknown`.
    pub target_status: String,
    pub target_reason: Option<String>,
}

/// A difference in how rows or columns are laid out, apart from what they mean.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutDifference {
    /// `stacked_vs_merged_rows`, `rows_per_run`, `null_filled_columns`, `column_order`,
    /// `name_case`.
    pub kind: String,
    pub detail: String,
    pub columns: Vec<String>,
}

/// `proved`, `refuted` or `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EquivalenceLevel {
    Proved,
    Refuted,
    Unknown,
}

/// What the static prover said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverOutcome {
    pub status: EquivalenceLevel,
    pub reason: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    pub timed_out: bool,
}

/// What the synthetic comparison found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyntheticOutcome {
    /// `equivalent`, `different`, `error` or `inconclusive`.
    pub status: String,
    pub reason: String,
    pub seeds_checked: Vec<u64>,
    pub failing_seed: Option<u64>,
    /// `kumosql-prover` or `kumosql-eval`.
    pub engine: String,
}

/// One comparison of two queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub status: EquivalenceLevel,
    pub reason: String,
    /// The query standing for the runs.
    pub left_sql: String,
    /// The target's query.
    pub right_sql: String,
    pub prover: Option<ProverOutcome>,
    pub synthetic: Option<SyntheticOutcome>,
}

/// Equivalence of the stacked runs and the target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EquivalenceReport {
    /// The result for the stacked rows as they are.
    pub status: EquivalenceLevel,
    pub reason: String,
    /// The stacked runs (as an aligned `UNION ALL`) against the target's SQL.
    pub stacked: Option<Comparison>,
    /// The stacked rows merged to one row per key (`MAX` of each measure), when the layout
    /// allows it: a `proved` here with a `refuted` above is a layout-only difference.
    pub merged: Option<Comparison>,
    pub notes: Vec<String>,
}

/// Something that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownItem {
    pub what: String,
    pub reason: String,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServingReport {
    pub target: String,
    /// The pipeline model the target names, when found.
    pub target_model: Option<String>,
    pub runs: Vec<RunReport>,
    /// Every run (NULL-filled to the same columns) joined with `UNION ALL BY NAME`; `None` when
    /// a run was not compiled.
    pub stacked_sql: Option<String>,
    pub columns: ColumnComparison,
    pub grain: GrainReport,
    pub layout: Vec<LayoutDifference>,
    /// Only when requested.
    pub equivalence: Option<EquivalenceReport>,
    /// What the compiled SQL rests on (Malloy's join assumptions, division).
    pub assumptions: Vec<String>,
    pub unknown: Vec<UnknownItem>,
}

impl ServingReport {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

// ================================================================================ tokens

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum K {
    Word,
    /// A backticked name.
    Quoted,
    Str,
    Num,
    Punct,
    /// `@2024-01-01` and the like.
    At,
}

#[derive(Debug, Clone, PartialEq)]
struct Tok {
    kind: K,
    text: String,
    line: usize,
}

impl Tok {
    fn is(&self, text: &str) -> bool {
        matches!(self.kind, K::Punct | K::Word) && self.text == text
    }
    fn word(&self) -> bool {
        matches!(self.kind, K::Word | K::Quoted)
    }
    fn word_is(&self, text: &str) -> bool {
        self.kind == K::Word && self.text.eq_ignore_ascii_case(text)
    }
    /// How a reason may name the token: words and punctuation as written, never string contents.
    fn describe(&self) -> String {
        match self.kind {
            K::Str => "a string".into(),
            K::Num => "a number".into(),
            K::At => "a time literal".into(),
            _ => format!("`{}`", self.text.chars().take(40).collect::<String>()),
        }
    }
}

const PUNCT2: [&str; 8] = ["->", "::", "!=", ">=", "<=", "!~", "=>", "<>"];

fn lex(text: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if (c == '/' && next == Some('/')) || (c == '-' && next == Some('-')) || c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let start = line;
            i += 2;
            loop {
                if i + 1 >= chars.len() {
                    return Err(format!("a comment opened on line {start} never closes"));
                }
                if chars[i] == '\n' {
                    line += 1;
                }
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if c == '\'' || c == '"' {
            let start = line;
            let triple = next == Some(c) && chars.get(i + 2) == Some(&c);
            let mut value = String::new();
            i += if triple { 3 } else { 1 };
            loop {
                if i >= chars.len() || (!triple && chars[i] == '\n') {
                    return Err(format!("a string opened on line {start} never closes"));
                }
                let ch = chars[i];
                if triple {
                    if ch == c && chars.get(i + 1) == Some(&c) && chars.get(i + 2) == Some(&c) {
                        i += 3;
                        break;
                    }
                } else if ch == c {
                    i += 1;
                    break;
                }
                if ch == '\\' && i + 1 < chars.len() {
                    let e = chars[i + 1];
                    value.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        other => other,
                    });
                    i += 2;
                    continue;
                }
                if ch == '\n' {
                    line += 1;
                }
                value.push(ch);
                i += 1;
            }
            out.push(Tok {
                kind: K::Str,
                text: value,
                line: start,
            });
        } else if c == '`' {
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && chars[j] != '`' && chars[j] != '\n' {
                j += 1;
            }
            if j >= chars.len() || chars[j] != '`' {
                return Err(format!("a backticked name on line {line} never closes"));
            }
            out.push(Tok {
                kind: K::Quoted,
                text: chars[start..j].iter().collect(),
                line,
            });
            i = j + 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Tok {
                kind: K::Word,
                text: chars[start..i].iter().collect(),
                line,
            });
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                let mut j = i + 1;
                if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                    j += 1;
                }
                if j < chars.len() && chars[j].is_ascii_digit() {
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
            out.push(Tok {
                kind: K::Num,
                text: chars[start..i].iter().collect(),
                line,
            });
        } else if c == '@' {
            let start = i;
            i += 1;
            while i < chars.len()
                && !chars[i].is_whitespace()
                && !matches!(chars[i], ')' | ',' | '}' | ']' | '(' | '{')
            {
                i += 1;
            }
            out.push(Tok {
                kind: K::At,
                text: chars[start..i].iter().collect(),
                line,
            });
        } else {
            let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
            if PUNCT2.contains(&two.as_str()) {
                out.push(Tok {
                    kind: K::Punct,
                    text: two,
                    line,
                });
                i += 2;
            } else {
                out.push(Tok {
                    kind: K::Punct,
                    text: c.to_string(),
                    line,
                });
                i += 1;
            }
        }
    }
    Ok(out)
}

/// Bracket depth before each token; `None` when they do not balance.
fn depths(tokens: &[Tok]) -> Option<Vec<i32>> {
    let mut depth = 0;
    let mut out = Vec::with_capacity(tokens.len());
    for t in tokens {
        if t.kind == K::Punct && matches!(t.text.as_str(), ")" | "]" | "}") {
            depth -= 1;
            if depth < 0 {
                return None;
            }
        }
        out.push(depth);
        if t.kind == K::Punct && matches!(t.text.as_str(), "(" | "[" | "{") {
            depth += 1;
        }
    }
    (depth == 0).then_some(out)
}

/// The index of the bracket closing the one at `open`.
fn closing(tokens: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        if t.kind != K::Punct {
            continue;
        }
        match t.text.as_str() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

const CONTINUES_AFTER: [&str; 22] = [
    ",", "=", "!=", ">", "<", ">=", "<=", "+", "-", "*", "/", "%", "(", "and", "or", "not", "is",
    "when", "else", "pick", "?", "::",
];
const CONTINUES_BEFORE: [&str; 20] = [
    "=", "!=", ">", "<", ">=", "<=", "+", "-", "*", "/", "%", "and", "or", "when", "else", "pick",
    "?", "::", "{", ".",
];

/// Split a list at depth-0 commas and semicolons, and at line breaks that cannot continue an
/// expression.
fn split_items(tokens: &[Tok]) -> Vec<Vec<Tok>> {
    let depth = depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let mut items: Vec<Vec<Tok>> = Vec::new();
    let mut current: Vec<Tok> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if depth[i] == 0 && (t.is(",") || t.is(";")) {
            if !current.is_empty() {
                items.push(std::mem::take(&mut current));
            }
            continue;
        }
        if depth[i] == 0 && !current.is_empty() {
            let prev = &tokens[i - 1];
            let breaks = t.line > prev.line
                && !(matches!(prev.kind, K::Punct | K::Word)
                    && CONTINUES_AFTER.contains(&prev.text.to_ascii_lowercase().as_str()))
                && !(matches!(t.kind, K::Punct | K::Word)
                    && CONTINUES_BEFORE.contains(&t.text.to_ascii_lowercase().as_str()));
            if breaks {
                items.push(std::mem::take(&mut current));
            }
        }
        current.push(t.clone());
    }
    if !current.is_empty() {
        items.push(current);
    }
    items
}

/// Split a block body at depth-0 `keyword:` marks (not `::`): `(keyword, body)` in order, and
/// whatever precedes the first mark under an empty keyword.
fn split_properties(tokens: &[Tok]) -> Vec<(String, Vec<Tok>)> {
    let depth = depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let marks: Vec<usize> = (0..tokens.len())
        .filter(|&i| {
            depth[i] == 0
                && tokens[i].kind == K::Word
                && tokens.get(i + 1).is_some_and(|n| n.is(":"))
                && !(i > 0 && tokens[i - 1].is("."))
        })
        .collect();
    let mut out = Vec::new();
    let first = marks.first().copied().unwrap_or(tokens.len());
    if first > 0 {
        let lead: Vec<Tok> = tokens[..first]
            .iter()
            .filter(|t| !t.is(";"))
            .cloned()
            .collect();
        if !lead.is_empty() {
            out.push((String::new(), lead));
        }
    }
    for (n, &m) in marks.iter().enumerate() {
        let end = marks.get(n + 1).copied().unwrap_or(tokens.len());
        out.push((
            tokens[m].text.to_ascii_lowercase(),
            tokens[(m + 2).min(end)..end].to_vec(),
        ));
    }
    out
}

/// `name is rest` or `rest`.
fn named(item: &[Tok]) -> (Option<String>, &[Tok]) {
    if item.len() >= 2 && item[0].word() && item[1].word_is("is") {
        (Some(item[0].text.clone()), &item[2..])
    } else {
        (None, item)
    }
}

// ================================================================================ the model

#[derive(Debug, Clone)]
enum JoinCond {
    With(Vec<Tok>),
    On(Vec<Tok>),
    None,
}

#[derive(Debug, Clone)]
struct JoinDef {
    alias: String,
    /// `one`, `many` or `cross`.
    kind: String,
    source: Option<String>,
    table: Option<String>,
    unread: Option<String>,
    cond: JoinCond,
}

/// What this module reads about a source statement itself: joins with their conditions, views.
#[derive(Debug, Clone, Default)]
struct SourceExtra {
    extends: Option<String>,
    joins: Vec<JoinDef>,
    views: Vec<(String, Vec<Tok>)>,
    /// Properties that change which names the source has, which this module does not apply.
    unread: Vec<String>,
}

/// A source, inheritance resolved.
#[derive(Debug, Clone, Default)]
struct Src {
    name: String,
    table: Option<String>,
    primary_key: Option<String>,
    /// Lower-case name -> (kind, expression text).
    fields: BTreeMap<String, (String, String)>,
    filters: Vec<String>,
    joins: BTreeMap<String, JoinDef>,
    views: BTreeMap<String, Vec<Tok>>,
    unknown: Vec<String>,
}

#[derive(Debug, Default)]
struct Model {
    sources: BTreeMap<String, Rc<Src>>,
    queries: BTreeMap<String, Vec<Tok>>,
    /// `(line, tokens after "run:")` of the run file.
    runs: Vec<(usize, Vec<Tok>)>,
    unknown: Vec<UnknownItem>,
}

/// `table('...')`, `conn.table('...')`, or a source name.
fn read_base(head: &[Tok]) -> (Option<String>, Option<String>, Option<String>) {
    for (i, t) in head.iter().enumerate() {
        if t.word_is("table") && head.get(i + 1).is_some_and(|n| n.is("(")) {
            if let Some(p) = head.get(i + 2).filter(|p| p.kind == K::Str) {
                let path = p.text.trim();
                let path = path.rsplit(':').next().unwrap_or(path).trim();
                if !path.is_empty() {
                    return (None, Some(path.to_string()), None);
                }
            }
        }
    }
    if head.len() == 1 && head[0].word() {
        return (Some(head[0].text.clone()), None, None);
    }
    (
        None,
        None,
        Some("a join whose source is not a table or a named source".into()),
    )
}

fn read_join(kind: &str, item: &[Tok]) -> Option<JoinDef> {
    let depth = depths(item).unwrap_or_else(|| vec![0; item.len()]);
    let cut = (0..item.len())
        .find(|&i| depth[i] == 0 && (item[i].word_is("with") || item[i].word_is("on")));
    let (head, cond) = match cut {
        Some(c) => (
            &item[..c],
            if item[c].word_is("with") {
                JoinCond::With(item[c + 1..].to_vec())
            } else {
                JoinCond::On(item[c + 1..].to_vec())
            },
        ),
        None => (item, JoinCond::None),
    };
    let first = head.first().filter(|t| t.word())?;
    let alias = first.text.clone();
    let (source, table, unread) = if head.len() == 1 {
        (Some(alias.clone()), None, None)
    } else if head.len() > 2 && head[1].word_is("is") {
        read_base(&head[2..])
    } else {
        (
            None,
            None,
            Some("a join written in a form this reader does not know".into()),
        )
    };
    Some(JoinDef {
        alias,
        kind: kind.trim_start_matches("join_").to_string(),
        source,
        table,
        unread,
        cond,
    })
}

/// Joins and views of one `source:` statement (tokens after `source:`).
fn read_source_extra(tokens: &[Tok]) -> Option<(String, SourceExtra)> {
    if tokens.len() < 3 || !tokens[0].word() || !tokens[1].word_is("is") {
        return None;
    }
    let name = tokens[0].text.clone();
    let depth = depths(tokens)?;
    let brace = (2..tokens.len()).find(|&i| depth[i] == 0 && tokens[i].is("{"));
    let head: Vec<Tok> = tokens[2..brace.unwrap_or(tokens.len())]
        .iter()
        .filter(|t| {
            !(t.word_is("extend") || t.word_is("include") || t.word_is("refine") || t.is("+"))
        })
        .cloned()
        .collect();
    let mut extra = SourceExtra::default();
    if head.len() == 1 && head[0].word() {
        extra.extends = Some(head[0].text.clone());
    }
    if let Some(b) = brace {
        let end = closing(tokens, b).unwrap_or(tokens.len());
        let inner = &tokens[b + 1..end.min(tokens.len())];
        for (keyword, body) in split_properties(inner) {
            match keyword.as_str() {
                "join_one" | "join_many" | "join_cross" => {
                    for item in split_items(&body) {
                        if let Some(j) = read_join(&keyword, &item) {
                            extra.joins.push(j);
                        }
                    }
                }
                "rename" | "accept" | "except" => extra.unread.push(format!(
                    "`{keyword}:` is not applied by the serving compiler"
                )),
                "view" | "query" => {
                    let d = depths(&body).unwrap_or_else(|| vec![0; body.len()]);
                    let marks: Vec<usize> = (0..body.len())
                        .filter(|&i| {
                            d[i] == 0
                                && body[i].word()
                                && body.get(i + 1).is_some_and(|n| n.word_is("is"))
                        })
                        .collect();
                    for (n, &m) in marks.iter().enumerate() {
                        let stop = marks.get(n + 1).copied().unwrap_or(body.len());
                        extra
                            .views
                            .push((body[m].text.clone(), body[(m + 2).min(stop)..stop].to_vec()));
                    }
                }
                _ => {}
            }
        }
    }
    Some((name, extra))
}

/// Top-level statements: `(keyword, line, tokens after the colon)`.
fn statements(tokens: &[Tok]) -> Result<Vec<(String, usize, Vec<Tok>)>, String> {
    let depth = depths(tokens).ok_or("brackets or braces that do not balance")?;
    let starts: Vec<usize> = (0..tokens.len())
        .filter(|&i| {
            let t = &tokens[i];
            depth[i] == 0
                && t.kind == K::Word
                && matches!(
                    t.text.as_str(),
                    "source" | "run" | "query" | "import" | "explore"
                )
                && (t.text == "import" || tokens.get(i + 1).is_some_and(|n| n.is(":")))
                && !(i > 0 && tokens[i - 1].is("."))
        })
        .collect();
    Ok(starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
            let skip = if tokens[s].text == "import" { 1 } else { 2 };
            (
                tokens[s].text.clone(),
                tokens[s].line,
                tokens[(s + skip).min(end)..end]
                    .iter()
                    .filter(|t| !t.is(";"))
                    .cloned()
                    .collect(),
            )
        })
        .collect())
}

struct Loaded {
    name: String,
    text: String,
}

fn build_model(input: &ServingInput<'_>) -> Model {
    let mut model = Model::default();
    // Files in reading order: each file after the files it imports.
    let mut order: Vec<Loaded> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    fn visit(
        name: &str,
        text: &str,
        load: Option<ImportLoader<'_>>,
        seen: &mut BTreeSet<String>,
        order: &mut Vec<Loaded>,
        unknown: &mut Vec<UnknownItem>,
    ) {
        if !seen.insert(name.to_string()) {
            return;
        }
        if seen.len() > MAX_FILES {
            unknown.push(UnknownItem {
                what: format!("import in {name}"),
                reason: format!("more than {MAX_FILES} files; the rest were not read"),
            });
            return;
        }
        if let Ok(tokens) = lex(text) {
            if let Ok(stmts) = statements(&tokens) {
                for (kw, _, toks) in &stmts {
                    if kw != "import" {
                        continue;
                    }
                    for spec in toks.iter().filter(|t| t.kind == K::Str) {
                        match load.and_then(|l| l(name, &spec.text)) {
                            Some((n, t)) => visit(&n, &t, load, seen, order, unknown),
                            None => unknown.push(UnknownItem {
                                what: format!("an import in {name}"),
                                reason:
                                    "the imported file was not read; sources it defines are unknown"
                                        .into(),
                            }),
                        }
                    }
                }
            }
        }
        order.push(Loaded {
            name: name.to_string(),
            text: text.to_string(),
        });
    }
    for (name, text) in &input.files {
        visit(
            name,
            text,
            input.load_import,
            &mut seen,
            &mut order,
            &mut model.unknown,
        );
    }
    let (run_name, run_text) = &input.run_file;
    visit(
        run_name,
        run_text,
        input.load_import,
        &mut seen,
        &mut order,
        &mut model.unknown,
    );

    let mut known: BTreeMap<String, MalloySource> = BTreeMap::new();
    let mut extras: BTreeMap<String, SourceExtra> = BTreeMap::new();
    for file in &order {
        let read = read_malloy(&file.text, &known);
        for (what, reason) in &read.unknown {
            model.unknown.push(UnknownItem {
                what: format!("{}: {what}", file.name),
                reason: reason.clone(),
            });
        }
        for s in read.sources {
            known.insert(s.name.clone(), s);
        }
        let tokens = match lex(&file.text) {
            Ok(t) => t,
            Err(reason) => {
                model.unknown.push(UnknownItem {
                    what: file.name.clone(),
                    reason: format!("{reason}; the file was not read"),
                });
                continue;
            }
        };
        let stmts = match statements(&tokens) {
            Ok(s) => s,
            Err(reason) => {
                model.unknown.push(UnknownItem {
                    what: file.name.clone(),
                    reason: format!("{reason}; the file was not read"),
                });
                continue;
            }
        };
        let is_run_file = file.name == *run_name;
        for (kw, line, toks) in stmts {
            match kw.as_str() {
                "source" | "explore" => {
                    if let Some((name, extra)) = read_source_extra(&toks) {
                        extras.insert(name, extra);
                    }
                }
                "query" => {
                    if toks.len() > 2 && toks[0].word() && toks[1].word_is("is") {
                        model
                            .queries
                            .insert(toks[0].text.clone(), toks[2..].to_vec());
                    } else if is_run_file {
                        // an unnamed `query:` runs like `run:` in older Malloy
                        model.runs.push((line, toks));
                    }
                }
                "run" if is_run_file => model.runs.push((line, toks)),
                _ => {}
            }
        }
    }
    for (name, source) in &known {
        let mut src = Src {
            name: name.clone(),
            table: source.table.clone(),
            primary_key: source.primary_key.clone(),
            fields: source
                .fields
                .iter()
                .map(|f| {
                    (
                        f.name.to_ascii_lowercase(),
                        (f.kind.clone(), f.expression.clone()),
                    )
                })
                .collect(),
            filters: source.filters.clone(),
            unknown: source.unknown.clone(),
            ..Src::default()
        };
        // joins and views along the `extends` chain, a source's own replacing its parent's
        let mut chain: Vec<&SourceExtra> = Vec::new();
        let mut at = Some(name.clone());
        let mut visited = BTreeSet::new();
        while let Some(n) = at {
            if !visited.insert(n.clone()) {
                break;
            }
            match extras.get(&n) {
                Some(e) => {
                    chain.push(e);
                    at = e.extends.clone();
                }
                None => break,
            }
        }
        for e in chain.iter().rev() {
            for j in &e.joins {
                src.joins.insert(j.alias.clone(), j.clone());
            }
            for (v, toks) in &e.views {
                src.views.insert(v.clone(), toks.clone());
            }
            for u in &e.unread {
                if !src.unknown.contains(u) {
                    src.unknown.push(u.clone());
                }
            }
        }
        model.sources.insert(name.clone(), Rc::new(src));
    }
    model
}

// ================================================================================ expressions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFn {
    fn of(name: &str) -> Option<AggFn> {
        Some(match name.to_ascii_lowercase().as_str() {
            "count" => AggFn::Count,
            "sum" => AggFn::Sum,
            "avg" => AggFn::Avg,
            "min" => AggFn::Min,
            "max" => AggFn::Max,
            _ => return None,
        })
    }
    fn sql(self) -> &'static str {
        match self {
            AggFn::Count => "COUNT",
            AggFn::Sum => "SUM",
            AggFn::Avg => "AVG",
            AggFn::Min => "MIN",
            AggFn::Max => "MAX",
        }
    }
}

/// A Malloy expression as read.
#[derive(Debug, Clone)]
enum MExpr {
    Path(Vec<String>),
    Num(String),
    Str(String),
    Bool(bool),
    Null,
    Neg(Box<MExpr>),
    Not(Box<MExpr>),
    Bin(String, Box<MExpr>, Box<MExpr>),
    IsNull(Box<MExpr>, bool),
    /// `path` is the receiver of a method aggregate (`x.sum()`, `j.count()`).
    Agg {
        func: AggFn,
        arg: Option<Box<MExpr>>,
        distinct: bool,
        receiver: Vec<String>,
    },
    Filtered(Box<MExpr>, Vec<MExpr>),
    Call(String, Vec<MExpr>),
    Pick(Vec<(MExpr, MExpr)>, Option<Box<MExpr>>),
    Cast(Box<MExpr>, String),
}

const SCALAR_FUNCTIONS: [(&str, &str); 19] = [
    ("concat", "CONCAT"),
    ("lower", "LOWER"),
    ("upper", "UPPER"),
    ("trim", "TRIM"),
    ("ltrim", "LTRIM"),
    ("rtrim", "RTRIM"),
    ("length", "LENGTH"),
    ("substr", "SUBSTR"),
    ("coalesce", "COALESCE"),
    ("ifnull", "IFNULL"),
    ("nullif", "NULLIF"),
    ("abs", "ABS"),
    ("round", "ROUND"),
    ("floor", "FLOOR"),
    ("ceil", "CEIL"),
    ("greatest", "GREATEST"),
    ("least", "LEAST"),
    ("starts_with", "STARTS_WITH"),
    ("ends_with", "ENDS_WITH"),
];
const TIME_PARTS: [&str; 8] = [
    "year", "quarter", "month", "week", "day", "hour", "minute", "second",
];

struct Parser<'t> {
    toks: &'t [Tok],
    pos: usize,
    /// Nesting so far, counted across the parsers of nested parts.
    depth: usize,
}

type PResult<T> = Result<T, String>;

impl<'t> Parser<'t> {
    fn peek(&self) -> Option<&'t Tok> {
        self.toks.get(self.pos)
    }
    fn peek_at(&self, n: usize) -> Option<&'t Tok> {
        self.toks.get(self.pos + n)
    }
    fn bump(&mut self) -> Option<&'t Tok> {
        let t = self.toks.get(self.pos);
        self.pos += 1;
        t
    }
    fn expect(&mut self, text: &str) -> PResult<()> {
        match self.bump() {
            Some(t) if t.is(text) => Ok(()),
            Some(t) => Err(format!("expected `{text}`, found {}", t.describe())),
            None => Err(format!("expected `{text}`")),
        }
    }

    fn whole(toks: &'t [Tok]) -> PResult<MExpr> {
        Parser::whole_at(toks, 0)
    }

    fn whole_at(toks: &'t [Tok], depth: usize) -> PResult<MExpr> {
        let mut p = Parser {
            toks,
            pos: 0,
            depth,
        };
        let e = p.expr(0)?;
        match p.peek() {
            None => Ok(e),
            Some(t) => Err(format!("could not read the expression at {}", t.describe())),
        }
    }

    fn infix(t: &Tok) -> Option<(u8, &'static str)> {
        if t.kind == K::Word {
            return match t.text.to_ascii_lowercase().as_str() {
                "or" => Some((1, "OR")),
                "and" => Some((2, "AND")),
                _ => None,
            };
        }
        if t.kind != K::Punct {
            return None;
        }
        Some(match t.text.as_str() {
            "=" => (4, "="),
            "!=" => (4, "!="),
            "<>" => (4, "!="),
            ">" => (4, ">"),
            "<" => (4, "<"),
            ">=" => (4, ">="),
            "<=" => (4, "<="),
            "+" => (5, "+"),
            "-" => (5, "-"),
            "*" => (6, "*"),
            "/" => (6, "/"),
            "%" => (6, "%"),
            _ => return None,
        })
    }

    fn expr(&mut self, min: u8) -> PResult<MExpr> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err("an expression nests too deeply".into());
        }
        self.depth += 1;
        let out = self.expr_inner(min);
        self.depth -= 1;
        out
    }

    fn expr_inner(&mut self, min: u8) -> PResult<MExpr> {
        let mut left = self.prefix()?;
        while let Some(t) = self.peek() {
            if t.is("::") {
                self.bump();
                let ty = self
                    .bump()
                    .filter(|t| t.word())
                    .ok_or("a cast without a type")?;
                let sql = match ty.text.to_ascii_lowercase().as_str() {
                    "string" => "STRING",
                    "date" => "DATE",
                    "timestamp" => "TIMESTAMP",
                    "boolean" => "BOOL",
                    other => {
                        return Err(format!(
                            "a cast to `{other}`: which BigQuery type Malloy picks is not modelled"
                        ))
                    }
                };
                left = MExpr::Cast(Box::new(left), sql.into());
                continue;
            }
            if t.is("?") {
                return Err("Malloy's `?` (apply or alternation) is not compiled".into());
            }
            if t.is("~") || t.is("!~") {
                return Err("a Malloy pattern match (`~`) is not compiled".into());
            }
            if t.word_is("is") && min <= 4 {
                self.bump();
                let negated = self.peek().is_some_and(|n| n.word_is("not"));
                if negated {
                    self.bump();
                }
                match self.bump() {
                    Some(n) if n.word_is("null") => {}
                    _ => return Err("`is` not followed by `null` or `not null`".into()),
                }
                left = MExpr::IsNull(Box::new(left), negated);
                continue;
            }
            if t.word_is("in") || t.word_is("for") || t.word_is("to") {
                return Err(format!(
                    "`{}` (a Malloy range or list) is not compiled",
                    t.text
                ));
            }
            let Some((prec, op)) = Self::infix(t) else {
                break;
            };
            if prec < min.max(1) {
                break;
            }
            self.bump();
            let right = self.expr(prec + 1)?;
            left = MExpr::Bin(op.into(), Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn prefix(&mut self) -> PResult<MExpr> {
        let t = self.bump().ok_or("an expression ends early")?;
        match t.kind {
            K::Num => return Ok(MExpr::Num(t.text.clone())),
            K::Str => return Ok(MExpr::Str(t.text.clone())),
            K::At => return Err("a Malloy time literal (`@...`) is not compiled".into()),
            _ => {}
        }
        if t.is("(") {
            let e = self.expr(0)?;
            self.expect(")")?;
            return Ok(e);
        }
        if t.is("-") {
            return Ok(MExpr::Neg(Box::new(self.expr(7)?)));
        }
        if t.word_is("not") {
            return Ok(MExpr::Not(Box::new(self.expr(3)?)));
        }
        if t.word_is("true") || t.word_is("false") {
            return Ok(MExpr::Bool(t.word_is("true")));
        }
        if t.word_is("null") {
            return Ok(MExpr::Null);
        }
        if t.word_is("pick") {
            return self.pick();
        }
        if t.word_is("now") {
            return Err("`now` is not compiled".into());
        }
        if (t.word_is("ungrouped") || t.word_is("all") || t.word_is("exclude"))
            && self.peek().is_some_and(|n| n.is("("))
        {
            return Err(format!("`{}()` is not compiled", t.text));
        }
        if !t.word() {
            return Err(format!("could not read an expression at {}", t.describe()));
        }
        if self.peek().is_some_and(|n| n.is("!")) {
            return Err(format!(
                "`{}!` (a raw SQL function) is not compiled",
                t.text
            ));
        }
        if t.kind == K::Word && self.peek().is_some_and(|n| n.is("(")) {
            let e = self.call(&t.text, Vec::new())?;
            return self.maybe_filter(e);
        }
        let mut path = vec![t.text.clone()];
        while self.peek().is_some_and(|n| n.is(".")) {
            let name = self
                .peek_at(1)
                .filter(|n| n.word())
                .ok_or("a `.` not followed by a name")?;
            self.pos += 2;
            if name.kind == K::Word && self.peek().is_some_and(|n| n.is("(")) {
                let e = self.call(&name.text, path)?;
                return self.maybe_filter(e);
            }
            path.push(name.text.clone());
        }
        if path.len() > 1
            && TIME_PARTS.contains(
                &path
                    .last()
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default()
                    .as_str(),
            )
        {
            return Err("time truncation (`.day`, `.month`, ...) is not compiled".into());
        }
        self.maybe_filter(MExpr::Path(path))
    }

    fn maybe_filter(&mut self, e: MExpr) -> PResult<MExpr> {
        if !self.peek().is_some_and(|n| n.is("{")) {
            return Ok(e);
        }
        let open = self.pos;
        let close = closing(self.toks, open).ok_or("a `{` that never closes")?;
        let inner = &self.toks[open + 1..close];
        self.pos = close + 1;
        let mut conditions = Vec::new();
        for (kw, body) in split_properties(inner) {
            if kw != "where" {
                return Err("a filtered expression with something other than `where:`".into());
            }
            for item in split_items(&body) {
                conditions.push(Parser::whole_at(&item, self.depth + 1)?);
            }
        }
        if conditions.is_empty() {
            return Err("an empty filter".into());
        }
        Ok(MExpr::Filtered(Box::new(e), conditions))
    }

    /// `name(...)`, with the receiver path of a method call (`x.sum()`).
    fn call(&mut self, name: &str, receiver: Vec<String>) -> PResult<MExpr> {
        self.expect("(")?;
        let close_at = closing(self.toks, self.pos - 1).ok_or("a `(` that never closes")?;
        let inner = &self.toks[self.pos..close_at];
        self.pos = close_at + 1;
        let lower = name.to_ascii_lowercase();
        if let Some(func) = AggFn::of(&lower) {
            let mut distinct = false;
            let mut body = inner;
            if body.first().is_some_and(|t| t.word_is("distinct")) {
                distinct = true;
                body = &body[1..];
            }
            let arg = if body.is_empty() {
                None
            } else {
                Some(Box::new(Parser::whole_at(body, self.depth + 1)?))
            };
            if func == AggFn::Count && arg.is_some() {
                // count(x) counts distinct values in Malloy, like count(distinct x)
                distinct = true;
            } else if distinct {
                return Err(format!("`{lower}(distinct ...)` is not Malloy"));
            }
            return Ok(match (arg, receiver.is_empty()) {
                (arg, true) => MExpr::Agg {
                    func,
                    arg,
                    distinct,
                    receiver: Vec::new(),
                },
                (None, false) => MExpr::Agg {
                    func,
                    arg: None,
                    distinct: false,
                    receiver,
                },
                (Some(_), false) => {
                    return Err(format!(
                        "`source.{lower}(expression)` (aggregate locality) is not compiled"
                    ))
                }
            });
        }
        if !receiver.is_empty() {
            return Err(format!("the method `{lower}()` is not compiled"));
        }
        let Some((_, sql)) = SCALAR_FUNCTIONS.iter().find(|(m, _)| *m == lower) else {
            return Err(format!("the function `{lower}` is not compiled"));
        };
        let mut args = Vec::new();
        if !inner.is_empty() {
            let d = depths(inner).unwrap_or_else(|| vec![0; inner.len()]);
            let mut start = 0;
            for i in 0..=inner.len() {
                if i == inner.len() || (d[i] == 0 && inner[i].is(",")) {
                    args.push(Parser::whole_at(&inner[start..i], self.depth + 1)?);
                    start = i + 1;
                }
            }
        }
        Ok(MExpr::Call(sql.to_string(), args))
    }

    fn pick(&mut self) -> PResult<MExpr> {
        let mut arms = Vec::new();
        loop {
            let value = self.expr(0)?;
            match self.bump() {
                Some(t) if t.word_is("when") => {}
                _ => {
                    return Err("a `pick` without `when` (the applied form) is not compiled".into())
                }
            }
            let cond = self.expr(0)?;
            arms.push((value, cond));
            match self.peek() {
                Some(t) if t.word_is("pick") => {
                    self.bump();
                }
                Some(t) if t.word_is("else") => {
                    self.bump();
                    let e = self.expr(0)?;
                    return Ok(MExpr::Pick(arms, Some(Box::new(e))));
                }
                _ => return Err("a `pick` without `else` is not compiled".into()),
            }
        }
    }
}

// ================================================================================ compiled SQL

/// A compiled expression.
#[derive(Debug, Clone, PartialEq)]
enum Ir {
    Col {
        alias: String,
        path: Vec<String>,
        ty: Option<String>,
    },
    Lit(String, Option<String>),
    Null,
    Neg(Box<Ir>),
    /// `COALESCE(NOT x, TRUE)`.
    Not(Box<Ir>),
    Bin(String, Box<Ir>, Box<Ir>),
    IsNull(Box<Ir>, bool),
    Agg {
        func: AggFn,
        distinct: bool,
        arg: Option<Box<Ir>>,
        filter: Option<Box<Ir>>,
    },
    Func(String, Vec<Ir>),
    Case(Vec<(Ir, Ir)>, Option<Box<Ir>>),
    Cast(Box<Ir>, String),
}

fn quote(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain && !kumosql_sql::token::is_reserved_keyword(name) {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', ""))
    }
}

fn quote_table(path: &str) -> String {
    format!("`{}`", path.replace('`', ""))
}

fn sql_string(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

impl Ir {
    fn has_agg(&self) -> bool {
        match self {
            Ir::Agg { .. } => true,
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => false,
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => e.has_agg(),
            Ir::Bin(_, a, b) => a.has_agg() || b.has_agg(),
            Ir::Func(_, args) => args.iter().any(Ir::has_agg),
            Ir::Case(arms, e) => {
                arms.iter().any(|(a, b)| a.has_agg() || b.has_agg())
                    || e.as_ref().is_some_and(|e| e.has_agg())
            }
        }
    }

    fn aliases(&self, out: &mut BTreeSet<String>) {
        match self {
            Ir::Col { alias, .. } => {
                out.insert(alias.clone());
            }
            Ir::Lit(..) | Ir::Null => {}
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => e.aliases(out),
            Ir::Bin(_, a, b) => {
                a.aliases(out);
                b.aliases(out);
            }
            Ir::Agg { arg, filter, .. } => {
                if let Some(a) = arg {
                    a.aliases(out);
                }
                if let Some(f) = filter {
                    f.aliases(out);
                }
            }
            Ir::Func(_, args) => args.iter().for_each(|a| a.aliases(out)),
            Ir::Case(arms, e) => {
                for (a, b) in arms {
                    a.aliases(out);
                    b.aliases(out);
                }
                if let Some(e) = e {
                    e.aliases(out);
                }
            }
        }
    }

    fn is_simple(&self) -> bool {
        matches!(
            self,
            Ir::Col { .. }
                | Ir::Lit(..)
                | Ir::Null
                | Ir::Agg { .. }
                | Ir::Func(..)
                | Ir::Case(..)
                | Ir::Cast(..)
                | Ir::Not(_)
        )
    }

    fn sql(&self) -> String {
        let wrap = |e: &Ir| {
            if e.is_simple() {
                e.sql()
            } else {
                format!("({})", e.sql())
            }
        };
        match self {
            Ir::Col { alias, path, .. } => {
                let mut parts = vec![quote(alias)];
                parts.extend(path.iter().map(|p| quote(p)));
                parts.join(".")
            }
            Ir::Lit(text, _) => text.clone(),
            Ir::Null => "NULL".into(),
            Ir::Neg(e) => format!("-{}", wrap(e)),
            Ir::Not(e) => format!("COALESCE(NOT {}, TRUE)", wrap(e)),
            Ir::Bin(op, a, b) if op == "!=" => {
                format!("COALESCE({} != {}, TRUE)", wrap(a), wrap(b))
            }
            // BigQuery has no `%` operator
            Ir::Bin(op, a, b) if op == "%" => format!("MOD({}, {})", a.sql(), b.sql()),
            Ir::Bin(op, a, b) => format!("{} {op} {}", wrap(a), wrap(b)),
            Ir::IsNull(e, negated) => {
                format!("{} IS {}NULL", wrap(e), if *negated { "NOT " } else { "" })
            }
            Ir::Agg {
                func,
                distinct,
                arg,
                filter,
            } => {
                let inner = match (arg, filter) {
                    (None, None) => "*".to_string(),
                    (None, Some(f)) => format!("CASE WHEN {} THEN 1 END", f.sql()),
                    (Some(a), None) => a.sql(),
                    (Some(a), Some(f)) => format!("CASE WHEN {} THEN {} END", f.sql(), a.sql()),
                };
                let agg = format!(
                    "{}({}{inner})",
                    func.sql(),
                    if *distinct { "DISTINCT " } else { "" }
                );
                // Malloy's sum of no values is 0, not NULL
                if *func == AggFn::Sum {
                    format!("COALESCE({agg}, 0)")
                } else {
                    agg
                }
            }
            Ir::Func(name, args) => format!(
                "{name}({})",
                args.iter().map(Ir::sql).collect::<Vec<_>>().join(", ")
            ),
            Ir::Case(arms, otherwise) => {
                let mut out = String::from("CASE");
                for (cond, value) in arms {
                    out.push_str(&format!(" WHEN {} THEN {}", cond.sql(), value.sql()));
                }
                if let Some(e) = otherwise {
                    out.push_str(&format!(" ELSE {}", e.sql()));
                }
                out.push_str(" END");
                out
            }
            Ir::Cast(e, ty) => format!("CAST({} AS {ty})", e.sql()),
        }
    }

    fn ty(&self) -> Option<String> {
        let numeric = |t: &str| matches!(t, "INT64" | "FLOAT64" | "NUMERIC" | "BIGNUMERIC");
        match self {
            Ir::Col { ty, .. } => ty.clone(),
            Ir::Lit(_, ty) => ty.clone(),
            Ir::Null => None,
            Ir::Neg(e) => e.ty().filter(|t| numeric(t)),
            Ir::Not(_) | Ir::IsNull(..) => Some("BOOL".into()),
            Ir::Bin(op, a, b) => match op.as_str() {
                "AND" | "OR" | "=" | "!=" | ">" | "<" | ">=" | "<=" => Some("BOOL".into()),
                _ => {
                    let (a, b) = (a.ty()?, b.ty()?);
                    arithmetic_type(op, &a, &b)
                }
            },
            Ir::Agg { func, arg, .. } => match func {
                AggFn::Count => Some("INT64".into()),
                AggFn::Min | AggFn::Max => arg.as_ref()?.ty(),
                AggFn::Sum => match arg.as_ref()?.ty()?.as_str() {
                    "INT64" => Some("INT64".into()),
                    "FLOAT64" => Some("FLOAT64".into()),
                    "NUMERIC" => Some("NUMERIC".into()),
                    "BIGNUMERIC" => Some("BIGNUMERIC".into()),
                    _ => None,
                },
                AggFn::Avg => match arg.as_ref()?.ty()?.as_str() {
                    "INT64" | "FLOAT64" => Some("FLOAT64".into()),
                    "NUMERIC" => Some("NUMERIC".into()),
                    "BIGNUMERIC" => Some("BIGNUMERIC".into()),
                    _ => None,
                },
            },
            Ir::Func(name, args) => match name.as_str() {
                "CONCAT" | "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" | "SUBSTR" => {
                    let all_strings = args.iter().all(|a| a.ty().as_deref() == Some("STRING"));
                    all_strings.then(|| "STRING".into())
                }
                "LENGTH" => Some("INT64".into()),
                "STARTS_WITH" | "ENDS_WITH" => Some("BOOL".into()),
                "COALESCE" | "IFNULL" | "GREATEST" | "LEAST" | "NULLIF" => {
                    let types: Vec<Option<String>> = args
                        .iter()
                        .filter(|a| **a != Ir::Null)
                        .map(Ir::ty)
                        .collect();
                    let first = types.first().cloned().flatten()?;
                    types
                        .iter()
                        .all(|t| t.as_deref() == Some(first.as_str()))
                        .then_some(first)
                }
                "ABS" => args.first()?.ty().filter(|t| numeric(t)),
                _ => None,
            },
            Ir::Case(arms, otherwise) => {
                let mut types = arms
                    .iter()
                    .map(|(_, v)| v)
                    .chain(otherwise.as_deref())
                    .filter(|v| **v != Ir::Null)
                    .map(Ir::ty);
                let first = types.next()??;
                types
                    .all(|t| t.as_deref() == Some(first.as_str()))
                    .then_some(first)
            }
            Ir::Cast(_, ty) => Some(ty.clone()),
        }
    }

    fn additivity(&self) -> Additivity {
        let constant = |e: &Ir| {
            !e.has_agg() && {
                let mut a = BTreeSet::new();
                e.aliases(&mut a);
                a.is_empty()
            }
        };
        match self {
            Ir::Agg { func, distinct, .. } => match (func, distinct) {
                (AggFn::Sum, _) | (AggFn::Count, false) => Additivity::Additive,
                (AggFn::Count, true) | (AggFn::Avg, _) => Additivity::NonAdditive,
                (AggFn::Min | AggFn::Max, _) => Additivity::Reaggregable,
            },
            Ir::Cast(e, _) => e.additivity(),
            Ir::Neg(e) => match e.additivity() {
                Additivity::Additive => Additivity::Additive,
                Additivity::Unknown => Additivity::Unknown,
                _ => Additivity::NonAdditive,
            },
            Ir::Bin(op, a, b) => {
                let (x, y) = (a.additivity(), b.additivity());
                match op.as_str() {
                    "+" | "-" if a.has_agg() && b.has_agg() => match (x, y) {
                        (Additivity::Additive, Additivity::Additive) => Additivity::Additive,
                        (Additivity::Unknown, _) | (_, Additivity::Unknown) => Additivity::Unknown,
                        _ => Additivity::NonAdditive,
                    },
                    "*" if constant(a) && b.has_agg() => scale(y),
                    "*" | "/" if constant(b) && a.has_agg() => scale(x),
                    "/" if a.has_agg() && b.has_agg() => Additivity::NonAdditive,
                    "*" if a.has_agg() && b.has_agg() => Additivity::NonAdditive,
                    _ => Additivity::Unknown,
                }
            }
            Ir::Func(name, args) if name == "COALESCE" || name == "IFNULL" => {
                // COALESCE(SUM(x), 0) sums like SUM(x); COALESCE(MAX(x), 0) is no longer the
                // max of maxes (a 0 from an empty part outranks negative values)
                match args.as_slice() {
                    [a, Ir::Lit(zero, _)] if zero == "0" && a.has_agg() => match a.additivity() {
                        Additivity::Reaggregable => Additivity::Unknown,
                        other => other,
                    },
                    _ => Additivity::Unknown,
                }
            }
            _ => Additivity::Unknown,
        }
    }

    /// AND `cond` into every aggregate's filter.
    fn filter_aggregates(&mut self, cond: &Ir) {
        match self {
            Ir::Agg { filter, .. } => {
                *filter = Some(Box::new(match filter.take() {
                    Some(f) => Ir::Bin("AND".into(), f, Box::new(cond.clone())),
                    None => cond.clone(),
                }));
            }
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => {}
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => {
                e.filter_aggregates(cond)
            }
            Ir::Bin(_, a, b) => {
                a.filter_aggregates(cond);
                b.filter_aggregates(cond);
            }
            Ir::Func(_, args) => args.iter_mut().for_each(|a| a.filter_aggregates(cond)),
            Ir::Case(arms, e) => {
                for (a, b) in arms {
                    a.filter_aggregates(cond);
                    b.filter_aggregates(cond);
                }
                if let Some(e) = e {
                    e.filter_aggregates(cond);
                }
            }
        }
    }
}

fn scale(a: Additivity) -> Additivity {
    match a {
        Additivity::Additive => Additivity::Additive,
        Additivity::NonAdditive => Additivity::NonAdditive,
        _ => Additivity::Unknown,
    }
}

fn arithmetic_type(op: &str, a: &str, b: &str) -> Option<String> {
    let rank = |t: &str| match t {
        "INT64" => Some(0),
        "NUMERIC" => Some(1),
        "BIGNUMERIC" => Some(2),
        "FLOAT64" => Some(3),
        _ => None,
    };
    let (ra, rb) = (rank(a)?, rank(b)?);
    let wider = if ra >= rb { a } else { b };
    match op {
        "/" if wider == "INT64" => Some("FLOAT64".into()),
        "%" if wider != "INT64" => None,
        _ => Some(wider.to_string()),
    }
}

/// BigQuery's name for a type as a schema writes it.
fn normalize_type(t: &str) -> String {
    let upper = t.trim().to_ascii_uppercase();
    if upper.starts_with("STRUCT") || upper.starts_with("ARRAY") {
        return upper;
    }
    let base = upper.split('(').next().unwrap_or(&upper).trim().to_string();
    match base.as_str() {
        "INT" | "INTEGER" | "SMALLINT" | "BIGINT" | "TINYINT" | "BYTEINT" => "INT64".into(),
        "FLOAT" | "DOUBLE" => "FLOAT64".into(),
        "BOOLEAN" => "BOOL".into(),
        "DECIMAL" => "NUMERIC".into(),
        "BIGDECIMAL" => "BIGNUMERIC".into(),
        "RECORD" => "STRUCT".into(),
        _ => base,
    }
}

// ================================================================================ compiling a run

#[derive(Clone)]
struct Scope {
    src: Rc<Src>,
    alias: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinState {
    InProgress,
    Done,
}

struct JoinUse {
    alias: String,
    table: String,
    on: String,
}

/// Column types of tables, from the schema snapshot or the project's declared sources.
struct Catalog<'a> {
    schema: Option<&'a SchemaFile>,
    pipeline: Option<&'a Pipeline>,
}

impl Catalog<'_> {
    fn fields(&self, table: &str) -> Option<Vec<SchemaField>> {
        if let Some(fields) = self.schema.and_then(|s| s.fields(table)) {
            return Some(fields.to_vec());
        }
        let p = self.pipeline?;
        let key = p
            .resolve(table)
            .unwrap_or_else(|| table.to_ascii_lowercase());
        let columns = p.source_schema.get(&key)?;
        Some(
            columns
                .iter()
                .map(|(c, t)| SchemaField {
                    name: c.clone(),
                    field_type: Some(t.clone()),
                    mode: None,
                    fields: Vec::new(),
                })
                .collect(),
        )
    }
}

struct Compiler<'m> {
    model: &'m Model,
    catalog: &'m Catalog<'m>,
    base: Scope,
    joins: Vec<JoinUse>,
    state: BTreeMap<String, JoinState>,
    scopes: BTreeMap<String, Scope>,
    many: bool,
    /// The fields being expanded, innermost last.
    expanding: Vec<(String, String)>,
    assumptions: BTreeSet<String>,
    /// Join tables and the keys Malloy assumes unique in them.
    keys: BTreeMap<String, Vec<String>>,
    tables: BTreeSet<String>,
}

impl<'m> Compiler<'m> {
    fn new(model: &'m Model, catalog: &'m Catalog<'m>, src: Rc<Src>) -> Self {
        let mut base_alias = "base".to_string();
        while src.joins.contains_key(&base_alias) {
            base_alias.push('_');
        }
        let mut tables = BTreeSet::new();
        if let Some(t) = &src.table {
            tables.insert(t.clone());
        }
        Compiler {
            model,
            catalog,
            base: Scope {
                src,
                alias: base_alias,
            },
            joins: Vec::new(),
            state: BTreeMap::new(),
            scopes: BTreeMap::new(),
            many: false,
            expanding: Vec::new(),
            assumptions: BTreeSet::new(),
            keys: BTreeMap::new(),
            tables,
        }
    }

    fn column(&self, scope: &Scope, path: &[String]) -> PResult<Ir> {
        let table = scope.src.table.clone();
        let fields = table.as_deref().and_then(|t| self.catalog.fields(t));
        let ty = match &fields {
            None => None,
            Some(fields) => {
                let refs: Vec<&str> = path.iter().map(String::as_str).collect();
                // A repeated record anywhere on the path needs nesting too, not only at its end.
                let repeated_prefix = (1..refs.len()).any(|n| {
                    kumosql_pipeline::schema_file::walk(fields, &refs[..n])
                        .is_ok_and(|f| f.is_repeated())
                });
                match kumosql_pipeline::schema_file::walk(fields, &refs) {
                    Ok(f) if f.is_repeated() || repeated_prefix => {
                        return Err(format!(
                        "`{}` is a repeated field; reading it needs nesting, which is not compiled",
                        path.join(".")
                    ))
                    }
                    Ok(f) => f.field_type.as_deref().map(normalize_type),
                    Err(_) => {
                        return Err(format!(
                            "`{}` is neither a field of source {} nor a column of its table",
                            path.join("."),
                            scope.src.name
                        ))
                    }
                }
            }
        };
        Ok(Ir::Col {
            alias: scope.alias.clone(),
            path: path.to_vec(),
            ty,
        })
    }

    fn is_record(&self, scope: &Scope, name: &str) -> bool {
        scope
            .src
            .table
            .as_deref()
            .and_then(|t| self.catalog.fields(t))
            .is_some_and(|f| {
                f.iter()
                    .any(|x| x.name.eq_ignore_ascii_case(name) && x.is_record() && !x.is_repeated())
            })
    }

    fn path(&mut self, scope: &Scope, path: &[String], depth: usize) -> PResult<Ir> {
        if depth > MAX_DEPTH {
            return Err("field references nest too deeply (or form a cycle)".into());
        }
        let first = &path[0];
        if path.len() == 1 {
            let key = (scope.alias.clone(), first.to_ascii_lowercase());
            if let Some((_, text)) = scope.src.fields.get(&key.1) {
                // A definition reading its own name reads the column; a longer cycle is an error.
                if self.expanding.last() != Some(&key) {
                    if self.expanding.contains(&key) {
                        return Err(format!("the definition of `{first}` refers to itself"));
                    }
                    let tokens = lex(text)
                        .map_err(|_| format!("the definition of `{first}` could not be read"))?;
                    let parsed = Parser::whole(&tokens)
                        .map_err(|e| format!("in the definition of `{first}`: {e}"))?;
                    self.expanding.push(key);
                    let out = self.expr(scope, &parsed, depth + 1);
                    self.expanding.pop();
                    return out;
                }
            }
            return self.column(scope, path);
        }
        if let Some(join) = scope.src.joins.get(first).cloned() {
            let child = self.join(scope, &join, depth)?;
            return self.path(&child, &path[1..], depth + 1);
        }
        if self.is_record(scope, first) {
            return self.column(scope, path);
        }
        Err(format!(
            "`{}`: `{first}` is not a join of source {}",
            path.join("."),
            scope.src.name
        ))
    }

    fn join(&mut self, parent: &Scope, join: &JoinDef, depth: usize) -> PResult<Scope> {
        let alias = if parent.alias == self.base.alias {
            join.alias.clone()
        } else {
            format!("{}__{}", parent.alias, join.alias)
        };
        if self.state.contains_key(&alias) {
            return self
                .scopes
                .get(&alias)
                .cloned()
                .ok_or_else(|| "a join refers to itself".into());
        }
        match join.kind.as_str() {
            "many" => self.many = true,
            "cross" => return Err(format!("`join_cross: {}` is not compiled", join.alias)),
            _ => {}
        }
        if let Some(reason) = &join.unread {
            return Err(format!("join `{}`: {reason}", join.alias));
        }
        let src: Rc<Src> = match (&join.source, &join.table) {
            (_, Some(table)) => Rc::new(Src {
                name: join.alias.clone(),
                table: Some(table.clone()),
                ..Src::default()
            }),
            (Some(name), None) => self.model.sources.get(name).cloned().ok_or_else(|| {
                format!(
                    "join `{}` reads source {name}, which was not read",
                    join.alias
                )
            })?,
            (None, None) => {
                return Err(format!("join `{}` reads nothing that was read", join.alias))
            }
        };
        let Some(table) = src.table.clone() else {
            return Err(format!("the table of join `{}` is unknown", join.alias));
        };
        if let Some(u) = src.unknown.first() {
            return Err(format!(
                "join `{}` reads source {}: {u}",
                join.alias, src.name
            ));
        }
        if !src.filters.is_empty() {
            return Err(format!(
                "join `{}` reads a source with `where:` filters; where Malloy applies them is not modelled",
                join.alias
            ));
        }
        let scope = Scope {
            src: src.clone(),
            alias: alias.clone(),
        };
        self.state.insert(alias.clone(), JoinState::InProgress);
        self.scopes.insert(alias.clone(), scope.clone());
        let on = match &join.cond {
            JoinCond::With(tokens) => {
                let fk =
                    Parser::whole(tokens).map_err(|e| format!("join `{}`: {e}", join.alias))?;
                let fk = self.expr(parent, &fk, depth + 1)?;
                let Some(pk) = src.primary_key.clone() else {
                    return Err(format!(
                        "join `{}` uses `with`, but the joined source states no primary_key",
                        join.alias
                    ));
                };
                let pk_ir = self.path(&scope, std::slice::from_ref(&pk), depth + 1)?;
                self.keys.entry(table.clone()).or_default().push(pk.clone());
                Ir::Bin("=".into(), Box::new(fk), Box::new(pk_ir))
            }
            JoinCond::On(tokens) => {
                let cond =
                    Parser::whole(tokens).map_err(|e| format!("join `{}`: {e}", join.alias))?;
                self.expr(parent, &cond, depth + 1)?
            }
            JoinCond::None => {
                return Err(format!(
                    "join `{}` has no `with` or `on` condition",
                    join.alias
                ))
            }
        };
        if on.has_agg() {
            return Err(format!(
                "join `{}` has an aggregate in its condition",
                join.alias
            ));
        }
        if join.kind == "one" {
            self.assumptions.insert(format!(
                "join_one `{}` matches at most one row of {table} per row, as Malloy assumes",
                join.alias
            ));
        }
        self.tables.insert(table.clone());
        self.joins.push(JoinUse {
            alias: alias.clone(),
            table,
            on: on.sql(),
        });
        self.state.insert(alias, JoinState::Done);
        Ok(scope)
    }

    fn expr(&mut self, scope: &Scope, e: &MExpr, depth: usize) -> PResult<Ir> {
        if depth > MAX_DEPTH {
            return Err("field references nest too deeply (or form a cycle)".into());
        }
        Ok(match e {
            MExpr::Path(p) => self.path(scope, p, depth)?,
            MExpr::Num(n) => {
                let ty = if n.contains(['.', 'e', 'E']) {
                    "FLOAT64"
                } else {
                    "INT64"
                };
                Ir::Lit(n.clone(), Some(ty.into()))
            }
            MExpr::Str(s) => Ir::Lit(sql_string(s), Some("STRING".into())),
            MExpr::Bool(b) => Ir::Lit(
                if *b { "TRUE" } else { "FALSE" }.into(),
                Some("BOOL".into()),
            ),
            MExpr::Null => Ir::Null,
            MExpr::Neg(x) => Ir::Neg(Box::new(self.expr(scope, x, depth + 1)?)),
            MExpr::Not(x) => Ir::Not(Box::new(self.expr(scope, x, depth + 1)?)),
            MExpr::Bin(op, a, b) => {
                if (op == "=" || op == "!=")
                    && (matches!(**a, MExpr::Null) || matches!(**b, MExpr::Null))
                {
                    return Err("a comparison with `null` (write `is null`) is not compiled".into());
                }
                let l = self.expr(scope, a, depth + 1)?;
                let r = self.expr(scope, b, depth + 1)?;
                if op == "/" {
                    self.assumptions.insert(
                        "division is compiled as BigQuery `/`, which fails on a zero divisor"
                            .into(),
                    );
                }
                Ir::Bin(op.clone(), Box::new(l), Box::new(r))
            }
            MExpr::IsNull(x, negated) => {
                Ir::IsNull(Box::new(self.expr(scope, x, depth + 1)?), *negated)
            }
            MExpr::Agg {
                func,
                arg,
                distinct,
                receiver,
            } => {
                let base = scope.alias == self.base.alias;
                let mut distinct = *distinct;
                // `source.count()` is `count()`; `join.count()` counts the join's rows;
                // `field.count()` counts the field's distinct values.
                let own_source = receiver.len() == 1 && receiver[0] == scope.src.name;
                let arg_ir = match (arg, receiver.is_empty() || own_source) {
                    (Some(a), _) => Some(self.expr(scope, a, depth + 1)?),
                    (None, false) => {
                        if *func == AggFn::Count {
                            if receiver.len() == 1 && scope.src.joins.contains_key(&receiver[0]) {
                                return Err(format!(
                                    "`{}.count()` counts rows of a join, which is not compiled",
                                    receiver[0]
                                ));
                            }
                            distinct = true;
                        }
                        Some(self.path(scope, receiver, depth + 1)?)
                    }
                    (None, true) => None,
                };
                let receiver = if own_source { &[][..] } else { &receiver[..] };
                if let Some(a) = &arg_ir {
                    if a.has_agg() {
                        return Err("an aggregate inside an aggregate".into());
                    }
                }
                let receiver_is_join =
                    !receiver.is_empty() && scope.src.joins.contains_key(&receiver[0]);
                let local = match &arg_ir {
                    Some(a) => {
                        let mut aliases = BTreeSet::new();
                        a.aliases(&mut aliases);
                        aliases.iter().all(|x| *x == self.base.alias)
                    }
                    None => true,
                };
                let asymmetric =
                    matches!(func, AggFn::Sum | AggFn::Avg) || (*func == AggFn::Count && !distinct);
                if asymmetric && (!base || !local || receiver_is_join) {
                    return Err(format!(
                        "`{}` across a join: Malloy computes it at the joined source's grain, which is not compiled",
                        func.sql().to_ascii_lowercase()
                    ));
                }
                Ir::Agg {
                    func: *func,
                    distinct,
                    arg: arg_ir.map(Box::new),
                    filter: None,
                }
            }
            MExpr::Filtered(inner, conditions) => {
                let mut ir = self.expr(scope, inner, depth + 1)?;
                if !ir.has_agg() {
                    return Err("a filter on an expression that is not an aggregate".into());
                }
                for c in conditions {
                    let cond = self.expr(scope, c, depth + 1)?;
                    if cond.has_agg() {
                        return Err("an aggregate inside an aggregate's filter".into());
                    }
                    ir.filter_aggregates(&cond);
                }
                ir
            }
            MExpr::Call(name, args) => {
                let mut out = Vec::new();
                for a in args {
                    out.push(self.expr(scope, a, depth + 1)?);
                }
                Ir::Func(name.clone(), out)
            }
            MExpr::Pick(arms, otherwise) => {
                let mut out = Vec::new();
                for (value, cond) in arms {
                    let c = self.expr(scope, cond, depth + 1)?;
                    let v = self.expr(scope, value, depth + 1)?;
                    out.push((c, v));
                }
                let e = match otherwise {
                    Some(e) => Some(Box::new(self.expr(scope, e, depth + 1)?)),
                    None => None,
                };
                Ir::Case(out, e)
            }
            MExpr::Cast(x, ty) => Ir::Cast(Box::new(self.expr(scope, x, depth + 1)?), ty.clone()),
        })
    }
}

/// One compiled output.
struct Output {
    name: String,
    kind: ColumnKind,
    ir: Option<Ir>,
}

/// A compiled run, ready to render.
struct CompiledRun {
    table: String,
    base_alias: String,
    outputs: Vec<(String, ColumnKind, Ir)>,
    joins: Vec<JoinUse>,
    filters: Vec<Ir>,
    having: Vec<Ir>,
    order_by: Vec<(String, bool)>,
    limit: Option<String>,
}

impl CompiledRun {
    /// The run's SQL; with `layout`, every column of the layout in its order (a NULL of the
    /// given type for one the run lacks); without, its own columns.
    fn sql(&self, layout: Option<&[(String, Option<String>)]>, ordered: bool) -> String {
        let mut items: Vec<String> = Vec::new();
        match layout {
            Some(columns) => {
                for (name, ty) in columns {
                    match self
                        .outputs
                        .iter()
                        .find(|(n, _, _)| n.eq_ignore_ascii_case(name))
                    {
                        Some((_, _, ir)) => items.push(format!("{} AS {}", ir.sql(), quote(name))),
                        None => items.push(match ty {
                            Some(t) => format!("CAST(NULL AS {t}) AS {}", quote(name)),
                            None => format!("NULL AS {}", quote(name)),
                        }),
                    }
                }
            }
            None => {
                for (name, _, ir) in &self.outputs {
                    items.push(format!("{} AS {}", ir.sql(), quote(name)));
                }
            }
        }
        let mut sql = format!(
            "SELECT\n  {}\nFROM {} AS {}",
            items.join(",\n  "),
            quote_table(&self.table),
            quote(&self.base_alias)
        );
        for j in &self.joins {
            sql.push_str(&format!(
                "\nLEFT JOIN {} AS {} ON {}",
                quote_table(&j.table),
                quote(&j.alias),
                j.on
            ));
        }
        if !self.filters.is_empty() {
            sql.push_str(&format!("\nWHERE {}", and_all(&self.filters)));
        }
        let groups: Vec<String> = self
            .outputs
            .iter()
            .filter(|(_, k, _)| *k == ColumnKind::Dimension)
            .map(|(_, _, ir)| ir.sql())
            .collect();
        if !groups.is_empty() {
            sql.push_str(&format!("\nGROUP BY {}", groups.join(", ")));
        }
        if !self.having.is_empty() {
            sql.push_str(&format!("\nHAVING {}", and_all(&self.having)));
        }
        if ordered || self.limit.is_some() {
            if !self.order_by.is_empty() {
                let items: Vec<String> = self
                    .order_by
                    .iter()
                    .map(|(n, desc)| format!("{}{}", quote(n), if *desc { " DESC" } else { "" }))
                    .collect();
                sql.push_str(&format!("\nORDER BY {}", items.join(", ")));
            }
            if let Some(l) = &self.limit {
                sql.push_str(&format!("\nLIMIT {l}"));
            }
        }
        sql
    }
}

fn and_all(items: &[Ir]) -> String {
    if items.len() == 1 {
        return items[0].sql();
    }
    items
        .iter()
        .map(|i| {
            if i.is_simple() {
                i.sql()
            } else {
                format!("({})", i.sql())
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

const UNSUPPORTED_PROPERTIES: [&str; 13] = [
    "nest",
    "calculate",
    "select",
    "project",
    "index",
    "sample",
    "timezone",
    "extend",
    "declare",
    "partition_by",
    "drill",
    "join_one",
    "join_many",
];

struct RunOutcome {
    report: RunReport,
    compiled: Option<CompiledRun>,
    assumptions: BTreeSet<String>,
    keys: BTreeMap<String, Vec<String>>,
    tables: BTreeSet<String>,
}

/// The source name and query body of a run: `src -> { ... }`, `src -> view`, `named_query`.
fn run_target(
    model: &Model,
    tokens: &[Tok],
    hops: usize,
) -> Result<(String, Vec<Tok>), (Option<String>, String)> {
    if tokens.is_empty() {
        return Err((None, "an empty run".into()));
    }
    if tokens.len() == 1 && tokens[0].word() {
        let name = &tokens[0].text;
        if let Some(q) = model.queries.get(name) {
            if hops > 4 {
                return Err((None, "named queries refer to each other too deeply".into()));
            }
            return run_target(model, q, hops + 1);
        }
        return Err((
            None,
            format!("`{name}` is not a named query that was read (a source alone is not a query)"),
        ));
    }
    if !tokens[0].word() {
        return Err((
            None,
            "a run whose source this reader does not recognise".into(),
        ));
    }
    let source = tokens[0].text.clone();
    if !tokens.get(1).is_some_and(|t| t.is("->")) {
        return Err((
            Some(source),
            "a run over an extended or inline source is not compiled".into(),
        ));
    }
    let depth = depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let arrows = (0..tokens.len())
        .filter(|&i| depth[i] == 0 && tokens[i].is("->"))
        .count();
    if arrows > 1 {
        return Err((
            Some(source),
            "a multi-stage pipeline (`->` more than once) is not compiled".into(),
        ));
    }
    let rest = &tokens[2..];
    if rest
        .iter()
        .enumerate()
        .any(|(i, t)| depth[i + 2] == 0 && t.is("+"))
    {
        return Err((
            Some(source),
            "a refined view (`view + { ... }`) is not compiled".into(),
        ));
    }
    if rest.len() == 1 && rest[0].word() {
        let Some(src) = model.sources.get(&source) else {
            return Err((
                Some(source.clone()),
                format!("source {source} was not read"),
            ));
        };
        let Some(view) = src.views.get(&rest[0].text) else {
            return Err((
                Some(source.clone()),
                format!("`{}` is not a view of source {source}", rest[0].text),
            ));
        };
        return match view.as_slice() {
            [open, inner @ .., close]
                if open.is("{") && close.is("}") && closing(view, 0) == Some(view.len() - 1) =>
            {
                Ok((source, inner.to_vec()))
            }
            _ => Err((
                Some(source),
                format!("view `{}` is not a single `{{ ... }}` stage", rest[0].text),
            )),
        };
    }
    if rest.first().is_some_and(|t| t.is("{")) && closing(rest, 0) == Some(rest.len() - 1) {
        return Ok((source, rest[1..rest.len() - 1].to_vec()));
    }
    Err((
        Some(source),
        "a run in a form this compiler does not read".into(),
    ))
}

fn compile_run(
    model: &Model,
    catalog: &Catalog<'_>,
    index: usize,
    line: usize,
    tokens: &[Tok],
) -> RunOutcome {
    let mut report = RunReport {
        index,
        source: None,
        line,
        status: RunStatus::Unknown,
        reason: None,
        compiled_sql: None,
        output_columns: Vec::new(),
        outputs_complete: false,
        group_by: Vec::new(),
    };
    let fail = |mut report: RunReport, reason: String| RunOutcome {
        report: {
            report.reason = Some(reason);
            report
        },
        compiled: None,
        assumptions: BTreeSet::new(),
        keys: BTreeMap::new(),
        tables: BTreeSet::new(),
    };
    let (source, body) = match run_target(model, tokens, 0) {
        Ok(found) => found,
        Err((source, reason)) => {
            report.source = source;
            return fail(report, reason);
        }
    };
    report.source = Some(source.clone());
    let Some(src) = model.sources.get(&source).cloned() else {
        return fail(report, format!("source {source} was not read"));
    };
    let mut problems: Vec<String> = Vec::new();
    if src.table.is_none() {
        problems.push(format!("the table of source {source} is unknown"));
    }
    for u in &src.unknown {
        problems.push(format!("source {source}: {u}"));
    }
    let mut compiler = Compiler::new(model, catalog, src.clone());
    let base = compiler.base.clone();
    let mut outputs: Vec<Output> = Vec::new();
    let mut filters: Vec<Ir> = Vec::new();
    let mut having: Vec<Ir> = Vec::new();
    let mut order_by: Vec<(String, bool)> = Vec::new();
    let mut limit: Option<String> = None;
    let mut complete = true;
    for text in &src.filters {
        match lex(text)
            .map_err(|_| "a source filter could not be read".to_string())
            .and_then(|t| {
                let mut all = Vec::new();
                for item in split_items(&t) {
                    all.push(Parser::whole(&item)?);
                }
                Ok(all)
            }) {
            Ok(items) => {
                for item in items {
                    match compiler.expr(&base, &item, 0) {
                        Ok(ir) if ir.has_agg() => {
                            problems.push(format!("source {source} filters on an aggregate"))
                        }
                        Ok(ir) => filters.push(ir),
                        Err(e) => problems.push(format!("a filter of source {source}: {e}")),
                    }
                }
            }
            Err(e) => problems.push(format!("a filter of source {source}: {e}")),
        }
    }
    for (keyword, items_tokens) in split_properties(&body) {
        match keyword.as_str() {
            "group_by" | "aggregate" => {
                let kind = if keyword == "group_by" {
                    ColumnKind::Dimension
                } else {
                    ColumnKind::Measure
                };
                for item in split_items(&items_tokens) {
                    let (name, rest) = named(&item);
                    let parsed = Parser::whole(rest);
                    let name = match (name, &parsed) {
                        (Some(n), _) => n,
                        (None, Ok(MExpr::Path(p))) => p.last().cloned().unwrap_or_default(),
                        (None, Err(e)) => {
                            complete = false;
                            problems.push(format!("an entry of `{keyword}:`: {e}"));
                            continue;
                        }
                        (None, Ok(_)) => {
                            complete = false;
                            problems.push(format!(
                                "an unnamed expression in `{keyword}:` (Malloy needs `name is ...`)"
                            ));
                            continue;
                        }
                    };
                    let ir = match parsed.and_then(|p| compiler.expr(&base, &p, 0)) {
                        Ok(ir) => {
                            if kind == ColumnKind::Dimension && ir.has_agg() {
                                problems.push(format!("`{name}` in group_by: is a measure"));
                                None
                            } else if kind == ColumnKind::Measure && !ir.has_agg() {
                                problems
                                    .push(format!("`{name}` in aggregate: is not an aggregate"));
                                None
                            } else {
                                Some(ir)
                            }
                        }
                        Err(e) => {
                            problems.push(format!("`{name}`: {e}"));
                            None
                        }
                    };
                    outputs.push(Output { name, kind, ir });
                }
            }
            "where" | "having" => {
                for item in split_items(&items_tokens) {
                    match Parser::whole(&item).and_then(|p| compiler.expr(&base, &p, 0)) {
                        Ok(ir) if keyword == "where" && ir.has_agg() => problems.push(
                            "an aggregate in where: (Malloy filters aggregates with having:)"
                                .into(),
                        ),
                        Ok(ir) if keyword == "having" && !ir.has_agg() => problems.push(
                            "a having: condition without an aggregate is not compiled".into(),
                        ),
                        Ok(ir) if keyword == "where" => filters.push(ir),
                        Ok(ir) => having.push(ir),
                        Err(e) => problems.push(format!("{keyword}: {e}")),
                    }
                }
            }
            "limit" | "top" => match items_tokens.as_slice() {
                [n] if n.kind == K::Num && !n.text.contains(['.', 'e', 'E']) => {
                    limit = Some(n.text.clone())
                }
                _ => problems.push(format!("`{keyword}:` is not a whole number")),
            },
            "order_by" => {
                for item in split_items(&items_tokens) {
                    let (field, desc) = match item.as_slice() {
                        [f] => (f, false),
                        [f, d] if d.word_is("desc") => (f, true),
                        [f, a] if a.word_is("asc") => (f, false),
                        _ => {
                            problems.push("an order_by: entry this compiler does not read".into());
                            continue;
                        }
                    };
                    if field.kind == K::Num {
                        match field
                            .text
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| outputs.get(n.wrapping_sub(1)))
                        {
                            Some(o) => order_by.push((o.name.clone(), desc)),
                            None => problems
                                .push("order_by: names a column number that does not exist".into()),
                        }
                    } else if field.word() {
                        order_by.push((field.text.clone(), desc));
                    } else {
                        problems.push("an order_by: entry this compiler does not read".into());
                    }
                }
            }
            "" => {
                complete = false;
                problems.push("part of the query is not a `property:` this compiler reads".into());
            }
            other => {
                complete = false;
                problems.push(if UNSUPPORTED_PROPERTIES.contains(&other) {
                    format!("`{other}:` is not compiled")
                } else {
                    format!("`{other}:` is not a query property this compiler reads")
                });
            }
        }
    }
    for (name, _) in &order_by {
        if !outputs.iter().any(|o| o.name.eq_ignore_ascii_case(name)) {
            problems.push(format!("order_by: `{name}` is not an output of the run"));
        }
    }
    if limit.is_some() && order_by.is_empty() {
        problems.push("limit without order_by: Malloy's default ordering is not modelled".into());
    }
    if compiler.many {
        problems.push("a join_many: Malloy's fan-out-safe aggregates are not compiled".into());
    }
    if outputs.is_empty() && complete {
        problems.push("the run has no group_by: or aggregate: outputs".into());
    }
    let mut names = BTreeSet::new();
    for o in &outputs {
        if !names.insert(o.name.to_ascii_lowercase()) {
            problems.push(format!("two outputs are named `{}`", o.name));
        }
    }
    report.outputs_complete = complete;
    report.group_by = outputs
        .iter()
        .filter(|o| o.kind == ColumnKind::Dimension)
        .map(|o| o.name.clone())
        .collect();
    report.output_columns = outputs
        .iter()
        .map(|o| OutputColumn {
            name: o.name.clone(),
            column_type: o.ir.as_ref().and_then(Ir::ty),
            kind: o.kind,
            additivity: match o.kind {
                ColumnKind::Dimension => None,
                ColumnKind::Measure => Some(
                    o.ir.as_ref()
                        .map(Ir::additivity)
                        .unwrap_or(Additivity::Unknown),
                ),
            },
        })
        .collect();
    let assumptions = std::mem::take(&mut compiler.assumptions);
    let keys = std::mem::take(&mut compiler.keys);
    let tables = std::mem::take(&mut compiler.tables);
    if !problems.is_empty() {
        let mut seen = BTreeSet::new();
        problems.retain(|p| seen.insert(p.clone()));
        report.reason = Some(problems.join("; "));
        return RunOutcome {
            report,
            compiled: None,
            assumptions,
            keys,
            tables,
        };
    }
    let compiled = CompiledRun {
        table: src.table.clone().unwrap_or_default(),
        base_alias: base.alias.clone(),
        outputs: outputs
            .into_iter()
            .filter_map(|o| o.ir.map(|ir| (o.name, o.kind, ir)))
            .collect(),
        joins: std::mem::take(&mut compiler.joins),
        filters,
        having,
        order_by,
        limit,
    };
    report.compiled_sql = Some(compiled.sql(None, true));
    report.status = RunStatus::Compiled;
    RunOutcome {
        report,
        compiled: Some(compiled),
        assumptions,
        keys,
        tables,
    }
}

// ================================================================================ the report

fn lower_set<'a>(names: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    names.into_iter().map(|n| n.to_ascii_lowercase()).collect()
}

/// Check whether the file's runs can serve the target. Never fails: what cannot be read is
/// reported.
pub fn check_serving(input: &ServingInput<'_>) -> ServingReport {
    let model = build_model(input);
    let synthesized: Option<Pipeline>;
    let inline_sql_owned: Option<String> = input
        .target_sql
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let trimmed = s.trim_end_matches(';').trim();
            kumosql_sql::scripts::analyse_script(s)
                .final_query_with_temps()
                .map(|q| kumosql_sql::to_sql(&kumosql_sql::Statement::Query(Box::new(q))))
                .unwrap_or_else(|| trimmed.to_string())
        });
    let inline_sql = inline_sql_owned.as_deref();
    let effective_pipeline: Option<&Pipeline> = match (input.pipeline, inline_sql) {
        (Some(p), Some(sql))
            if p.resolve(&input.target)
                .filter(|k| p.models.contains_key(k))
                .is_none() =>
        {
            let mut ep = p.clone();
            let target = kumosql_pipeline::Target::from_key(&input.target);
            let key = target.key();
            ep.models.insert(
                key,
                kumosql_pipeline::Model::new(target, kumosql_pipeline::ModelKind::Sql, sql),
            );
            if let Some(s) = input.schema {
                for (table, cols) in s.to_source_schema() {
                    ep.source_schema
                        .entry(table.clone())
                        .or_default()
                        .extend(cols);
                    let src_target = kumosql_pipeline::Target::from_key(&table);
                    let src_key = src_target.key();
                    if !ep.models.contains_key(&src_key) {
                        ep.sources.entry(src_key).or_insert(src_target);
                    }
                }
            }
            ep.invalidate();
            synthesized = Some(ep);
            synthesized.as_ref()
        }
        (Some(p), _) => Some(p),
        (None, Some(sql)) => {
            let schema = input.schema.map(SchemaFile::to_source_schema);
            synthesized = Some(Pipeline::from_queries(
                [(input.target.as_str(), sql)],
                schema,
            ));
            synthesized.as_ref()
        }
        (None, None) => None,
    };
    let catalog = Catalog {
        schema: input.schema,
        pipeline: effective_pipeline,
    };
    let mut unknown = model.unknown.clone();
    let mut assumptions: BTreeSet<String> = BTreeSet::new();
    let mut keys: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut tables: BTreeSet<String> = BTreeSet::new();
    let mut runs = Vec::new();
    let mut compiled: Vec<Option<CompiledRun>> = Vec::new();
    for (i, (line, tokens)) in model.runs.iter().enumerate() {
        let outcome = compile_run(&model, &catalog, i, *line, tokens);
        assumptions.extend(outcome.assumptions);
        for (t, k) in outcome.keys {
            keys.entry(t).or_default().extend(k);
        }
        tables.extend(outcome.tables);
        runs.push(outcome.report);
        compiled.push(outcome.compiled);
    }
    if runs.is_empty() {
        unknown.push(UnknownItem {
            what: input.run_file.0.clone(),
            reason: "the file has no run: statements".into(),
        });
    }

    // ---- the target
    let mut target_model: Option<String> = None;
    let mut target_sql: Option<String> = None;
    let mut target_columns: Option<Vec<String>> = None;
    let mut target_complete = true;
    if let Some(p) = effective_pipeline {
        match p
            .resolve(&input.target)
            .filter(|k| p.models.contains_key(k))
        {
            Some(key) => {
                let model_def = &p.models[&key];
                target_sql = Some(model_def.sql.clone()).filter(|s| !s.trim().is_empty());
                let cols = p.output_columns(&key);
                if cols.iter().any(|c| c == "*") {
                    target_complete = false;
                    unknown.push(UnknownItem {
                        what: format!("target {}", input.target),
                        reason: "some output columns of the target model are not known".into(),
                    });
                }
                let cols: Vec<String> = cols.into_iter().filter(|c| c != "*").collect();
                if !cols.is_empty() {
                    target_columns = Some(cols);
                }
                target_model = Some(key);
            }
            None => unknown.push(UnknownItem {
                what: format!("target {}", input.target),
                reason: "no model of the pipeline has this name".into(),
            }),
        }
    }
    let target_fields: Option<Vec<SchemaField>> = input.schema.and_then(|s| {
        s.fields(&input.target)
            .or_else(|| target_model.as_deref().and_then(|k| s.fields(k)))
            .map(<[SchemaField]>::to_vec)
    });
    if target_columns.is_none() {
        if let Some(fields) = &target_fields {
            target_columns = Some(fields.iter().map(|f| f.name.clone()).collect());
            target_complete = true;
        }
    }
    if target_columns.is_none() {
        unknown.push(UnknownItem {
            what: format!("target {}", input.target),
            reason: "its columns are unknown (no pipeline model and no schema entry)".into(),
        });
    }
    let target_type = |name: &str| -> Option<String> {
        target_fields
            .as_ref()?
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))?
            .field_type
            .as_deref()
            .map(normalize_type)
    };

    // ---- columns
    let mut per_column: Vec<ColumnSummary> = Vec::new();
    for run in &runs {
        for col in &run.output_columns {
            match per_column
                .iter_mut()
                .find(|c| c.name.eq_ignore_ascii_case(&col.name))
            {
                Some(c) => c.runs.push(run.index),
                None => per_column.push(ColumnSummary {
                    name: col.name.clone(),
                    kind: col.kind,
                    column_type: None,
                    target_type: None,
                    additivity: None,
                    runs: vec![run.index],
                    in_target: None,
                }),
            }
        }
    }
    let target_lower: Option<BTreeSet<String>> = target_columns.as_ref().map(lower_set);
    let mut type_mismatches = Vec::new();
    for c in &mut per_column {
        let mine: Vec<(usize, &OutputColumn)> = runs
            .iter()
            .flat_map(|r| r.output_columns.iter().map(move |o| (r.index, o)))
            .filter(|(_, o)| o.name.eq_ignore_ascii_case(&c.name))
            .collect();
        if mine.iter().any(|(_, o)| o.kind != c.kind) {
            unknown.push(UnknownItem {
                what: format!("column {}", c.name),
                reason: "a dimension in some runs and a measure in others".into(),
            });
        }
        let types: BTreeSet<Option<String>> =
            mine.iter().map(|(_, o)| o.column_type.clone()).collect();
        c.column_type = match types.len() {
            1 => types.into_iter().next().flatten(),
            _ => None,
        };
        if c.kind == ColumnKind::Measure {
            let adds: BTreeSet<_> = mine
                .iter()
                .map(|(_, o)| o.additivity.unwrap_or(Additivity::Unknown))
                .map(|a| a as u8)
                .collect();
            c.additivity = Some(if adds.len() == 1 {
                mine[0].1.additivity.unwrap_or(Additivity::Unknown)
            } else {
                Additivity::Unknown
            });
        }
        c.target_type = target_type(&c.name);
        if target_complete {
            c.in_target = target_lower
                .as_ref()
                .map(|t| t.contains(&c.name.to_ascii_lowercase()));
        }
        if let Some(target_t) = &c.target_type {
            let mut by_type: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (i, o) in &mine {
                if let Some(t) = &o.column_type {
                    if t != target_t {
                        by_type.entry(t.clone()).or_default().push(*i);
                    }
                }
            }
            for (run_type, runs) in by_type {
                type_mismatches.push(TypeMismatch {
                    column: c.name.clone(),
                    run_type,
                    target_type: target_t.clone(),
                    runs,
                });
            }
        }
    }
    let runs_complete = !runs.is_empty() && runs.iter().all(|r| r.outputs_complete);
    let missing_in_target = match (&target_lower, target_complete) {
        (Some(t), true) => Some(
            per_column
                .iter()
                .filter(|c| !t.contains(&c.name.to_ascii_lowercase()))
                .map(|c| c.name.clone())
                .collect(),
        ),
        _ => None,
    };
    let produced: BTreeSet<String> = lower_set(per_column.iter().map(|c| &c.name));
    let missing_in_runs = match (&target_columns, runs_complete) {
        (Some(t), true) => Some(
            t.iter()
                .filter(|c| !produced.contains(&c.to_ascii_lowercase()))
                .cloned()
                .collect(),
        ),
        (Some(_), false) => {
            unknown.push(UnknownItem {
                what: "missing_in_runs".into(),
                reason: "part of a run was not read, so it may produce more columns".into(),
            });
            None
        }
        _ => None,
    };

    // ---- grain
    let mut union_keys: Vec<String> = Vec::new();
    for r in &runs {
        for k in &r.group_by {
            if !union_keys.iter().any(|u| u.eq_ignore_ascii_case(k)) {
                union_keys.push(k.clone());
            }
        }
    }
    let mut grain = GrainReport {
        runs: runs
            .iter()
            .map(|r| RunGrain {
                index: r.index,
                keys: r.group_by.clone(),
            })
            .collect(),
        union_keys: union_keys.clone(),
        target: None,
        target_status: "unknown".into(),
        target_reason: Some("no target SQL to read a grain from".into()),
    };
    if let (Some(p), Some(sql)) = (effective_pipeline, &target_sql) {
        let profile = profile_query(p, sql, &DeclaredGrains::new());
        grain.target_status = profile.grain.status.as_str().to_string();
        grain.target_reason = profile.grain.reason.clone();
        if profile.grain.known() {
            grain.target = Some(profile.grain.keys.clone());
        }
    }
    if grain.target.is_none() {
        if let Some(keys) = input.target_grain.as_ref().filter(|k| !k.is_empty()) {
            grain.target = Some(keys.clone());
            grain.target_status = "declared".into();
            grain.target_reason = None;
        }
    }

    // ---- layout
    let layout = layout_differences(
        &runs,
        &per_column,
        &grain,
        target_columns.as_deref(),
        target_complete,
    );

    // ---- stacked SQL
    let all_compiled = !compiled.is_empty() && compiled.iter().all(Option::is_some);
    let union_layout: Vec<(String, Option<String>)> = per_column
        .iter()
        .map(|c| (c.name.clone(), c.column_type.clone()))
        .collect();
    let stacked_sql = all_compiled.then(|| {
        compiled
            .iter()
            .flatten()
            .map(|r| format!("(\n{}\n)", r.sql(Some(&union_layout), false)))
            .collect::<Vec<_>>()
            .join("\nUNION ALL BY NAME\n")
    });
    if !all_compiled && !runs.is_empty() {
        unknown.push(UnknownItem {
            what: "stacked_sql".into(),
            reason: "not every run was compiled".into(),
        });
    }

    // ---- equivalence
    let equivalence = (input.options.equivalence || input.options.synthetic).then(|| {
        equivalence_report(
            input,
            effective_pipeline,
            &compiled,
            &per_column,
            target_columns.as_deref(),
            target_complete,
            target_sql.as_deref(),
            target_model.as_deref(),
            &catalog,
            &keys,
            &tables,
            &layout,
        )
    });

    let mut seen = BTreeSet::new();
    unknown.retain(|u| seen.insert((u.what.clone(), u.reason.clone())));
    ServingReport {
        target: input.target.clone(),
        target_model,
        runs,
        stacked_sql,
        columns: ColumnComparison {
            target_columns,
            missing_in_target,
            missing_in_runs,
            type_mismatches,
            per_column,
        },
        grain,
        layout,
        equivalence,
        assumptions: assumptions.into_iter().collect(),
        unknown,
    }
}

fn layout_differences(
    runs: &[RunReport],
    per_column: &[ColumnSummary],
    grain: &GrainReport,
    target_columns: Option<&[String]>,
    target_complete: bool,
) -> Vec<LayoutDifference> {
    let mut out = Vec::new();
    let key_sets: Vec<BTreeSet<String>> = runs.iter().map(|r| lower_set(&r.group_by)).collect();
    let union: BTreeSet<String> = lower_set(&grain.union_keys);
    let target_keys: Option<BTreeSet<String>> = grain.target.as_ref().map(lower_set);
    if runs.len() > 1 {
        let same_keys = key_sets.windows(2).all(|w| w[0] == w[1]);
        if !same_keys && target_keys.as_ref() == Some(&union) {
            out.push(LayoutDifference {
                kind: "stacked_vs_merged_rows".into(),
                detail: "the target has one row per combination of every run's keys, while the stacked runs give each run's rows at its own keys with the other key columns NULL".into(),
                columns: grain.union_keys.clone(),
            });
        } else if same_keys && (target_keys.is_none() || target_keys.as_ref() == key_sets.first()) {
            let target = if target_keys.is_some() {
                "the target once"
            } else {
                "a target with one row per key once (the target's grain is unknown)"
            };
            out.push(LayoutDifference {
                kind: "rows_per_run".into(),
                detail: format!(
                    "every run groups by the same keys: the stacked result holds each key once per run ({} runs), {target}",
                    runs.len()
                ),
                columns: runs[0].group_by.clone(),
            });
        }
        let filled: Vec<String> = per_column
            .iter()
            .filter(|c| c.runs.len() < runs.len())
            .map(|c| c.name.clone())
            .collect();
        if !filled.is_empty() {
            out.push(LayoutDifference {
                kind: "null_filled_columns".into(),
                detail: "columns some runs do not produce: NULL in those runs' rows of the stacked result".into(),
                columns: filled,
            });
        }
    }
    if let (Some(target), true) = (target_columns, target_complete) {
        let mine: Vec<&String> = per_column.iter().map(|c| &c.name).collect();
        if lower_set(mine.iter().copied()) == lower_set(target) {
            let mine_lower: Vec<String> = mine.iter().map(|n| n.to_ascii_lowercase()).collect();
            let target_lower: Vec<String> = target.iter().map(|n| n.to_ascii_lowercase()).collect();
            if mine_lower != target_lower {
                out.push(LayoutDifference {
                    kind: "column_order".into(),
                    detail: "the same columns in a different order (stacking BY NAME does not depend on it)".into(),
                    columns: target.to_vec(),
                });
            }
        }
        let cased: Vec<String> = per_column
            .iter()
            .filter_map(|c| {
                target
                    .iter()
                    .find(|t| t.eq_ignore_ascii_case(&c.name) && **t != c.name)
                    .map(|t| format!("{} / {t}", c.name))
            })
            .collect();
        if !cased.is_empty() {
            out.push(LayoutDifference {
                kind: "name_case".into(),
                detail: "names that differ only in case (BigQuery column names ignore case)".into(),
                columns: cased,
            });
        }
    }
    out
}

// ================================================================================ equivalence

/// Runs queries with the `kumosql-eval` reference evaluator (declining, never guessing, when the
/// result depends on a choice BigQuery leaves open or inexact floating-point arithmetic).
struct EvalRunner;

fn to_eval(value: &kumosql_prover::Value) -> kumosql_eval::Value {
    use kumosql_eval::Value as E;
    use kumosql_prover::Value as V;
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date");
    match value {
        V::Null => E::Null,
        V::Bool(b) => E::Bool(*b),
        V::Int(i) => E::Int64(*i),
        V::Float(f) => E::Float64(*f),
        V::Numeric(d) => match kumosql_eval::Numeric::from_decimal(d) {
            Some(n) => E::Numeric(n),
            None => E::Null,
        },
        V::Str(s) => E::String(s.clone()),
        V::Array(a) => E::Array(a.iter().map(to_eval).collect()),
        V::Date(days) => E::Date(epoch + chrono::Duration::days(i64::from(*days))),
    }
}

fn from_eval(value: &kumosql_eval::Value) -> kumosql_prover::Value {
    use kumosql_eval::Value as E;
    use kumosql_prover::Value as V;
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date");
    match value {
        E::Null => V::Null,
        E::Bool(b) => V::Bool(*b),
        E::Int64(i) => V::Int(*i),
        E::Float64(f) => V::Float(*f),
        E::Numeric(d) => match d.to_decimal() {
            Some(d) => V::Numeric(d),
            None => V::Str(format!("\u{0}NUMERIC:{d}")),
        },
        E::String(s) => V::Str(s.clone()),
        E::Array(a) => V::Array(a.iter().map(from_eval).collect()),
        E::Date(d) => match i32::try_from(d.signed_duration_since(epoch).num_days()) {
            Ok(days) => V::Date(days),
            Err(_) => V::Str(format!("\u{0}DATE:{d}")),
        },
        other => V::Str(format!("\u{0}{other:?}")),
    }
}

impl QueryRunner for EvalRunner {
    fn run(&self, sql: &str, dataset: &SyntheticDataset) -> Result<QueryOutput, RunnerError> {
        let mut db = kumosql_eval::Database::new();
        for (name, table) in &dataset.tables {
            let mut columns = Vec::new();
            for (column, ty) in &table.columns {
                let t = kumosql_eval::EvalType::parse(ty)
                    .ok_or_else(|| RunnerError::Unsupported(format!("column type {ty}")))?;
                columns.push((column.to_lowercase(), t));
            }
            let rows = table
                .rows
                .iter()
                .map(|r| r.iter().map(to_eval).collect())
                .collect();
            db.add(name, kumosql_eval::Table::new(columns, rows));
        }
        let options = kumosql_eval::EvalOptions {
            now_micros: Some(1_704_067_200_000_000),
            ..kumosql_eval::EvalOptions::default()
        };
        let result = kumosql_eval::evaluate(sql, &db, &options).map_err(|e| match e {
            kumosql_eval::EvalFailure::Unsupported(m) => RunnerError::Unsupported(m),
            other => RunnerError::Failed(other.to_string()),
        })?;
        if !result.deterministic {
            return Err(RunnerError::Unsupported(
                "the result depends on a choice BigQuery leaves open".into(),
            ));
        }
        if result.inexact {
            return Err(RunnerError::Unsupported(
                "inexact floating-point arithmetic took part".into(),
            ));
        }
        Ok(QueryOutput {
            columns: result
                .columns
                .iter()
                .enumerate()
                .map(|(i, (name, _))| name.clone().unwrap_or_else(|| format!("_f{i}")))
                .collect(),
            rows: result
                .rows
                .iter()
                .map(|r| r.iter().map(from_eval).collect())
                .collect(),
        })
    }
}

fn level(status: EquivalenceStatus) -> EquivalenceLevel {
    match status {
        EquivalenceStatus::Proven => EquivalenceLevel::Proved,
        EquivalenceStatus::NotEquivalent => EquivalenceLevel::Refuted,
        EquivalenceStatus::Unknown => EquivalenceLevel::Unknown,
    }
}

fn prover_schema(
    catalog: &Catalog<'_>,
    tables: &BTreeSet<String>,
    keys: &BTreeMap<String, Vec<String>>,
) -> ProverSchema {
    let mut schema = ProverSchema::new();
    for table in tables {
        let Some(fields) = catalog.fields(table) else {
            continue;
        };
        let typed: Vec<(String, String)> = fields
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    f.field_type
                        .as_deref()
                        .map(normalize_type)
                        .unwrap_or_else(|| "STRING".into()),
                )
            })
            .collect();
        let mut t = TableSchema::new(fields.iter().map(|f| f.name.clone())).with_types(typed);
        for k in keys.get(table).into_iter().flatten() {
            t = t.with_unique_key([k.clone()]);
        }
        let name = catalog
            .schema
            .and_then(|s| s.resolve(table).map(str::to_string))
            .unwrap_or_else(|| table.to_ascii_lowercase());
        schema.add_table(&name, t);
    }
    schema
}

fn compare(left: &str, right: &str, options: &ServingOptions, facts: &ProverSchema) -> Comparison {
    let mut out = Comparison {
        status: EquivalenceLevel::Unknown,
        reason: String::new(),
        left_sql: left.to_string(),
        right_sql: right.to_string(),
        prover: None,
        synthetic: None,
    };
    if options.equivalence {
        let prove = ProveOptions {
            schema: Some(facts.clone()),
            timeout: options.timeout,
            ..ProveOptions::default()
        };
        let r = prove_equivalent(left, right, &prove);
        out.prover = Some(ProverOutcome {
            status: level(r.status),
            reason: r.reason.clone(),
            method: r.proof_method.clone(),
            assumptions: r.assumptions.clone(),
            timed_out: r.timed_out,
        });
    }
    if options.synthetic {
        let parsed = (
            kumosql_sql::parse_query(left),
            kumosql_sql::parse_query(right),
        );
        out.synthetic = Some(match parsed {
            (Ok(l), Ok(r)) => match synthetic_schema_for(&[&l, &r], Some(facts)) {
                Ok(schema) => {
                    let mut engine = "kumosql-prover";
                    let mut result = check_result_equivalence_with_runner(
                        left,
                        right,
                        &schema,
                        Some(facts),
                        &options.seeds,
                        &BuiltinRunner,
                    );
                    if result.status == ResultEquivalenceStatus::Error {
                        let second = check_result_equivalence_with_runner(
                            left,
                            right,
                            &schema,
                            Some(facts),
                            &options.seeds,
                            &EvalRunner,
                        );
                        if second.status != ResultEquivalenceStatus::Error {
                            engine = "kumosql-eval";
                            result = second;
                        }
                    }
                    SyntheticOutcome {
                        status: match result.status {
                            ResultEquivalenceStatus::Equivalent => "equivalent",
                            ResultEquivalenceStatus::Different => "different",
                            ResultEquivalenceStatus::Error => "error",
                            ResultEquivalenceStatus::Inconclusive => "inconclusive",
                        }
                        .into(),
                        reason: result.reason.clone(),
                        seeds_checked: result.seeds_checked.clone(),
                        failing_seed: result.failing_seed,
                        engine: engine.into(),
                    }
                }
                Err(e) => SyntheticOutcome {
                    status: "error".into(),
                    reason: format!(
                        "no synthetic schema: {}",
                        e.chars().take(200).collect::<String>()
                    ),
                    seeds_checked: Vec::new(),
                    failing_seed: None,
                    engine: "kumosql-prover".into(),
                },
            },
            _ => SyntheticOutcome {
                status: "error".into(),
                reason: "a query does not parse".into(),
                seeds_checked: Vec::new(),
                failing_seed: None,
                engine: "kumosql-prover".into(),
            },
        });
    }
    let prover = out.prover.as_ref().map(|p| p.status);
    let different = out
        .synthetic
        .as_ref()
        .is_some_and(|s| s.status == "different");
    let agreed = out
        .synthetic
        .as_ref()
        .is_some_and(|s| s.status == "equivalent");
    (out.status, out.reason) = match (prover, different) {
        (Some(EquivalenceLevel::Proved), true) => (
            EquivalenceLevel::Unknown,
            "the prover and the synthetic comparison disagree; neither is taken".into(),
        ),
        (Some(EquivalenceLevel::Proved), false) => {
            (EquivalenceLevel::Proved, "proved by kumosql-prover".into())
        }
        (Some(EquivalenceLevel::Refuted), _) => (
            EquivalenceLevel::Refuted,
            "refuted by kumosql-prover".into(),
        ),
        (_, true) => (
            EquivalenceLevel::Refuted,
            "the results differ on synthetic data".into(),
        ),
        (_, false) if agreed => (
            EquivalenceLevel::Unknown,
            "not proved; the results agreed on synthetic data, which is evidence, not proof".into(),
        ),
        _ => (
            EquivalenceLevel::Unknown,
            "neither proved nor refuted".into(),
        ),
    };
    out
}

#[allow(clippy::too_many_arguments)]
fn equivalence_report(
    input: &ServingInput<'_>,
    pipeline: Option<&Pipeline>,
    compiled: &[Option<CompiledRun>],
    per_column: &[ColumnSummary],
    target_columns: Option<&[String]>,
    target_complete: bool,
    target_sql: Option<&str>,
    target_model: Option<&str>,
    catalog: &Catalog<'_>,
    keys: &BTreeMap<String, Vec<String>>,
    tables: &BTreeSet<String>,
    layout: &[LayoutDifference],
) -> EquivalenceReport {
    let mut report = EquivalenceReport {
        status: EquivalenceLevel::Unknown,
        reason: String::new(),
        stacked: None,
        merged: None,
        notes: Vec::new(),
    };
    let Some(target_sql) = target_sql else {
        report.reason =
            "the target has no SQL to compare with (pass the pipeline holding its model)".into();
        return report;
    };
    if compiled.is_empty() || compiled.iter().any(Option::is_none) {
        report.reason = "not every run was compiled".into();
        return report;
    }
    let runs: Vec<&CompiledRun> = compiled.iter().flatten().collect();
    // Columns in the target's order when the sets agree, so positions line up.
    let mut order: Vec<(String, Option<String>)> = per_column
        .iter()
        .map(|c| (c.name.clone(), c.column_type.clone()))
        .collect();
    if let (Some(target), true) = (target_columns, target_complete) {
        if lower_set(order.iter().map(|(n, _)| n)) == lower_set(target) {
            order = target
                .iter()
                .map(|t| {
                    let ty = per_column
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(t))
                        .and_then(|c| c.column_type.clone());
                    (t.clone(), ty)
                })
                .collect();
        }
    }
    let branch = |r: &CompiledRun| {
        let sql = r.sql(Some(&order), false);
        if r.limit.is_some() {
            format!("({sql})")
        } else {
            sql
        }
    };
    let aligned = runs
        .iter()
        .map(|r| branch(r))
        .collect::<Vec<_>>()
        .join("\nUNION ALL\n");
    if runs.len() > 1 {
        report.notes.push(
            "UNION ALL BY NAME is compared as an aligned UNION ALL (every run NULL-filled to the same columns in the same order), which the prover reads".into(),
        );
    }
    let mut all_tables = tables.clone();
    if let (Some(p), Some(key)) = (pipeline, target_model) {
        if let Some(read) = p.table_reads().get(key) {
            all_tables.extend(read.iter().cloned());
        }
    }
    let facts = prover_schema(catalog, &all_tables, keys);
    if keys.values().any(|k| !k.is_empty()) {
        report.notes.push(
            "the joined tables' primary keys are declared unique to the prover and the synthetic data, as Malloy assumes".into(),
        );
    }
    let stacked = compare(&aligned, target_sql, &input.options, &facts);
    report.status = stacked.status;
    report.reason = stacked.reason.clone();
    // One row per key: each measure from the one run producing it.
    let merged_layout = layout.iter().any(|l| l.kind == "rows_per_run");
    if merged_layout {
        let keys_of: BTreeSet<String> = runs[0]
            .outputs
            .iter()
            .filter(|(_, k, _)| *k == ColumnKind::Dimension)
            .map(|(n, _, _)| n.to_ascii_lowercase())
            .collect();
        let single_source = per_column
            .iter()
            .filter(|c| !keys_of.contains(&c.name.to_ascii_lowercase()))
            .all(|c| c.runs.len() == 1);
        if single_source {
            let items: Vec<String> = order
                .iter()
                .map(|(n, _)| {
                    if keys_of.contains(&n.to_ascii_lowercase()) {
                        quote(n)
                    } else {
                        format!("MAX({}) AS {}", quote(n), quote(n))
                    }
                })
                .collect();
            let group: Vec<String> = order
                .iter()
                .filter(|(n, _)| keys_of.contains(&n.to_ascii_lowercase()))
                .map(|(n, _)| quote(n))
                .collect();
            let merged_sql = format!(
                "SELECT\n  {}\nFROM (\n{aligned}\n) AS stacked\nGROUP BY {}",
                items.join(",\n  "),
                group.join(", ")
            );
            let merged = compare(&merged_sql, target_sql, &input.options, &facts);
            if merged.status == EquivalenceLevel::Proved
                && report.status != EquivalenceLevel::Proved
            {
                report.reason = format!(
                    "{}; merged to one row per key the runs equal the target, so the difference is layout only",
                    report.reason
                );
            }
            report.merged = Some(merged);
        }
    }
    report.stacked = Some(stacked);
    report
}

// ================================================================================ files

/// [`check_serving`] for the `.malloy` file at `run_file`, following its imports inside its
/// folder (see [`kumosql_pipeline::malloy_check::import_loader`]).
pub fn check_serving_path(
    run_file: &Path,
    target: &str,
    pipeline: Option<&Pipeline>,
    schema: Option<&SchemaFile>,
    options: ServingOptions,
) -> Result<ServingReport, MalloyInputError> {
    check_serving_path_with_sql(run_file, target, pipeline, schema, options, None)
}

/// Like [`check_serving_path`], with optional target SQL when no project model is available.
pub fn check_serving_path_with_sql(
    run_file: &Path,
    target: &str,
    pipeline: Option<&Pipeline>,
    schema: Option<&SchemaFile>,
    options: ServingOptions,
    target_sql: Option<&str>,
) -> Result<ServingReport, MalloyInputError> {
    if !run_file.is_file() {
        return Err(MalloyInputError(format!(
            "{} is not a file: pass the .malloy file holding the run: statements",
            run_file.display()
        )));
    }
    let mut files = read_files(run_file)?;
    let (name, text) = files.remove(0);
    let root = run_file.parent().map(Path::to_path_buf).unwrap_or_default();
    let loader = import_loader(&root);
    let input = ServingInput {
        run_file: (name, text),
        files: Vec::new(),
        load_import: Some(&loader),
        target: target.to_string(),
        pipeline,
        schema,
        target_sql: target_sql.map(str::to_owned),
        target_grain: None,
        options,
    };
    Ok(check_serving(&input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexer_reads_numbers_strings_and_arrows() {
        let t = lex("run: a -> { where: x != 'a' and y >= 1.5 }").unwrap();
        assert!(t.iter().any(|t| t.is("->")));
        assert!(t.iter().any(|t| t.is("!=")));
        assert!(t.iter().any(|t| t.kind == K::Num && t.text == "1.5"));
        assert!(lex("x is 'never").is_err());
    }

    #[test]
    fn expressions_parse_and_reject_honestly() {
        let p = |s: &str| Parser::whole(&lex(s).unwrap());
        assert!(matches!(
            p("amount.sum()").unwrap(),
            MExpr::Agg {
                func: AggFn::Sum,
                ..
            }
        ));
        assert!(matches!(
            p("count(distinct id)").unwrap(),
            MExpr::Agg {
                func: AggFn::Count,
                distinct: true,
                ..
            }
        ));
        assert!(matches!(
            p("count(id)").unwrap(),
            MExpr::Agg {
                func: AggFn::Count,
                distinct: true,
                ..
            }
        ));
        assert!(p("a + b * 2").is_ok());
        assert!(p("pick 'x' when a > 1 else 'y'").is_ok());
        assert!(p("state ? 'CA' | 'NY'").unwrap_err().contains("`?`"));
        assert!(p("created_at.day").unwrap_err().contains("time truncation"));
        assert!(p("count() { where: x > 1 }").is_ok());
    }

    #[test]
    fn additivity_rules() {
        let sum = Ir::Agg {
            func: AggFn::Sum,
            distinct: false,
            arg: Some(Box::new(Ir::Null)),
            filter: None,
        };
        let cnt = Ir::Agg {
            func: AggFn::Count,
            distinct: false,
            arg: None,
            filter: None,
        };
        let ratio = Ir::Bin("/".into(), Box::new(sum.clone()), Box::new(cnt.clone()));
        assert_eq!(ratio.additivity(), Additivity::NonAdditive);
        let total = Ir::Bin("+".into(), Box::new(sum.clone()), Box::new(cnt));
        assert_eq!(total.additivity(), Additivity::Additive);
        let scaled = Ir::Bin(
            "*".into(),
            Box::new(Ir::Lit("2".into(), None)),
            Box::new(sum),
        );
        assert_eq!(scaled.additivity(), Additivity::Additive);
    }
}
