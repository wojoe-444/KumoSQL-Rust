//! `check-malloy`: confront a Malloy model with what KumoSQL already holds about its tables.
//!
//! Mirrors `kumosql.malloy_check`. Malloy's aggregates are fan-out safe only if every source's
//! `primary_key` really identifies a row of its table and every `join_one` really matches at most
//! one row. This check reads `.malloy` files and reports two kinds of finding:
//!
//! * **Structural**, from the files alone: a join `with` a source that has no `primary_key`;
//!   `join_many ... with`; sources that join (or extend) each other in a cycle; a name defined twice;
//!   a source used before (or without) being defined; a bare name that must be a measure or a view
//!   and is not one.
//! * **Against the evidence KumoSQL holds** ([`Evidence`]), never the warehouse: a `primary_key`
//!   that is not the grain of its table, a `join_one` whose key repeats in the joined table, a column
//!   the model reads that its table does not have, and a measure that sums or averages a ratio column
//!   (the ratio rule of [`kumosql_types::ratio_check`]).
//!
//! Every finding says how sure it is: `contradicted by <evidence>`, `unconfirmed: ...` (with the
//! opt-in command that would measure it) or `confirmed by <evidence>`. A key is never called wrong
//! without evidence, and a source with a `where:` filter is not contradicted by whole-table evidence.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::malloy::{self as reader, Token};
use crate::pipeline::Pipeline;

pub const MAX_FILE: u64 = 1_000_000;
pub const MAX_FILES: usize = 200;

pub const CONTRADICTED: &str = "contradicted";
pub const UNCONFIRMED: &str = "unconfirmed";
pub const CONFIRMED: &str = "confirmed";
pub const STATUSES: [&str; 3] = [CONTRADICTED, UNCONFIRMED, CONFIRMED];

/// Every check: code, what it means.
pub const CHECKS: [(&str, &str); 10] = [
    (
        "join_without_key",
        "a join `with` a source that has no primary_key",
    ),
    (
        "join_many_with",
        "a join_many written with `with`, which Malloy rejects",
    ),
    (
        "join_cycle",
        "sources that join or extend each other in a cycle",
    ),
    ("duplicate_name", "a source or field name defined twice"),
    (
        "undefined_source",
        "a source used before or without being defined",
    ),
    (
        "undefined_field",
        "a name used as a measure or view that is not one",
    ),
    (
        "primary_key",
        "whether a primary_key is the grain of its table",
    ),
    (
        "join_fan_out",
        "whether a join_one's key is unique in the joined table",
    ),
    (
        "missing_column",
        "whether the columns a source reads exist in its table",
    ),
    (
        "ratio_measure",
        "a measure that sums or averages a ratio column",
    ),
];

const MORE_WORDS: [&str; 9] = [
    "as",
    "case",
    "end",
    "distinct",
    "then",
    "when",
    "else",
    "is_not_null",
    "not",
];
/// Statements whose name is a field of the source (they share one namespace).
const NAMED: [&str; 6] = [
    "dimension",
    "measure",
    "view",
    "join_one",
    "join_many",
    "join_cross",
];

fn ratio_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|_)(?:pct|percent|percentage|ratio|rate|share)(?:$|_)").expect("valid")
    })
}

fn field_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)?$").expect("valid"))
}

/// A path that cannot be checked (missing, not a `.malloy` file or folder, too large).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MalloyInputError(pub String);

fn clip(text: &str, limit: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        joined
    } else {
        format!(
            "{}...",
            joined
                .chars()
                .take(limit.saturating_sub(3))
                .collect::<String>()
        )
    }
}

fn cols<S: AsRef<str>>(columns: impl IntoIterator<Item = S>) -> String {
    columns
        .into_iter()
        .map(|c| c.as_ref().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

// ------------------------------------------------------------------------------ the model

#[derive(Debug, Clone)]
struct Field {
    kind: String,
    name: Option<String>,
    line: usize,
    tokens: Vec<Token>,
}

#[derive(Debug, Clone)]
struct Join {
    name: String,
    /// `one`, `many`, `cross`.
    kind: String,
    /// `with`, `on` or `None`.
    mode: Option<String>,
    source: Option<String>,
    table: Option<String>,
    line: usize,
    condition: Vec<Token>,
    unread: Option<String>,
}

#[derive(Debug, Clone)]
struct Source {
    name: String,
    file: String,
    line: usize,
    /// `("table", path)`, `("source", name)` or `("unknown", reason)`.
    base: (String, String),
    fields: Vec<Field>,
    joins: Vec<Join>,
    table: Option<String>,
    primary_key: Option<String>,
    /// Physical columns backing `primary_key` (unpacked when `primary_key` references a
    /// synthetic `concat(...)` dimension on the source).
    primary_key_columns: Vec<String>,
    /// Index of the source it extends (in [`Models::sources`]).
    parent: Option<usize>,
}

impl Source {
    fn at(&self) -> String {
        format!("{}:{}", self.file, self.line)
    }

    fn own_key(&self) -> Option<String> {
        self.fields
            .iter()
            .filter(|f| f.kind == "primary_key")
            .find_map(|f| {
                f.tokens
                    .iter()
                    .find(|t| t.kind == "word")
                    .map(|t| t.text.clone())
            })
    }
}

#[derive(Debug, Clone, Default)]
struct ModelFile {
    name: String,
    text: String,
    /// Indices into [`Models::sources`].
    sources: Vec<usize>,
    statements: Vec<(String, usize)>,
    queries: BTreeSet<String>,
    runs: Vec<(String, Option<String>, usize)>,
    imports: Vec<String>,
    exports: Vec<String>,
    unknown: Vec<(String, String)>,
    /// Imported files by import text: indices into [`Models::files`].
    imported: BTreeMap<String, usize>,
}

#[derive(Debug, Default)]
struct Models {
    files: Vec<ModelFile>,
    sources: Vec<Source>,
}

impl Models {
    /// This source and the sources it extends, nearest first (a cycle stops the walk).
    fn chain(&self, index: usize) -> Vec<usize> {
        let mut found = Vec::new();
        let mut here = Some(index);
        while let Some(i) = here {
            if found.contains(&i) {
                break;
            }
            found.push(i);
            here = self.sources[i].parent;
        }
        found
    }

    fn filtered(&self, index: usize) -> bool {
        self.chain(index)
            .iter()
            .any(|&i| self.sources[i].fields.iter().any(|f| f.kind == "where"))
    }

    fn all_joins(&self, index: usize) -> BTreeMap<String, Join> {
        let mut found = BTreeMap::new();
        for &i in self.chain(index).iter().rev() {
            for j in &self.sources[i].joins {
                if !j.name.is_empty() {
                    found.insert(j.name.clone(), j.clone());
                }
            }
        }
        found
    }

    fn field_of(&self, index: usize, name: &str) -> Option<&Field> {
        for i in self.chain(index) {
            for item in &self.sources[i].fields {
                if item.name.as_deref() == Some(name)
                    && matches!(item.kind.as_str(), "dimension" | "measure" | "view")
                {
                    return Some(item);
                }
            }
        }
        None
    }

    /// The sources a file can use: those of the files it imports, then its own.
    fn visible(&self, file: usize, trail: &BTreeSet<String>) -> BTreeMap<String, usize> {
        let model = &self.files[file];
        let mut found = BTreeMap::new();
        for &other in model.imported.values() {
            if other != file && !trail.contains(&self.files[other].name) {
                let mut next = trail.clone();
                next.insert(model.name.clone());
                found.extend(self.visible(other, &next));
            }
        }
        for &s in &model.sources {
            found.insert(self.sources[s].name.clone(), s);
        }
        found
    }

    fn imported_names(&self, file: usize) -> BTreeMap<String, String> {
        let model = &self.files[file];
        let mut names = BTreeMap::new();
        for &other in model.imported.values() {
            if other == file {
                continue;
            }
            let trail = BTreeSet::from([model.name.clone()]);
            for (name, s) in self.visible(other, &trail) {
                names
                    .entry(name)
                    .or_insert_with(|| self.sources[s].file.clone());
            }
        }
        names
    }

    fn views(&self, index: usize) -> BTreeSet<String> {
        self.chain(index)
            .iter()
            .flat_map(|&i| self.sources[i].fields.iter())
            .filter(|f| f.kind == "view")
            .filter_map(|f| f.name.clone())
            .collect()
    }

    fn measures(&self, index: usize) -> BTreeSet<String> {
        self.chain(index)
            .iter()
            .flat_map(|&i| self.sources[i].fields.iter())
            .filter(|f| f.kind == "measure")
            .filter_map(|f| f.name.clone())
            .collect()
    }

    /// Whether some of what the source inherits could not be read.
    fn unreadable(&self, index: usize) -> bool {
        let chain = self.chain(index);
        chain.iter().any(|&i| self.sources[i].base.0 == "unknown")
            || self.sources[*chain.last().expect("chain")].base.0 == "source"
    }

    fn last_definitions(&self, file: usize) -> Vec<usize> {
        let model = &self.files[file];
        let mut last: HashMap<&str, usize> = HashMap::new();
        for &s in &model.sources {
            last.insert(&self.sources[s].name, s);
        }
        model
            .sources
            .iter()
            .copied()
            .filter(|s| last[self.sources[*s].name.as_str()] == *s)
            .collect()
    }
}

fn scan(models: &mut Models, name: &str, text: &str) -> usize {
    let mut model = ModelFile {
        name: name.to_string(),
        text: text.to_string(),
        ..ModelFile::default()
    };
    let tokens = reader::tokens(text, &mut Vec::new());
    if let Some(depths) = reader::depths(&tokens) {
        let starts = reader::statement_starts(&tokens, &depths);
        for (n, &start) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
            let statement = &tokens[start..end];
            let keyword = statement[0].text.as_str();
            if keyword == "import" {
                model.imports.extend(
                    statement
                        .iter()
                        .filter(|t| t.kind == "string")
                        .map(|t| t.text.clone()),
                );
            } else if keyword == "export" {
                for exported in reader::parse_export_names(&statement[1.min(statement.len())..]) {
                    if !model.exports.contains(&exported) {
                        model.exports.push(exported);
                    }
                }
            } else if keyword == "source" || keyword == "explore" {
                if let Some(source) = scan_source(
                    name,
                    &statement[2.min(statement.len())..],
                    statement[0].line,
                ) {
                    model.statements.push((source.name.clone(), source.line));
                    models.sources.push(source);
                    model.sources.push(models.sources.len() - 1);
                }
            } else if keyword == "query" || keyword == "run" {
                let mut body = &statement[2.min(statement.len())..];
                if keyword == "query"
                    && body.len() >= 2
                    && body[0].kind == "word"
                    && body[1].is("is")
                {
                    model.queries.insert(body[0].text.clone());
                    body = &body[2..];
                }
                if let Some((head, view)) = run_head(body) {
                    model.runs.push((head, view, statement[0].line));
                }
            }
        }
    }
    models.files.push(model);
    models.files.len() - 1
}

fn run_head(body: &[Token]) -> Option<(String, Option<String>)> {
    if body.len() >= 3 && body[0].kind == "word" && body[1].is("-") && body[2].is(">") {
        let view =
            (body.len() >= 4 && body[3].kind == "word" && !(body.len() > 4 && body[4].is("+")))
                .then(|| body[3].text.clone());
        return Some((body[0].text.clone(), view));
    }
    None
}

fn scan_source(file: &str, tokens: &[Token], line: usize) -> Option<Source> {
    let first = tokens.first().filter(|t| t.kind == "word")?;
    let mut source = Source {
        name: first.text.clone(),
        file: file.to_string(),
        line,
        base: (
            "unknown".into(),
            "a source statement that is not `name is ...`".into(),
        ),
        fields: Vec::new(),
        joins: Vec::new(),
        table: None,
        primary_key: None,
        primary_key_columns: Vec::new(),
        parent: None,
    };
    if tokens.len() < 3 || !tokens[1].is("is") {
        return Some(source);
    }
    let (head, brace) = reader::source_head_and_brace(tokens);
    let (kind, value) = reader::base(&head);
    source.base = (kind.to_string(), value);
    let Some(brace) = brace else {
        return Some(source);
    };
    let inner = reader::block_inner(&tokens[brace..]);
    let inner_depths = reader::depths(inner).unwrap_or_else(|| vec![0; inner.len()]);
    let starts = reader::block_starts(inner, &inner_depths);
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(inner.len());
        let keyword = inner[s].text.clone();
        for (name, rhs) in
            reader::split_with_boundary(&keyword, &inner[(s + 2).min(end)..end], true)
        {
            let at = rhs.first().map(|t| t.line).unwrap_or(inner[s].line);
            if keyword.starts_with("join_") {
                source
                    .joins
                    .push(scan_join(&keyword, name.as_deref(), &rhs, at));
            }
            source.fields.push(Field {
                kind: keyword.clone(),
                name,
                line: at,
                tokens: rhs,
            });
        }
    }
    Some(source)
}

fn scan_join(keyword: &str, name: Option<&str>, rhs: &[Token], line: usize) -> Join {
    let cut = rhs
        .iter()
        .position(|t| t.is("on") || t.is("with"))
        .unwrap_or(rhs.len());
    let base = &rhs[..cut];
    let mut join = Join {
        name: name.unwrap_or("").to_string(),
        kind: keyword.trim_start_matches("join_").to_string(),
        mode: rhs.get(cut).map(|t| t.text.clone()),
        source: None,
        table: None,
        line,
        condition: rhs.get(cut + 1..).map(|c| c.to_vec()).unwrap_or_default(),
        unread: None,
    };
    if base.is_empty() {
        join.source = name.map(str::to_string);
        return join;
    }
    let (kind, value) = reader::base(base);
    match kind {
        "table" => join.table = Some(value),
        "source" => join.source = Some(value),
        _ => join.unread = Some(value),
    }
    join
}

/// Read an imported file: `(importing file, import text)` -> `(name, text)`.
pub type ImportLoader<'a> = &'a dyn Fn(&str, &str) -> Option<(String, String)>;

fn read_model(
    files: &[(String, String)],
    load_import: Option<ImportLoader<'_>>,
) -> (Models, Vec<usize>) {
    let mut models = Models::default();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut order = Vec::new();
    for (name, text) in files {
        let index = match by_name.get(name) {
            Some(&i) => i,
            None => {
                let i = scan(&mut models, name, text);
                by_name.insert(name.clone(), i);
                i
            }
        };
        order.push(index);
    }
    let mut pending: Vec<usize> = order.clone();
    while let Some(file) = pending.pop() {
        let imports = models.files[file].imports.clone();
        for spec in imports {
            if models.files[file].imported.contains_key(&spec) {
                continue;
            }
            let found = load_import.and_then(|load| load(&models.files[file].name, &spec));
            let Some((name, text)) = found else {
                models.files[file].unknown.push((
                    format!("import {}", clip(&spec, 80)),
                    "the imported file was not read, so references to its sources are not checked"
                        .into(),
                ));
                continue;
            };
            let (index, fresh) = match by_name.get(&name) {
                Some(&i) => (i, false),
                None => {
                    let i = scan(&mut models, &name, &text);
                    by_name.insert(name.clone(), i);
                    (i, true)
                }
            };
            models.files[file].imported.insert(spec, index);
            if fresh {
                pending.push(index);
            }
        }
    }
    for &file in &order {
        let result = reader::read_malloy(&models.files[file].text, &BTreeMap::new());
        let kept: Vec<(String, String)> = result
            .unknown
            .into_iter()
            .filter(|(_, reason)| {
                !(reason.starts_with("defined twice")
                    || reason.starts_with("extends ")
                    || reason.starts_with("joins "))
            })
            .collect();
        models.files[file].unknown.extend(kept);
    }
    for file in 0..models.files.len() {
        let visible = models.visible(file, &BTreeSet::new());
        for &s in &models.files[file].sources.clone() {
            if models.sources[s].base.0 == "source" {
                let parent = visible.get(&models.sources[s].base.1).copied();
                models.sources[s].parent = parent.filter(|p| *p != s);
            }
        }
    }
    for s in 0..models.sources.len() {
        let chain = models.chain(s);
        let root = &models.sources[*chain.last().expect("chain")];
        let table = (root.base.0 == "table" && root.parent.is_none()).then(|| root.base.1.clone());
        let key = chain.iter().find_map(|&i| models.sources[i].own_key());
        let key_columns = match key.as_deref() {
            Some(pk) => resolve_key_columns(&models, &by_name, &chain, pk),
            None => Vec::new(),
        };
        models.sources[s].table = table;
        models.sources[s].primary_key = key;
        models.sources[s].primary_key_columns = key_columns;
    }
    (models, order)
}

fn resolve_key_columns(
    models: &Models,
    by_name: &HashMap<String, usize>,
    chain: &[usize],
    pk: &str,
) -> Vec<String> {
    for &i in chain {
        let src = &models.sources[i];
        if let Some(dim) = src.fields.iter().find(|f| {
            f.kind == "dimension"
                && f.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(pk))
        }) {
            if let (Some(first), Some(last), Some(&file_idx)) = (
                dim.tokens.first(),
                dim.tokens.last(),
                by_name.get(&src.file),
            ) {
                if let Some(expr) = models.files[file_idx].text.get(first.start..last.end) {
                    if let Some(unpacked) = reader::unpack_concat_key(expr) {
                        return unpacked;
                    }
                }
            }
            break;
        }
    }
    vec![pk.to_string()]
}

// ------------------------------------------------------------------------------ findings

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub check: String,
    pub status: String,
    /// The source the finding is about.
    pub source: String,
    /// `file:line`.
    pub at: String,
    pub what: String,
    /// Starts with the status words.
    pub why: String,
    pub next: Option<String>,
}

impl Finding {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"check": self.check, "status": self.status, "source": self.source,
                             "at": self.at, "what": self.what, "why": self.why});
        if let Some(next) = &self.next {
            out["next"] = json!(next);
        }
        out
    }
}

fn finding(
    check: &str,
    status: &str,
    source: &str,
    at: String,
    what: impl Into<String>,
    why: impl Into<String>,
    next: Option<String>,
) -> Finding {
    Finding {
        check: check.into(),
        status: status.into(),
        source: source.into(),
        at,
        what: what.into(),
        why: why.into(),
        next,
    }
}

/// What the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub files: Vec<String>,
    pub sources: usize,
    pub joins: usize,
    pub measures: usize,
    pub findings: Vec<Finding>,
    /// `(what, reason)`.
    pub unknown: Vec<(String, String)>,
    pub evidence: Value,
}

impl Report {
    pub fn counts(&self) -> BTreeMap<String, usize> {
        STATUSES
            .iter()
            .map(|s| {
                (
                    s.to_string(),
                    self.findings.iter().filter(|f| f.status == *s).count(),
                )
            })
            .collect()
    }

    pub fn contradicted(&self) -> bool {
        self.findings.iter().any(|f| f.status == CONTRADICTED)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "checked": {"files": self.files, "sources": self.sources, "joins": self.joins, "measures": self.measures},
            "evidence": self.evidence,
            "counts": self.counts(),
            "findings": self.findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
            "unknown": self.unknown.iter().map(|(w, r)| json!({"what": w, "reason": r})).collect::<Vec<_>>(),
        })
    }

    pub fn to_text(&self) -> String {
        let counts = self.counts();
        let plural = |n: usize, s: &str| format!("{n} {s}{}", if n != 1 { "s" } else { "" });
        let mut lines = vec![format!(
            "check-malloy: {} contradicted, {} unconfirmed, {} confirmed ({} in {})",
            counts[CONTRADICTED],
            counts[UNCONFIRMED],
            counts[CONFIRMED],
            plural(self.sources, "source"),
            plural(self.files.len(), "file")
        )];
        lines.push(format!("evidence: {}", evidence_words(&self.evidence)));
        for item in &self.findings {
            lines.push(format!(
                "{:<12} {:<17} {}  {}: {}",
                item.status.to_uppercase(),
                item.check,
                item.at,
                item.source,
                item.what
            ));
            lines.push(format!("{:<13}{}", "", item.why));
            if let Some(next) = &item.next {
                lines.push(format!("{:<13}next: {next}", ""));
            }
        }
        for (what, reason) in &self.unknown {
            lines.push(format!("unknown      {what}: {reason}"));
        }
        lines.join("\n")
    }
}

fn evidence_words(evidence: &Value) -> String {
    let mut parts = vec![match evidence.get("project").and_then(Value::as_str) {
        Some(p) => format!("project {p}"),
        None => "no project (--project)".into(),
    }];
    parts.push(
        if evidence.get("schema_snapshot").and_then(Value::as_bool) == Some(true) {
            "schema snapshot".into()
        } else {
            "no schema snapshot (--schema-snapshot)".to_string()
        },
    );
    let n = evidence
        .get("saved_measurements")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    parts.push(format!(
        "{n} saved key measurement{}",
        if n != 1 { "s" } else { "" }
    ));
    parts.join(", ")
}

// ------------------------------------------------------------------------------ the evidence

/// A saved key measurement (a data profile or `join_profile` run) and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyMeasurement {
    /// `unique`, `repeats` or `wider` (measured only on a longer key).
    pub kind: String,
    /// `join_profile` or `data_profile`.
    pub source: String,
    /// When it was made (ISO 8601).
    pub generated_at: String,
    pub columns: Vec<String>,
    pub rows: u64,
    /// The repeats in words (`12 keys repeat, 30 rows`).
    pub counts: String,
    pub null_rows: u64,
}

type GrainHook<'a> = Box<dyn Fn(&str) -> Option<(Vec<String>, String)> + 'a>;
type MeasureHook<'a> = Box<dyn Fn(&[String], &[String]) -> Option<KeyMeasurement> + 'a>;

/// What KumoSQL already holds about the tables a model reads. It never queries a warehouse.
///
/// With a `pipeline`: the declared unique keys of models and declarations, model outputs, declared
/// source schemas, declared column attributes (`scale`) and the ratio lineage. `snapshot` adds
/// column lists; `grain` adds derived grains (table profiles); `measured` the saved key
/// measurements; `assumed` stated grains when there is no project.
#[derive(Default)]
pub struct Evidence<'a> {
    pub pipeline: Option<&'a Pipeline>,
    pub project_label: Option<String>,
    pub snapshot: Option<&'a kumosql_types::SchemaSnapshot>,
    pub assumed: BTreeMap<String, Vec<String>>,
    pub grain: Option<GrainHook<'a>>,
    pub measured: Option<MeasureHook<'a>>,
    pub measurements: usize,
    /// The project as the ratio check sees it (default: the pipeline without table profiles).
    pub ratio_context: Option<&'a dyn kumosql_types::ratio_check::RatioContext>,
    /// `cli` or `mcp`: how the next command is spelled.
    pub surface: String,
}

impl<'a> Evidence<'a> {
    pub fn for_pipeline(pipeline: &'a Pipeline) -> Self {
        Evidence {
            pipeline: Some(pipeline),
            surface: "cli".into(),
            ..Evidence::default()
        }
    }

    fn describe(&self) -> Value {
        json!({
            "project": self.pipeline.map(|_| self.project_label.clone().unwrap_or_else(|| "loaded".into())),
            "schema_snapshot": self.snapshot.is_some(),
            "saved_measurements": self.measurements,
        })
    }

    fn key(&self, table: &str) -> Option<String> {
        let pipeline = self.pipeline?;
        if let Some(key) = pipeline.resolve(table) {
            if pipeline.models.contains_key(&key) || pipeline.sources.contains_key(&key) {
                return Some(key);
            }
        }
        Self::deployed_name_key(pipeline, table)
    }

    /// The model a Malloy table names when the model is written as deployed and the project
    /// renames it (`datasetSuffix`, `namePrefix`, ...): its target before the naming settings
    /// matches every part written. Only a unique match counts.
    fn deployed_name_key(pipeline: &Pipeline, table: &str) -> Option<String> {
        let cleaned = table.replace('`', "");
        let parts: Vec<&str> = cleaned.trim().split('.').collect();
        let n = parts.len();
        if n > 3 || parts.iter().any(|p| p.is_empty()) {
            return None;
        }
        let mut found = pipeline.models.iter().filter(|(_, model)| {
            let Some(origin) = &model.target_origin else {
                return false;
            };
            let logical = &origin.logical;
            let have = [&logical.database, &logical.schema, &logical.name];
            parts
                .iter()
                .zip(&have[3 - n..])
                .all(|(p, h)| !h.is_empty() && p.eq_ignore_ascii_case(h))
        });
        let (key, _) = found.next()?;
        found.next().is_none().then(|| key.clone())
    }

    fn names(&self, table: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for n in self
            .key(table)
            .into_iter()
            .chain(std::iter::once(table.to_string()))
        {
            if !out.contains(&n) {
                out.push(n);
            }
        }
        out
    }

    fn label(&self, table: &str) -> String {
        match self.key(table) {
            Some(key) => {
                let parts: Vec<&str> = key.split('.').collect();
                parts[parts.len().saturating_sub(2)..].join(".")
            }
            None => table.to_string(),
        }
    }

    fn same_table(a: &str, b: &str) -> bool {
        let fold = |s: &str| {
            s.replace('`', "")
                .split('.')
                .filter(|p| !p.is_empty())
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        };
        let (a, b) = (fold(a), fold(b));
        let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
        !short.is_empty() && long[long.len() - short.len()..] == short[..]
    }

    /// `(keys, origin in words)` for each grain the project shows or states; never a Malloy key.
    fn grains(&self, table: &str) -> Vec<(Vec<String>, String)> {
        let mut found = Vec::new();
        let key = self.key(table);
        if let (Some(pipeline), Some(key)) = (self.pipeline, key.as_ref()) {
            if let Some(hook) = &self.grain {
                if let Some(g) = hook(key) {
                    found.push(g);
                }
            }
            if let Some(model) = pipeline.models.get(key) {
                if found.is_empty() {
                    if let Some(k) = model.unique_keys.first() {
                        found.push((
                            k.clone(),
                            format!(
                                "declared uniqueKey in the config of {} ({})",
                                model.name,
                                cols(k)
                            ),
                        ));
                    }
                }
            } else if found.is_empty() {
                if let Some(k) = pipeline.source_unique_keys.get(key).and_then(|k| k.first()) {
                    let short = key.split('.').next_back().unwrap_or(key);
                    found.push((
                        k.clone(),
                        format!(
                            "declared uniqueKey in the declaration of {short} ({})",
                            cols(k)
                        ),
                    ));
                }
            }
        } else if self.pipeline.is_none() {
            for (name, columns) in &self.assumed {
                if Self::same_table(name, table) {
                    found.push((
                        columns.clone(),
                        format!("--assume-grain ({})", cols(columns)),
                    ));
                    break;
                }
            }
        }
        found
    }

    fn measured(&self, table: &str, columns: &[String]) -> Option<KeyMeasurement> {
        self.measured
            .as_ref()
            .and_then(|f| f(&self.names(table), columns))
    }

    /// `(lower-case column names, where the list comes from)` for each complete column list.
    fn columns(&self, table: &str) -> Vec<(HashSet<String>, String)> {
        let mut found = Vec::new();
        let key = self.key(table);
        if let (Some(pipeline), Some(key)) = (self.pipeline, key.as_ref()) {
            if pipeline.models.contains_key(key) {
                let outputs = pipeline.output_columns(key);
                if !outputs.is_empty() && !outputs.iter().any(|o| o == "*") {
                    found.push((
                        outputs.iter().map(|c| c.to_lowercase()).collect(),
                        format!(
                            "the output columns of model {}",
                            key.split('.').next_back().unwrap_or(key)
                        ),
                    ));
                }
            } else {
                let declared = pipeline.source_schema.get(key).or_else(|| {
                    pipeline
                        .source_schema
                        .iter()
                        .find(|(n, _)| pipeline.resolve(n).as_deref() == Some(key.as_str()))
                        .map(|(_, c)| c)
                });
                if let Some(declared) = declared.filter(|d| !d.is_empty()) {
                    found.push((
                        declared.keys().map(|c| c.to_lowercase()).collect(),
                        format!("the source schema of {}", self.label(table)),
                    ));
                }
            }
        }
        if let Some(snapshot) = self.snapshot {
            let rows = snapshot
                .columns_of(table)
                .or_else(|| key.as_deref().and_then(|k| snapshot.columns_of(k)));
            if let Some(rows) = rows.filter(|r| !r.is_empty()) {
                found.push((
                    rows.iter().map(|c| c.column.to_lowercase()).collect(),
                    "the schema snapshot".into(),
                ));
            }
        }
        found
    }

    fn declared_scale(&self, table: &str, column: &str) -> Option<String> {
        let pipeline = self.pipeline?;
        let key = self.key(table)?;
        let docs = pipeline.column_docs.get(&key)?;
        let attributes = docs.get(column).or_else(|| {
            docs.iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(column))
                .map(|(_, a)| a)
        })?;
        attributes.get("scale").filter(|s| !s.is_empty()).cloned()
    }

    fn measure_key(
        &self,
        table: &str,
        columns: &[String],
        left: Option<&str>,
        pairs: &[(String, String)],
    ) -> String {
        let key = self.key(table);
        let full = key.clone().unwrap_or_else(|| {
            if table.matches('.').count() >= 2 {
                table.to_string()
            } else {
                format!("PROJECT.{table}")
            }
        });
        let names = columns.join(",");
        let keys = pairs
            .iter()
            .map(|(a, b)| {
                if a == b {
                    a.clone()
                } else {
                    format!("{a}={b}")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        let join_call = format!(
            "join_profile left={} right={} keys={keys} project=BILLING_PROJECT run=true",
            left.unwrap_or("BASE_TABLE"),
            self.label(table)
        );
        if self.surface == "mcp" {
            if columns.len() == 1 || pairs.is_empty() {
                return format!(
                    "profile_table table={} columns={names} project=BILLING_PROJECT (a dry run; add run=true to measure, then check_malloy again)",
                    self.label(table)
                );
            }
            return join_call;
        }
        let saved = if columns.len() == 1 || pairs.is_empty() {
            format!("save a profile of {full} for columns {names}")
        } else {
            join_call
        };
        format!("Use analysis::key_check to check {full} on {names}. To provide evidence for the next Malloy check, {saved}.")
    }
}

// ------------------------------------------------------------------------------ the checks

/// Check the Malloy files `(name, text)` against `evidence` (none: structural checks only).
pub fn check(
    files: &[(String, String)],
    evidence: &Evidence<'_>,
    load_import: Option<ImportLoader<'_>>,
) -> Report {
    let (models, order) = read_model(files, load_import);
    let mut findings: Vec<Finding> = Vec::new();
    let mut unknown: Vec<(String, String)> = Vec::new();
    for &file in &order {
        let model = &models.files[file];
        unknown.extend(
            model
                .unknown
                .iter()
                .map(|(w, r)| (format!("{}: {w}", model.name), r.clone())),
        );
        findings.extend(structural(&models, file));
    }
    findings.extend(cross_file_duplicates(&models, &order));
    let own = match (evidence.ratio_context, evidence.pipeline) {
        (None, Some(p)) => Some(crate::ratios::PipelineRatios::new(p)),
        _ => None,
    };
    let context: Option<&dyn kumosql_types::ratio_check::RatioContext> = match &own {
        Some(r) => Some(r),
        None => evidence.ratio_context,
    };
    let walker = context.map(kumosql_types::ratio_check::Walker::new);
    let mut checker = Checker {
        ev: evidence,
        models: &models,
        findings: &mut findings,
        unknown: &mut unknown,
        walker: walker.as_ref(),
    };
    for &file in &order {
        let visible = models.visible(file, &BTreeSet::new());
        for s in models.last_definitions(file) {
            checker.source(s, &visible);
        }
    }
    let rank = |s: &str| STATUSES.iter().position(|x| *x == s).unwrap_or(9);
    let check_rank = |c: &str| CHECKS.iter().position(|(x, _)| *x == c).unwrap_or(99);
    findings.sort_by_key(|f| {
        let (file, line) = f.at.rsplit_once(':').unwrap_or((&f.at, "0"));
        (
            rank(&f.status),
            check_rank(&f.check),
            file.to_string(),
            line.parse::<usize>().unwrap_or(0),
        )
    });
    let sources = order
        .iter()
        .map(|&f| models.last_definitions(f).len())
        .sum();
    let joins = order
        .iter()
        .flat_map(|&f| models.files[f].sources.iter())
        .map(|&s| models.sources[s].joins.len())
        .sum();
    let measures = order
        .iter()
        .flat_map(|&f| models.files[f].sources.iter())
        .map(|&s| {
            models.sources[s]
                .fields
                .iter()
                .filter(|f| f.kind == "measure")
                .count()
        })
        .sum();
    let mut seen = HashSet::new();
    unknown.retain(|u| seen.insert(u.clone()));
    Report {
        files: order
            .iter()
            .map(|&f| models.files[f].name.clone())
            .collect(),
        sources,
        joins,
        measures,
        findings,
        unknown,
        evidence: evidence.describe(),
    }
}

const BY_TEXT: &str = "contradicted by the model text";

fn exported_sources(models: &Models, order: &[usize]) -> BTreeMap<String, BTreeSet<String>> {
    let mut exported: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for &file in order {
        let model = &models.files[file];
        if model.exports.is_empty() {
            continue;
        }
        let visible = models.visible(file, &BTreeSet::new());
        for name in &model.exports {
            let target = visible.get(name).copied().or_else(|| {
                visible
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, &idx)| idx)
            });
            if let Some(src_idx) = target {
                exported
                    .entry(name.to_lowercase())
                    .or_default()
                    .insert(models.sources[src_idx].file.clone());
            }
        }
    }
    exported
}

/// Distinguish exported canonical sources from non-exported duplicate definitions across files.
fn cross_file_duplicates(models: &Models, order: &[usize]) -> Vec<Finding> {
    let exported = exported_sources(models, order);
    if exported.is_empty() {
        return Vec::new();
    }
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for &file in order {
        for s in models.last_definitions(file) {
            by_name
                .entry(models.sources[s].name.to_lowercase())
                .or_default()
                .push(s);
        }
    }
    let mut found = Vec::new();
    for (key, defs) in by_name {
        if defs.len() <= 1 {
            continue;
        }
        let Some(canonical_files) = exported.get(&key) else {
            continue;
        };
        if canonical_files.len() == 1 {
            let canonical = canonical_files.iter().next().expect("one");
            for s in defs {
                let source = &models.sources[s];
                if &source.file == canonical {
                    continue;
                }
                found.push(finding(
                    "duplicate_name",
                    UNCONFIRMED,
                    &source.name,
                    source.at(),
                    format!("source {} duplicates exported source in {canonical}", source.name),
                    format!(
                        "unconfirmed: {} is exported as canonical from {canonical}; {} defines a non-exported source of the same name",
                        source.name, source.file
                    ),
                    Some("Ignore comparison/scratch folders with malloy_ignore, or rename the duplicate source.".into()),
                ));
            }
        } else {
            for s in defs {
                let source = &models.sources[s];
                if !canonical_files.contains(&source.file) {
                    continue;
                }
                let others: Vec<&str> = canonical_files
                    .iter()
                    .filter(|f| *f != &source.file)
                    .map(String::as_str)
                    .collect();
                found.push(finding(
                    "duplicate_name",
                    UNCONFIRMED,
                    &source.name,
                    source.at(),
                    format!("source {} is exported from multiple files", source.name),
                    format!(
                        "unconfirmed: {} is exported from both {} and {}",
                        source.name,
                        source.file,
                        others.join(", ")
                    ),
                    Some("Export only one canonical definition, or rename one source.".into()),
                ));
            }
        }
    }
    found
}

fn structural(models: &Models, file: usize) -> Vec<Finding> {
    let model = &models.files[file];
    let mut found = Vec::new();
    let imported = models.imported_names(file);
    let unread_imports = model
        .imports
        .iter()
        .any(|spec| !model.imported.contains_key(spec));
    let at = |line: usize| format!("{}:{line}", model.name);

    let mut first: BTreeMap<String, usize> = BTreeMap::new();
    for (name, line) in &model.statements {
        if let Some(earlier) = first.get(name) {
            found.push(finding("duplicate_name", CONTRADICTED, name, at(*line), format!("source {name} is defined again"),
                format!("{BY_TEXT}: {name} is already defined on line {earlier}; Malloy rejects a second definition"),
                Some("Rename one of the sources.".into())));
        } else if let Some(other) = imported.get(name) {
            found.push(finding(
                "duplicate_name",
                CONTRADICTED,
                name,
                at(*line),
                format!("source {name} is also imported"),
                format!("{BY_TEXT}: {name} is already defined in {other}, which this file imports"),
                Some("Rename the source, or use the imported one.".into()),
            ));
        }
        first.entry(name.clone()).or_insert(*line);
    }

    let mut defined_at: BTreeMap<String, usize> = BTreeMap::new();
    for (name, line) in model.statements.iter().rev() {
        defined_at.insert(name.clone(), *line); // the first definition wins
    }
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut later: Vec<(usize, String, String, usize)> = Vec::new();
    for &s in &model.sources {
        let source = &models.sources[s];
        let mut uses: Vec<(String, String, usize)> = Vec::new();
        if source.base.0 == "source" {
            uses.push(("built on".into(), source.base.1.clone(), source.line));
        }
        for j in &source.joins {
            if let Some(target) = &j.source {
                uses.push((
                    format!("join_{} {} of", j.kind, j.name),
                    target.clone(),
                    j.line,
                ));
            }
        }
        for (how, target, line) in uses {
            if let Some(&def) = defined_at.get(&target) {
                edges
                    .entry(source.name.clone())
                    .or_default()
                    .insert(target.clone());
                if target == source.name || def >= source.line {
                    later.push((s, how, target, line));
                }
                continue;
            }
            if imported.contains_key(&target) || model.queries.contains(&target) || unread_imports {
                continue;
            }
            found.push(finding("undefined_source", CONTRADICTED, &source.name, at(line), format!("{how} {target}"),
                format!("{BY_TEXT}: no source named {target} is defined in this file or the files it imports"),
                Some(format!("Define {target} before {}, import the file that defines it, or fix the name.", source.name))));
        }
    }
    for (head, _view, line) in &model.runs {
        match defined_at.get(head) {
            Some(&def) if def > *line => found.push(finding("undefined_source", CONTRADICTED, head, at(*line),
                format!("run on {head} before it is defined"),
                format!("{BY_TEXT}: {head} is defined only later, on line {def}; Malloy reads a file from the top"),
                Some(format!("Move the run below {head}.")))),
            None if !imported.contains_key(head) && !model.queries.contains(head) && !unread_imports => {
                found.push(finding("undefined_source", CONTRADICTED, head, at(*line), format!("run on {head}"),
                    format!("{BY_TEXT}: no source or query named {head} is defined in this file or the files it imports"),
                    Some("Fix the source name.".into())))
            }
            _ => {}
        }
    }
    let mut group: HashMap<String, usize> = HashMap::new();
    for (n, cycle) in cycles(&edges).into_iter().enumerate() {
        for name in &cycle {
            group.insert(name.clone(), n);
        }
        let name = cycle
            .iter()
            .min_by_key(|c| defined_at.get(*c).copied().unwrap_or(0))
            .cloned()
            .unwrap_or_default();
        let ring = if cycle.len() > 1 {
            let mut parts = cycle.clone();
            parts.push(cycle[0].clone());
            parts.join(" -> ")
        } else {
            format!("{name} -> {name}")
        };
        let what = if cycle.len() == 1 {
            format!("{name} joins or extends itself")
        } else {
            format!("cycle {ring}")
        };
        found.push(finding("join_cycle", CONTRADICTED, &name, at(defined_at.get(&name).copied().unwrap_or(0)), what,
            format!("{BY_TEXT}: a source can only use sources defined before it, so {ring} can never all be defined"),
            Some("Break the cycle: join from one side only, or build the second source on a source defined earlier.".into())));
    }
    for (s, how, target, line) in later {
        let source = &models.sources[s];
        let same_group =
            group.contains_key(&source.name) && group.get(&source.name) == group.get(&target);
        if target != source.name && !same_group {
            found.push(finding("undefined_source", CONTRADICTED, &source.name, at(line),
                format!("{how} {target}, before {target} is defined"),
                format!("{BY_TEXT}: {target} is defined only later, on line {}; Malloy reads a file from the top", defined_at[&target]),
                Some(format!("Move {target} above {}.", source.name))));
        }
    }
    let visible = models.visible(file, &BTreeSet::new());
    let usable = |name: &str, line: usize| {
        imported.contains_key(name) || defined_at.get(name).is_some_and(|d| *d < line)
    };
    for &s in &model.sources {
        found.extend(source_structure(models, file, s, &visible, &usable));
    }
    for (head, view, line) in &model.runs {
        if let (Some(&target), Some(view)) = (visible.get(head), view) {
            if !models.views(target).contains(view) && !models.unreadable(target) {
                found.push(finding(
                    "undefined_field",
                    CONTRADICTED,
                    head,
                    at(*line),
                    format!("run: {head} -> {view}"),
                    format!("{BY_TEXT}: {head} has no view named {view}"),
                    Some(format!(
                        "Name one of the views of {head}, or define {view}."
                    )),
                ));
            }
        }
    }
    found
}

/// Strongly connected components with a cycle, members sorted.
fn cycles(edges: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    struct State<'e> {
        edges: &'e BTreeMap<String, BTreeSet<String>>,
        index: HashMap<String, usize>,
        low: HashMap<String, usize>,
        stack: Vec<String>,
        on: HashSet<String>,
        found: Vec<Vec<String>>,
        counter: usize,
    }
    fn visit(state: &mut State<'_>, node: &str) {
        state.index.insert(node.to_string(), state.counter);
        state.low.insert(node.to_string(), state.counter);
        state.counter += 1;
        state.stack.push(node.to_string());
        state.on.insert(node.to_string());
        let next: Vec<String> = state
            .edges
            .get(node)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        for n in next {
            if !state.index.contains_key(&n) {
                visit(state, &n);
                let low = state.low[node].min(state.low[&n]);
                state.low.insert(node.to_string(), low);
            } else if state.on.contains(&n) {
                let low = state.low[node].min(state.index[&n]);
                state.low.insert(node.to_string(), low);
            }
        }
        if state.low[node] == state.index[node] {
            let mut group = Vec::new();
            while let Some(item) = state.stack.pop() {
                state.on.remove(&item);
                let done = item == node;
                group.push(item);
                if done {
                    break;
                }
            }
            let selfloop = state.edges.get(node).is_some_and(|e| e.contains(node));
            if group.len() > 1 || selfloop {
                group.sort();
                state.found.push(group);
            }
        }
    }
    let mut state = State {
        edges,
        index: HashMap::new(),
        low: HashMap::new(),
        stack: Vec::new(),
        on: HashSet::new(),
        found: Vec::new(),
        counter: 0,
    };
    for node in edges.keys() {
        if !state.index.contains_key(node) {
            visit(&mut state, node);
        }
    }
    state.found
}

fn words(source: &Source, kind: &str) -> Option<BTreeSet<String>> {
    let items: Vec<&Field> = source.fields.iter().filter(|f| f.kind == kind).collect();
    if items.is_empty() {
        return None;
    }
    Some(
        items
            .iter()
            .flat_map(|f| f.tokens.iter())
            .filter(|t| t.kind == "word")
            .map(|t| t.text.clone())
            .collect(),
    )
}

/// `(new name, old name)` of each `rename: new is old` of the source. Malloy applies them to the
/// fields and columns the source starts from, before its own definitions, so the old name is free
/// for a field of its own.
fn renames(source: &Source) -> Vec<(String, String)> {
    source
        .fields
        .iter()
        .filter(|f| f.kind == "rename")
        .filter_map(|f| {
            let new = f.name.clone()?;
            let old = f.tokens.iter().find(|t| t.kind == "word")?.text.clone();
            Some((new, old))
        })
        .collect()
}

/// The inherited names the source still has: those its `accept:`/`except:` keep, less the ones its
/// `rename:` moves away (the new names are its own fields).
fn available(source: &Source, names: &BTreeSet<String>) -> BTreeSet<String> {
    let accepted = words(source, "accept");
    let excepted = words(source, "except").unwrap_or_default();
    let renamed: BTreeSet<String> = renames(source).into_iter().map(|(_, old)| old).collect();
    names
        .iter()
        .filter(|n| {
            !excepted.contains(*n)
                && !renamed.contains(*n)
                && accepted.as_ref().is_none_or(|a| a.contains(*n))
        })
        .cloned()
        .collect()
}

fn field_names(models: &Models, index: usize) -> BTreeSet<String> {
    let chain = models.chain(index);
    let mut names: BTreeSet<String> = BTreeSet::new();
    let last = *chain.last().expect("chain");
    for &i in chain.iter().rev() {
        let s = &models.sources[i];
        if i != last {
            names = available(s, &names);
        }
        for item in &s.fields {
            if let Some(n) = &item.name {
                if NAMED.contains(&item.kind.as_str()) || item.kind == "rename" {
                    names.insert(n.clone());
                }
            }
        }
    }
    names
}

fn with_text(join: &Join) -> String {
    let text = join
        .condition
        .iter()
        .take(3)
        .map(|t| t.text.clone())
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        "?".into()
    } else {
        text
    }
}

fn label_starts(tokens: &[Token], j: usize) -> bool {
    tokens[j].kind == "word"
        && tokens.get(j + 1).is_some_and(|t| t.is(":"))
        && !tokens.get(j + 2).is_some_and(|t| t.is(":"))
}

/// The items of `label:` (at any depth of a view) that are one bare name, as `(name, line)`.
fn label_words(tokens: &[Token], label: &str) -> Vec<(String, usize)> {
    let depths = reader::depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let mut found = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        if !(token.kind == "word" && token.text == label && label_starts(tokens, i)) {
            continue;
        }
        let level = depths[i];
        let mut item: Vec<&Token> = Vec::new();
        let mut j = i + 2;
        while j <= tokens.len() {
            let end = j == tokens.len()
                || depths[j] < level
                || (depths[j] == level && label_starts(tokens, j));
            let split_here = !end
                && depths[j] == level
                && (tokens[j].is(",") || (!item.is_empty() && reader::starts_line(tokens, j)));
            if end || split_here {
                if item.len() == 1
                    && item[0].kind == "word"
                    && !reader::WORDS.contains(&item[0].text.to_lowercase().as_str())
                {
                    found.push((item[0].text.clone(), item[0].line));
                }
                item.clear();
                if end {
                    break;
                }
                if tokens[j].is(",") {
                    j += 1;
                    continue;
                }
            }
            item.push(&tokens[j]);
            j += 1;
        }
    }
    found
}

fn view_base(tokens: &[Token]) -> Option<String> {
    let first = tokens.first()?;
    (first.kind == "word"
        && (tokens.len() == 1 || tokens[1].is("+"))
        && !reader::WORDS.contains(&first.text.to_lowercase().as_str()))
    .then(|| first.text.clone())
}

fn source_structure(
    models: &Models,
    file: usize,
    index: usize,
    visible: &BTreeMap<String, usize>,
    usable: &dyn Fn(&str, usize) -> bool,
) -> Vec<Finding> {
    let model = &models.files[file];
    let source = &models.sources[index];
    let at = |line: usize| format!("{}:{line}", model.name);
    let mut found = Vec::new();
    let mut seen: BTreeMap<String, (String, usize)> = BTreeMap::new();
    // a rename's new name is a field of the source like a definition's (its old name is free:
    // see `available`), so two of them, or one and a definition, are a duplicate
    for item in &source.fields {
        let Some(name) = &item.name else { continue };
        if !NAMED.contains(&item.kind.as_str()) && item.kind != "rename" {
            continue;
        }
        if let Some((kind, line)) = seen.get(name) {
            found.push(finding("duplicate_name", CONTRADICTED, &source.name, at(item.line), format!("{} {name} is defined twice", item.kind),
                format!("{BY_TEXT}: {} already has a {kind} named {name} (line {line}); Malloy rejects a redefinition", source.name),
                Some("Rename one of them (a join takes an alias: join_one: other_name is source with key).".into())));
        } else {
            seen.insert(name.clone(), (item.kind.clone(), item.line));
        }
    }
    if let Some(parent) = source.parent {
        if !models.unreadable(parent) {
            let inherited = available(source, &field_names(models, parent));
            let p = &models.sources[parent];
            for (name, (kind, line)) in &seen {
                if inherited.contains(name) {
                    found.push(finding("duplicate_name", CONTRADICTED, &source.name, at(*line),
                        format!("{kind} {name} redefines a field of {}", p.name),
                        format!("{BY_TEXT}: {} ({}), which {} extends, already defines {name}; Malloy rejects a redefinition", p.name, p.at(), source.name),
                        Some(format!("Rename it, or remove the inherited one first with except: {name}."))));
                }
            }
        }
    }
    for join in &source.joins {
        if join.mode.as_deref() != Some("with") {
            continue;
        }
        if join.kind == "many" {
            found.push(finding("join_many_with", CONTRADICTED, &source.name, at(join.line), format!("join_many {} with {}", join.name, with_text(join)),
                format!("{BY_TEXT}: `with` matches one row by the joined source's primary_key, which a join_many cannot use"),
                Some(format!("Write join_many: {} on <this column> = {}.<its column>, or use join_one if it matches one row.", join.name, join.name))));
            continue;
        }
        if let Some(table) = &join.table {
            found.push(finding("join_without_key", CONTRADICTED, &source.name, at(join.line),
                format!("join_{} {} with ... over table('{table}')", join.kind, join.name),
                format!("{BY_TEXT}: a table joined inline has no primary_key, and `with` matches the key to the joined source's primary_key"),
                Some("Define a source for the table with a primary_key, or write the join with `on`.".into())));
            continue;
        }
        let target_name = join.source.clone().unwrap_or_default();
        let Some(&target) = visible.get(&target_name) else {
            continue;
        };
        if target == index || models.unreadable(target) || !usable(&target_name, join.line) {
            continue;
        }
        let t = &models.sources[target];
        if t.primary_key.is_none() {
            found.push(finding(
                "join_without_key",
                CONTRADICTED,
                &source.name,
                at(join.line),
                format!("join_{} {} with {}", join.kind, join.name, with_text(join)),
                format!(
                    "{BY_TEXT}: {} ({}) has no primary_key, which `with` needs",
                    t.name,
                    t.at()
                ),
                Some(format!(
                    "Add primary_key to {}, or write the join with `on`.",
                    t.name
                )),
            ));
        }
    }
    let (measures, views) = (models.measures(index), models.views(index));
    if !models.unreadable(index) {
        for item in &source.fields {
            if item.kind != "view" {
                continue;
            }
            let view_name = item.name.clone().unwrap_or_default();
            for (label, kind, known) in [
                ("aggregate", "measure", &measures),
                ("nest", "view", &views),
            ] {
                for (word, line) in label_words(&item.tokens, label) {
                    if !known.contains(&word) {
                        found.push(finding(
                            "undefined_field",
                            CONTRADICTED,
                            &source.name,
                            at(line),
                            format!("{label}: {word} in view {view_name}"),
                            format!("{BY_TEXT}: {} has no {kind} named {word}", source.name),
                            Some(format!("Fix the name, or define the {kind} {word}.")),
                        ));
                    }
                }
            }
            if let Some(base) = view_base(&item.tokens) {
                if !views.contains(&base) {
                    found.push(finding(
                        "undefined_field",
                        CONTRADICTED,
                        &source.name,
                        at(item.line),
                        format!("view {view_name} is {base} + ..."),
                        format!("{BY_TEXT}: {} has no view named {base}", source.name),
                        Some(format!("Fix the name, or define the view {base}.")),
                    ));
                }
            }
        }
    }
    found
}

// ------------------------------------------------------------------------------ against evidence

struct Checker<'c, 'e> {
    ev: &'c Evidence<'e>,
    models: &'c Models,
    findings: &'c mut Vec<Finding>,
    unknown: &'c mut Vec<(String, String)>,
    walker: Option<&'c kumosql_types::ratio_check::Walker<'c>>,
}

fn with_notes(why: String, notes: &[String]) -> String {
    match notes.first() {
        Some(note) => format!("{why}; {note}"),
        None => why,
    }
}

struct RatioFact {
    /// `aggregates`, `average`, `row`, `declared` or `name`.
    strength: String,
    words: String,
    numerator: Option<String>,
    denominator: Option<String>,
    scale: String,
    note: String,
    computed: String,
}

impl Checker<'_, '_> {
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        check: &str,
        status: &str,
        source: &str,
        at: String,
        what: String,
        why: String,
        next: Option<String>,
    ) {
        self.findings
            .push(finding(check, status, source, at, what, why, next));
    }

    fn source(&mut self, index: usize, visible: &BTreeMap<String, usize>) {
        let source = &self.models.sources[index];
        if source.table.is_none() {
            let chain = self.models.chain(index);
            let root = &self.models.sources[*chain.last().expect("chain")];
            let why = match root.base.0.as_str() {
                "unknown" => root.base.1.clone(),
                "source" => format!(
                    "it is built on {}, which is a query, is not defined, or is in a cycle",
                    root.base.1
                ),
                _ => "its table could not be read".into(),
            };
            self.unknown.push((
                format!("{} {}", source.at(), source.name),
                format!("{why}, so its key and columns are not checked"),
            ));
            return;
        }
        self.primary_key(index);
        let joins = self.models.all_joins(index);
        for join in source.joins.clone() {
            if join.kind == "one" {
                self.join_one(index, &join, visible);
            }
        }
        self.columns(index, visible, &joins);
        self.ratios(index, visible, &joins);
    }

    fn judge(
        &self,
        table: &str,
        columns: &[String],
        filtered: bool,
    ) -> (String, String, Vec<String>) {
        let wanted: BTreeSet<String> = columns.iter().map(|c| c.to_lowercase()).collect();
        let label = self.ev.label(table);
        let mut against: Vec<String> = Vec::new();
        let mut agree: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        for (keys, origin) in self.ev.grains(table) {
            let grain: BTreeSet<String> = keys.iter().map(|k| k.to_lowercase()).collect();
            if grain.is_empty() {
                agree.push(format!("{origin}: the table has a single row"));
            } else if grain == wanted {
                agree.push(origin);
            } else if grain.is_subset(&wanted) {
                agree.push(format!("{origin}, which ({}) contains", cols(columns)));
            } else if wanted.is_subset(&grain) {
                let extra = cols(keys.iter().filter(|k| !wanted.contains(&k.to_lowercase())));
                against.push(format!(
                    "{origin}: one row per ({}), so {} repeats wherever one {} has several {extra}",
                    cols(&keys),
                    cols(columns),
                    cols(columns)
                ));
            } else {
                notes.push(format!(
                    "the grain of {label} is ({}) by {origin}; ({}) is another set of columns that nothing shows unique",
                    cols(&keys),
                    cols(columns)
                ));
            }
        }
        let verdict = self.ev.measured(table, columns);
        let measured_unique = verdict.as_ref().is_some_and(|v| v.kind == "unique");
        if let Some(o) = &verdict {
            let date: String = o.generated_at.chars().take(10).collect();
            let said = format!(
                "the saved {} of {date}",
                if o.source == "join_profile" {
                    "join profile"
                } else {
                    "data profile"
                }
            );
            match o.kind.as_str() {
                "unique" => {
                    agree.push(format!("{said}: no repeats on ({}) in {} rows (a measurement, assumed to still hold)", cols(&o.columns), o.rows));
                    if o.null_rows > 0 {
                        notes.push(format!("{} rows have a null key in {said}", o.null_rows));
                    }
                }
                "repeats" => {
                    against.push(format!("{said}: ({}) has {}", cols(&o.columns), o.counts));
                    if o.null_rows > 0 {
                        notes.push(format!("{} rows have a null key in {said}", o.null_rows));
                    }
                }
                "wider" => notes.push(format!(
                    "measured only on the longer key ({}) on {date}, which says nothing about ({}) alone",
                    cols(&o.columns),
                    cols(columns)
                )),
                _ => {}
            }
        }
        if !against.is_empty() && filtered {
            notes.insert(0, format!("whole-table evidence ({}) does not decide a source that keeps only some rows (where:)", against[0]));
            against.clear();
        }
        if !against.is_empty()
            && measured_unique
            && !against.iter().any(|a| a.starts_with("the saved "))
        {
            return (
                UNCONFIRMED.into(),
                format!(
                    "unconfirmed: {}, but {}",
                    agree.last().expect("agree"),
                    against[0]
                ),
                notes,
            );
        }
        if !against.is_empty() {
            let mut why = format!("contradicted by {}", against[0]);
            if let Some(a) = agree.first() {
                why.push_str(&format!("; though {a}"));
            }
            return (CONTRADICTED.into(), why, notes);
        }
        if let Some(a) = agree.first() {
            return (CONFIRMED.into(), format!("confirmed by {a}"), notes);
        }
        if !notes.is_empty() {
            let first = notes.remove(0);
            return (UNCONFIRMED.into(), format!("unconfirmed: {first}"), notes);
        }
        (
            UNCONFIRMED.into(),
            format!(
                "unconfirmed: no grain evidence for {label} (no derived or declared grain, no saved measurement of ({}))",
                cols(columns)
            ),
            notes,
        )
    }

    fn primary_key(&mut self, index: usize) {
        let source = &self.models.sources[index];
        let Some(own) = source.own_key() else { return };
        let inherited = source
            .parent
            .and_then(|p| self.models.sources[p].primary_key.clone());
        if inherited.is_some_and(|i| i.eq_ignore_ascii_case(&own)) {
            return;
        }
        let table = source.table.clone().expect("checked");
        let key_cols: Vec<String> = if source.primary_key_columns.is_empty() {
            vec![own.clone()]
        } else {
            source.primary_key_columns.clone()
        };
        let unpacked = !(key_cols.len() == 1 && key_cols[0].eq_ignore_ascii_case(&own));
        let (status, why, notes) = self.judge(&table, &key_cols, self.models.filtered(index));
        let mut what = if unpacked {
            format!(
                "primary_key {own} ({}) of {}",
                cols(&key_cols),
                self.ev.label(&table)
            )
        } else {
            format!("primary_key {own} of {}", self.ev.label(&table))
        };
        if let Some(p) = source.parent {
            what.push_str(&format!(" (built on {})", self.models.sources[p].name));
        }
        let line = source
            .fields
            .iter()
            .find(|f| f.kind == "primary_key")
            .map(|f| f.line)
            .unwrap_or(source.line);
        let fix = match status.as_str() {
            CONTRADICTED => Some(format!(
                "Use the table's real key as primary_key, or reduce {} to one row per {own} before Malloy reads it; until then measures that cross a join can be wrong.",
                self.ev.label(&table)
            )),
            UNCONFIRMED => Some(self.ev.measure_key(&table, &key_cols, None, &[])),
            _ => None,
        };
        let (name, file) = (source.name.clone(), source.file.clone());
        self.add(
            "primary_key",
            &status,
            &name,
            format!("{file}:{line}"),
            what,
            with_notes(why, &notes),
            fix,
        );
    }

    fn join_one(&mut self, index: usize, join: &Join, visible: &BTreeMap<String, usize>) {
        let source = &self.models.sources[index];
        let target = join.source.as_ref().and_then(|s| visible.get(s)).copied();
        let table = join
            .table
            .clone()
            .or_else(|| target.and_then(|t| self.models.sources[t].table.clone()));
        let (name, file, source_table) = (
            source.name.clone(),
            source.file.clone(),
            source.table.clone(),
        );
        let Some(table) = table else {
            if join.unread.is_some() || target.is_some() {
                self.unknown.push((
                    format!("{file}:{} join_one {}", join.line, join.name),
                    "the joined table is not known, so whether the join fans out is not checked"
                        .into(),
                ));
            }
            return;
        };
        let (columns, pairs, filtered): (Vec<String>, Vec<(String, String)>, bool) = match join
            .mode
            .as_deref()
        {
            Some("with") => {
                let Some(t) = target else { return };
                let Some(key) = self.models.sources[t].primary_key.clone() else {
                    return;
                };
                let key_cols: Vec<String> = if self.models.sources[t].primary_key_columns.is_empty()
                {
                    vec![key.clone()]
                } else {
                    self.models.sources[t].primary_key_columns.clone()
                };
                let pairs = if key_cols.len() == 1 {
                    vec![(with_text(join), key_cols[0].clone())]
                } else {
                    Vec::new()
                };
                (key_cols, pairs, self.models.filtered(t))
            }
            Some("on") => match equalities(join) {
                (None, extra) => {
                    self.add("join_fan_out", UNCONFIRMED, &name, format!("{file}:{}", join.line), format!("join_one {} on ...", join.name),
                        format!("unconfirmed: the condition is not only column equalities ({extra}), so no key measurement decides it"),
                        Some("Check the join by hand, or write it as equalities of columns.".into()));
                    return;
                }
                (Some(pairs), extra) => {
                    let filtered =
                        target.is_some_and(|t| self.models.filtered(t)) || !extra.is_empty();
                    (
                        pairs.iter().map(|(_, b)| b.clone()).collect(),
                        pairs,
                        filtered,
                    )
                }
            },
            _ => return,
        };
        let (status, mut why, notes) = self.judge(&table, &columns, filtered);
        let what = format!(
            "join_one {} to {} on ({})",
            join.name,
            self.ev.label(&table),
            cols(&columns)
        );
        let fix = match status.as_str() {
            CONTRADICTED => {
                why.push_str(&format!(
                    "; Malloy expects at most one {} row per {name} row, so {name}'s measures count repeated rows",
                    join.name
                ));
                Some(format!(
                    "Use join_many for {}, or join a source that has one row per ({}).",
                    join.name,
                    cols(&columns)
                ))
            }
            UNCONFIRMED => Some(self.ev.measure_key(
                &table,
                &columns,
                source_table.as_deref().map(|t| self.ev.label(t)).as_deref(),
                &pairs,
            )),
            _ => None,
        };
        self.add(
            "join_fan_out",
            &status,
            &name,
            format!("{file}:{}", join.line),
            what,
            with_notes(why, &notes),
            fix,
        );
    }

    fn columns(
        &mut self,
        index: usize,
        visible: &BTreeMap<String, usize>,
        joins: &BTreeMap<String, Join>,
    ) {
        let source = self.models.sources[index].clone();
        let mut local = local_names(self.models, index);
        for item in &source.fields {
            if item.kind == "view" {
                local.extend(
                    label_words(&item.tokens, "aggregate")
                        .into_iter()
                        .map(|(w, _)| w),
                );
                local.extend(
                    label_words(&item.tokens, "nest")
                        .into_iter()
                        .map(|(w, _)| w),
                );
                local.extend(view_base(&item.tokens));
            }
        }
        let folded: HashSet<String> = local.iter().map(|n| n.to_lowercase()).collect();
        let mut own: BTreeMap<String, usize> = BTreeMap::new();
        let mut own_order: Vec<String> = Vec::new();
        let mut through: BTreeMap<(String, String), (String, usize)> = BTreeMap::new();
        for item in &source.fields {
            let tokens: Vec<Token> = if item.kind.starts_with("join_") {
                condition_tokens(&source, item)
            } else if matches!(item.kind.as_str(), "rename" | "accept" | "except") {
                item.tokens.clone()
            } else if matches!(item.kind.as_str(), "declare" | "timezone") {
                Vec::new()
            } else {
                item.tokens.clone()
            };
            for word in refs(&tokens) {
                if !folded.contains(&word.to_lowercase()) && !own.contains_key(&word) {
                    own.insert(word.clone(), item.line);
                    own_order.push(word);
                }
            }
            for (join_name, column, line) in paths(&tokens, joins) {
                let join = &joins[&join_name];
                let target = join.source.as_ref().and_then(|s| visible.get(s)).copied();
                if let Some(t) = target {
                    if local_names(self.models, t).contains(&column) {
                        continue;
                    }
                }
                let table = join
                    .table
                    .clone()
                    .or_else(|| target.and_then(|t| self.models.sources[t].table.clone()));
                if let Some(table) = table {
                    let skip = target.is_some_and(|t| {
                        self.models.unreadable(t) && self.models.sources[t].table.is_none()
                    });
                    if !skip {
                        through
                            .entry((table, column))
                            .or_insert((join_name.clone(), line));
                    }
                }
            }
        }
        self.fields_named_like_columns(index);
        let table = source.table.clone().expect("checked");
        let mut groups: Vec<(String, Vec<(String, usize)>)> = Vec::new();
        if !own.is_empty() {
            groups.push((
                table.clone(),
                own_order.iter().map(|w| (w.clone(), own[w])).collect(),
            ));
        }
        for ((t, column), (_, line)) in &through {
            match groups.iter_mut().find(|(g, _)| g == t) {
                Some((_, names)) => {
                    if !names.iter().any(|(n, _)| n == column) {
                        names.push((column.clone(), *line));
                    }
                }
                None => groups.push((t.clone(), vec![(column.clone(), *line)])),
            }
        }
        for (t, names) in groups {
            let lists = self.ev.columns(&t);
            let label = self.ev.label(&t);
            let line = names.iter().map(|(_, l)| *l).min().unwrap_or(source.line);
            let at = format!("{}:{line}", source.file);
            let plural = if names.len() != 1 { "s" } else { "" };
            if lists.is_empty() {
                let next = if self.ev.surface == "mcp" {
                    "Start the server with --schema-snapshot, or declare the table's columns with --source-schema."
                } else {
                    "Pass --schema-snapshot (INFORMATION_SCHEMA.COLUMNS exported once) or a --project that builds or declares the table with its columns."
                };
                self.add(
                    "missing_column",
                    UNCONFIRMED,
                    &source.name,
                    at,
                    format!("{} column{plural} of {label} not checked", names.len()),
                    format!("unconfirmed: no column list for {label}"),
                    Some(next.into()),
                );
                continue;
            }
            let mut missing: Vec<(String, usize, Vec<String>)> = Vec::new();
            for (name, l) in &names {
                let origins: Vec<String> = lists
                    .iter()
                    .filter(|(c, _)| !c.contains(&name.to_lowercase()))
                    .map(|(_, o)| o.clone())
                    .collect();
                if !origins.is_empty() {
                    missing.push((name.clone(), *l, origins));
                }
            }
            if missing.is_empty() {
                self.add(
                    "missing_column",
                    CONFIRMED,
                    &source.name,
                    at,
                    format!("{} column{plural} read from {label}", names.len()),
                    format!(
                        "confirmed by {}",
                        lists
                            .iter()
                            .map(|(_, o)| o.clone())
                            .collect::<Vec<_>>()
                            .join(" and ")
                    ),
                    None,
                );
                continue;
            }
            missing.sort_by_key(|(_, l, _)| *l);
            let mut origins: Vec<String> = missing
                .iter()
                .flat_map(|(_, _, o)| o.iter().cloned())
                .collect();
            origins.sort();
            origins.dedup();
            let present: Vec<&String> = lists
                .iter()
                .map(|(_, o)| o)
                .filter(|o| !origins.contains(o))
                .collect();
            let gone: Vec<&String> = missing.iter().map(|(n, _, _)| n).collect();
            let mut why = format!(
                "contradicted by {}: {} not among the columns of {label}",
                origins.join(" and "),
                clip(&cols(gone.iter().map(|s| s.as_str())), 120)
            );
            if let Some(p) = present.first() {
                why.push_str(&format!(
                    " (though {p} has {})",
                    if gone.len() > 1 { "them" } else { "it" }
                ));
            }
            self.add("missing_column", CONTRADICTED, &source.name, format!("{}:{}", source.file, missing[0].1),
                format!("{} of {} column{plural} read from {label} missing", gone.len(), names.len()), why,
                Some("Fix the name, define it as a dimension, or update the snapshot if the table changed.".into()));
        }
    }

    fn fields_named_like_columns(&mut self, index: usize) {
        let source = self.models.sources[index].clone();
        let table = source.table.clone().expect("checked");
        let lists = self.ev.columns(&table);
        if lists.is_empty() {
            return;
        }
        for item in &source.fields {
            let Some(name) = &item.name else { continue };
            let rename = item.kind == "rename";
            if !NAMED.contains(&item.kind.as_str()) && !rename {
                continue;
            }
            let hits: Vec<&String> = lists
                .iter()
                .filter(|(c, _)| columns_left(self.models, index, c).contains(&name.to_lowercase()))
                .map(|(_, o)| o)
                .collect();
            if let Some(hit) = hits.first() {
                if rename {
                    self.add("duplicate_name", CONTRADICTED, &source.name, format!("{}:{}", source.file, item.line),
                        format!("rename onto {name}, which is a column"),
                        format!("contradicted by {hit}: {} has a column {name}, and Malloy rejects a rename onto a name the source already has", self.ev.label(&table)),
                        Some(format!("Pick another name, or remove the column first with except: {name}.")));
                    continue;
                }
                self.add("duplicate_name", CONTRADICTED, &source.name, format!("{}:{}", source.file, item.line),
                    format!("{} {name} has the name of a column", item.kind),
                    format!("contradicted by {hit}: {} has a column {name}, and Malloy rejects a field that redefines a column", self.ev.label(&table)),
                    Some(format!("Rename the {}, or remove the column first with except: {name}.", item.kind)));
            }
        }
    }

    fn ratios(
        &mut self,
        index: usize,
        visible: &BTreeMap<String, usize>,
        joins: &BTreeMap<String, Join>,
    ) {
        let fields = self.models.sources[index].fields.clone();
        for item in &fields {
            if item.kind != "measure" {
                continue;
            }
            for (function, path) in aggregates(&item.tokens) {
                self.ratio(index, item, &function, &path, visible, joins);
            }
        }
    }

    fn ratio(
        &mut self,
        index: usize,
        item: &Field,
        function: &str,
        path: &[String],
        visible: &BTreeMap<String, usize>,
        joins: &BTreeMap<String, Join>,
    ) {
        let source = &self.models.sources[index];
        let column = path.last().expect("a path").clone();
        let (owner, table) = match path.len() {
            1 => (Some(index), source.table.clone()),
            2 => {
                let Some(join) = joins.get(&path[0]) else {
                    return;
                };
                let owner = join.source.as_ref().and_then(|s| visible.get(s)).copied();
                let table = join
                    .table
                    .clone()
                    .or_else(|| owner.and_then(|o| self.models.sources[o].table.clone()));
                (owner, table)
            }
            _ => return,
        };
        let qualifier = if path.len() == 2 {
            format!("{}.", path[0])
        } else {
            String::new()
        };
        let measure = item.name.clone().unwrap_or_default();
        let what = if function != "avg" {
            format!("measure {measure} is {column}.{function}()")
        } else {
            format!("measure {measure} averages {column}")
        };
        let at = format!("{}:{}", source.file, item.line);
        let source_name = source.name.clone();
        let defined = owner
            .and_then(|o| self.models.field_of(o, &column))
            .cloned();
        let fact = if let Some(defined) = defined {
            if defined.kind != "dimension" {
                return;
            }
            let Some((written, numerator, denominator, scale)) = malloy_ratio(&defined.tokens)
            else {
                return;
            };
            Some(RatioFact {
                strength: "row".into(),
                words: format!(
                    "the model, which defines {column} as {}",
                    clip(&written, 60)
                ),
                numerator: numerator.map(|n| format!("{qualifier}{n}")),
                denominator: denominator.map(|d| format!("{qualifier}{d}")),
                scale,
                note: String::new(),
                computed: String::new(),
            })
        } else {
            table.and_then(|t| self.ratio_fact(&t, &column, &qualifier, &measure, &at))
        };
        if let Some(fact) = fact {
            self.ratio_finding(&source_name, &measure, function, fact, at, what);
        }
    }

    fn ratio_lineage(
        &self,
        table: &str,
        column: &str,
    ) -> (
        Option<kumosql_types::ratio_check::ColumnRatio>,
        String,
        String,
    ) {
        let (Some(pipeline), Some(walker)) = (self.ev.pipeline, self.walker) else {
            return (
                None,
                "no project, so no lineage to follow (the ratio check)".into(),
                String::new(),
            );
        };
        let Some(key) = self.ev.key(table) else {
            return (
                None,
                format!("{table} is not in the project, so its lineage is not followed"),
                String::new(),
            );
        };
        if !pipeline.models.contains_key(&key) {
            return (None, format!("the project does not build {}, and lineage does not recognise a ratio stored in a table", self.ev.label(table)), String::new());
        }
        use kumosql_types::ratio_check::{column_ratio, ColumnRatioResult};
        match column_ratio(walker, &key, column) {
            ColumnRatioResult::Ratio(found) => (Some(*found), String::new(), String::new()),
            ColumnRatioResult::Unknown(reason) => (
                None,
                format!("the ratio check could not follow {column}: {reason}"),
                reason,
            ),
            ColumnRatioResult::NotARatio => (
                None,
                format!("the ratio check finds no division computing {column} in the project"),
                String::new(),
            ),
        }
    }

    fn ratio_fact(
        &mut self,
        table: &str,
        column: &str,
        qualifier: &str,
        measure: &str,
        at: &str,
    ) -> Option<RatioFact> {
        let (found, note, unknown) = self.ratio_lineage(table, column);
        if let Some(found) = found {
            let ratio = &found.ratio;
            let computed = if ratio.kind == "average" {
                format!("an average, {}", ratio.written)
            } else {
                ratio.written.clone()
            };
            let key = self.ev.key(table);
            let name = key.clone().unwrap_or_else(|| table.to_string());
            let name = name.split('.').next_back().unwrap_or(&name).to_string();
            let ratio_name = if ratio.column.is_empty() {
                column.to_string()
            } else {
                ratio.column.clone()
            };
            let words = if key.as_deref() == Some(ratio.model.as_str()) && ratio.scope.is_empty() {
                format!("the lineage of model {name}, which computes {ratio_name} as {computed}")
            } else {
                format!(
                    "the lineage of model {name}: {} computes {ratio_name} as {computed}",
                    found.place()
                )
            };
            let strength = if ratio.kind == "average" {
                "average"
            } else if found.per_row {
                "row"
            } else {
                "aggregates"
            };
            return Some(RatioFact {
                strength: strength.into(),
                words,
                numerator: found.numerator.as_ref().map(|n| format!("{qualifier}{n}")),
                denominator: found
                    .denominator
                    .as_ref()
                    .map(|d| format!("{qualifier}{d}")),
                scale: found.scale.iter().map(|f| format!(" {f}")).collect(),
                note: String::new(),
                computed: format!(
                    "{} computes {ratio_name} as {}",
                    found.place(),
                    clip(&ratio.written, 80)
                ),
            });
        }
        if let Some(scale) = self.ev.declared_scale(table, column) {
            return Some(RatioFact {
                strength: "declared".into(),
                words: format!("--column-attributes, which declares {column} on the scale {scale}"),
                numerator: None,
                denominator: None,
                scale: String::new(),
                note,
                computed: String::new(),
            });
        }
        if ratio_name_re().is_match(column) {
            return Some(RatioFact {
                strength: "name".into(),
                words: format!("the name {column}, which suggests a ratio"),
                numerator: None,
                denominator: None,
                scale: String::new(),
                note,
                computed: String::new(),
            });
        }
        if !unknown.is_empty() {
            self.unknown.push((
                format!("{at} measure {measure}"),
                format!("whether {column} is a ratio: {}", clip(&unknown, 120)),
            ));
        }
        None
    }

    fn ratio_finding(
        &mut self,
        source: &str,
        measure: &str,
        function: &str,
        fact: RatioFact,
        at: String,
        what: String,
    ) {
        let strength = fact.strength.as_str();
        let mut fix = match (&fact.numerator, &fact.denominator) {
            (Some(n), Some(d)) => format!(
                "Divide the sums instead: measure: {measure} is {n}.sum() / {d}.sum(){}.",
                fact.scale
            ),
            _ => {
                let missing = [
                    ("numerator", &fact.numerator),
                    ("denominator", &fact.denominator),
                ]
                .iter()
                .filter(|(_, f)| f.is_none())
                .map(|(p, _)| *p)
                .collect::<Vec<_>>()
                .join(" and ");
                let mut text = format!(
                    "Sum the numerator and the denominator and divide: measure: {measure} is {}.sum() / {}.sum(){}",
                    fact.numerator.clone().unwrap_or_else(|| "NUMERATOR".into()),
                    fact.denominator.clone().unwrap_or_else(|| "DENOMINATOR".into()),
                    fact.scale
                );
                if fact.computed.is_empty() {
                    text.push('.');
                } else {
                    text.push_str(&format!(
                        "; {}, and no column of its table holds the {missing}.",
                        fact.computed
                    ));
                }
                text
            }
        };
        if strength == "row" {
            fix.push_str(&format!(" (If the division converts a unit, such as an exchange rate, {function}() is right.)"));
        }
        if strength == "aggregates"
            || strength == "average"
            || (strength == "declared" && function == "sum")
        {
            let why = if function == "sum" {
                if strength == "average" {
                    "a sum of averages is not a total"
                } else {
                    "a sum of ratios is not a ratio of the totals"
                }
            } else if strength == "average" {
                "an average of averages weighs every row the same, whatever the number of values behind it"
            } else {
                "each row's ratio is already an aggregate, and avg() weighs every row the same, so it is not the ratio over the rows it covers"
            };
            self.add(
                "ratio_measure",
                CONTRADICTED,
                source,
                at,
                what,
                format!("contradicted by {}: {why}", fact.words),
                Some(clip(&fix, 300)),
            );
            return;
        }
        let effect = if strength == "row" {
            if function == "sum" {
                "a sum of per-row ratios is not a ratio, unless the division converts a unit, such as an exchange rate"
            } else {
                "avg() of a per-row ratio is right only if every row should count the same"
            }
        } else if function == "sum" {
            "if it is one, a sum of ratios is not a ratio"
        } else {
            "avg() of a ratio is right only if every row should count the same"
        };
        let mut why = format!("unconfirmed: {}; {effect}", fact.words);
        if !fact.note.is_empty() {
            why.push_str(&format!(" ({})", fact.note));
        }
        self.add(
            "ratio_measure",
            UNCONFIRMED,
            source,
            at,
            what,
            why,
            Some(clip(&fix, 300)),
        );
    }
}

// ------------------------------------------------------------------------------ token helpers

fn text_of(tokens: &[Token]) -> String {
    let mut out = String::new();
    for t in tokens {
        let text = if t.kind == "string" {
            format!("'{}'", t.text)
        } else {
            t.text.clone()
        };
        let last = out.chars().last();
        let after_word = (t.kind == "word" || t.kind == "string")
            && last.is_some_and(|c| c.is_alphanumeric() || "_')".contains(c));
        let before_operator =
            t.kind == "punct" && "=<>+-*/".contains(t.text.as_str()) && !out.ends_with(' ');
        if !out.is_empty() && (after_word || before_operator) {
            out.push(' ');
        }
        out.push_str(&text);
        if t.kind == "punct" && "=<>+-*/,".contains(t.text.as_str()) {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `tokens` with `number` wherever an operand is missing (the reader drops number literals).
fn numbers_back(tokens: &[Token], number: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut expect = true;
    let mut prev: Option<&Token> = None;
    let placeholder = |line: usize| Token {
        kind: "word",
        text: number.to_string(),
        line,
        start: 0,
        end: 0,
    };
    for t in tokens {
        let punct = t.kind == "punct";
        let closes = punct && (t.text == ")" || t.text == ",");
        if expect
            && ((punct && "*/%".contains(t.text.as_str()))
                || (closes && !prev.is_some_and(|p| p.is("("))))
        {
            out.push(placeholder(t.line));
        }
        out.push(t.clone());
        if punct && "*/%+-(,=<>!&|".contains(t.text.as_str()) {
            expect = true;
        } else if !punct || t.text == ")" {
            expect = false;
        }
        prev = Some(t);
    }
    if expect {
        if let Some(last) = out.last() {
            let line = last.line;
            out.push(placeholder(line));
        }
    }
    out
}

fn divides(tokens: &[Token]) -> bool {
    let depths = reader::depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let lowest = depths.iter().copied().min().unwrap_or(0);
    tokens
        .iter()
        .zip(depths)
        .any(|(t, d)| t.is("/") && d == lowest)
}

/// `(written, numerator, denominator, scale)` when a Malloy dimension is a ratio by the rule of
/// [`kumosql_types::ratio_check::expression_ratio`]; text SQL cannot read falls back to a
/// top-level `/`.
fn malloy_ratio(tokens: &[Token]) -> Option<(String, Option<String>, Option<String>, String)> {
    let written = text_of(&numbers_back(tokens, "<number>"));
    let Ok(tree) = kumosql_sql::parse_expr(&text_of(&numbers_back(tokens, "1"))) else {
        return divides(tokens).then(|| (written, None, None, String::new()));
    };
    let (_op, numerator, denominator, scale) = kumosql_types::ratio_check::expression_ratio(&tree)?;
    let named = |s: String| field_path_re().is_match(&s).then_some(s);
    Some((
        written,
        named(numerator),
        named(denominator),
        if scale.is_empty() {
            String::new()
        } else {
            " times the dimension's constant factor".into()
        },
    ))
}

fn refs(tokens: &[Token]) -> Vec<String> {
    let kept: Vec<Token> = tokens
        .iter()
        .enumerate()
        .filter(|(i, t)| {
            !(t.kind == "word"
                && matches!(t.text.as_str(), "r" | "R" | "f" | "F")
                && tokens
                    .get(i + 1)
                    .is_some_and(|n| n.kind == "string" && n.start == t.end))
        })
        .map(|(_, t)| t.clone())
        .collect();
    reader::references(&kept)
        .into_iter()
        .filter(|w| !MORE_WORDS.contains(&w.to_lowercase().as_str()))
        .collect()
}

fn columns_left(models: &Models, index: usize, columns: &HashSet<String>) -> HashSet<String> {
    let mut left = columns.clone();
    for &i in models.chain(index).iter().rev() {
        let s = &models.sources[i];
        let accepted =
            words(s, "accept").map(|a| a.iter().map(|w| w.to_lowercase()).collect::<HashSet<_>>());
        let excepted: HashSet<String> = words(s, "except")
            .unwrap_or_default()
            .iter()
            .map(|w| w.to_lowercase())
            .collect();
        let renamed: HashSet<String> = renames(s)
            .into_iter()
            .map(|(_, old)| old.to_lowercase())
            .collect();
        left.retain(|c| {
            !excepted.contains(c)
                && !renamed.contains(c)
                && accepted.as_ref().is_none_or(|a| a.contains(c))
        });
    }
    left
}

fn local_names(models: &Models, index: usize) -> HashSet<String> {
    let mut names = HashSet::new();
    for i in models.chain(index) {
        let s = &models.sources[i];
        for item in &s.fields {
            if let Some(n) = &item.name {
                names.insert(n.clone());
            }
            for (k, t) in item.tokens.iter().enumerate() {
                if t.kind == "word" && item.tokens.get(k + 1).is_some_and(|n| n.is("is")) {
                    names.insert(t.text.clone());
                }
            }
        }
        names.extend(
            s.joins
                .iter()
                .filter(|j| !j.name.is_empty())
                .map(|j| j.name.clone()),
        );
    }
    names
}

fn condition_tokens(source: &Source, item: &Field) -> Vec<Token> {
    source
        .joins
        .iter()
        .find(|j| j.line == item.line && j.name == item.name.clone().unwrap_or_default())
        .map(|j| j.condition.clone())
        .unwrap_or_default()
}

/// `(join name, field, line)` for each `join.field` read through a join (not `join.count()`).
fn paths(tokens: &[Token], joins: &BTreeMap<String, Join>) -> Vec<(String, String, usize)> {
    let mut found = Vec::new();
    for i in 0..tokens.len().saturating_sub(2) {
        let (a, dot, b) = (&tokens[i], &tokens[i + 1], &tokens[i + 2]);
        if a.kind != "word" || !joins.contains_key(&a.text) || !dot.is(".") || b.kind != "word" {
            continue;
        }
        if i > 0 && tokens[i - 1].is(".") {
            continue;
        }
        if tokens.get(i + 3).is_some_and(|t| t.is("(")) {
            continue;
        }
        found.push((a.text.clone(), b.text.clone(), b.line));
    }
    found
}

fn path(tokens: &[&Token]) -> Option<Vec<String>> {
    if tokens.is_empty() || tokens.len().is_multiple_of(2) {
        return None;
    }
    let mut parts = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if i % 2 == 0 {
            if t.kind != "word" {
                return None;
            }
            parts.push(t.text.clone());
        } else if !t.is(".") {
            return None;
        }
    }
    Some(parts)
}

/// The `(this side, joined side)` column pairs of an `on` condition and a note about any other
/// conjunct, or `(None, why)`.
fn equalities(join: &Join) -> (Option<Vec<(String, String)>>, String) {
    let depths = reader::depths(&join.condition).unwrap_or_else(|| vec![0; join.condition.len()]);
    let mut conjuncts: Vec<Vec<&Token>> = vec![Vec::new()];
    for (t, d) in join.condition.iter().zip(depths) {
        if d == 0 && t.kind == "word" && t.text.eq_ignore_ascii_case("and") {
            conjuncts.push(Vec::new());
        } else {
            conjuncts.last_mut().expect("one").push(t);
        }
    }
    let mut pairs = Vec::new();
    let mut constants = Vec::new();
    for part in &conjuncts {
        let tokens_owned: Vec<Token> = part.iter().map(|t| (*t).clone()).collect();
        let words: Vec<&Token> = part
            .iter()
            .copied()
            .filter(|t| !t.is("(") && !t.is(")"))
            .collect();
        let equal: Vec<usize> = words
            .iter()
            .enumerate()
            .filter(|(_, t)| t.is("="))
            .map(|(i, _)| i)
            .collect();
        if equal.len() != 1 {
            return (None, clip(&text_of(&tokens_owned), 60));
        }
        let (left, right) = (path(&words[..equal[0]]), path(&words[equal[0] + 1..]));
        let is_mine = |side: &Option<Vec<String>>| {
            side.as_ref()
                .is_some_and(|s| s.len() == 2 && s[0] == join.name)
        };
        let mine: Vec<&Vec<String>> = [&left, &right]
            .into_iter()
            .filter(|s| is_mine(s))
            .map(|s| s.as_ref().expect("checked"))
            .collect();
        let other: Vec<&Vec<String>> = [&left, &right]
            .into_iter()
            .filter(|s| s.is_some() && !is_mine(s))
            .map(|s| s.as_ref().expect("checked"))
            .collect();
        if mine.len() == 1 && other.len() == 1 {
            pairs.push((other[0].join("."), mine[0][1].clone()));
        } else if mine.len() == 1 && (left.is_none() || right.is_none()) {
            constants.push(clip(&text_of(&tokens_owned), 40));
        } else {
            return (None, clip(&text_of(&tokens_owned), 60));
        }
    }
    if pairs.is_empty() {
        return (None, "no column equality".into());
    }
    (Some(pairs), constants.join(", "))
}

/// `(sum|avg, path)` for `path.sum()`, `path.avg()`, `sum(path)` and `avg(path)` in a measure.
fn aggregates(tokens: &[Token]) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        let function = t.text.to_lowercase();
        if t.kind != "word"
            || !(function == "sum" || function == "avg")
            || !tokens.get(i + 1).is_some_and(|n| n.is("("))
        {
            continue;
        }
        if i >= 2 && tokens[i - 1].is(".") && tokens.get(i + 2).is_some_and(|n| n.is(")")) {
            let mut parts: Vec<String> = Vec::new();
            let mut j = i as isize - 2;
            while j >= 0 && tokens[j as usize].kind == "word" {
                parts.insert(0, tokens[j as usize].text.clone());
                if j >= 1 && tokens[j as usize - 1].is(".") {
                    j -= 2;
                } else {
                    break;
                }
            }
            if !parts.is_empty() {
                found.push((function, parts));
            }
            continue;
        }
        if let Some(close) = (i + 2..tokens.len()).find(|&k| tokens[k].is(")")) {
            let inside: Vec<&Token> = tokens[i + 2..close].iter().collect();
            if let Some(p) = path(&inside) {
                found.push((function, p));
            }
        }
    }
    found
}

// ------------------------------------------------------------------------------ files

fn read_one(path: &Path) -> Result<String, MalloyInputError> {
    let meta = kumosql_core::fs_paths::metadata(path).map_err(|e| {
        MalloyInputError(format!(
            "cannot read {}: {e}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    if meta.len() > MAX_FILE {
        return Err(MalloyInputError(format!(
            "{} is over {} MB",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            MAX_FILE / 1_000_000
        )));
    }
    let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| {
        MalloyInputError(format!(
            "cannot read {}: {e}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    Ok(text.trim_start_matches('\u{feff}').to_string())
}

/// `(name, text)` of a `.malloy` file, or of every `.malloy` file under a folder.
pub fn read_files(path: &Path) -> Result<Vec<(String, String)>, MalloyInputError> {
    read_files_ignoring(path, &[])
}

/// [`read_files`], skipping paths matching any glob in `ignore`.
pub fn read_files_ignoring(
    path: &Path,
    ignore: &[String],
) -> Result<Vec<(String, String)>, MalloyInputError> {
    let patterns = reader::compile_ignore_globs(ignore).map_err(MalloyInputError)?;
    if path.is_file() {
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("malloy"))
        {
            return Err(MalloyInputError(format!(
                "{} is not a .malloy file",
                kumosql_core::fs_paths::display_path(path)
            )));
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Ok(vec![(name, read_one(path)?)]);
    }
    if !path.is_dir() {
        return Err(MalloyInputError(format!(
            "no such file or folder: {}",
            kumosql_core::fs_paths::display_path(path)
        )));
    }
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().is_file()
                && e.path()
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("malloy"))
        })
        .map(|e| e.path().to_path_buf())
        .filter(|p| {
            let rel = p
                .strip_prefix(path)
                .unwrap_or(p)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            !reader::path_matches_ignore(&rel, &patterns)
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(MalloyInputError(format!(
            "no .malloy files under {}",
            kumosql_core::fs_paths::display_path(path)
        )));
    }
    if files.len() > MAX_FILES {
        return Err(MalloyInputError(format!(
            "{} .malloy files under {}; at most {MAX_FILES} are checked at once (pass a narrower folder)",
            files.len(),
            kumosql_core::fs_paths::display_path(path)
        )));
    }
    files
        .iter()
        .map(|p| {
            let name = p
                .strip_prefix(path)
                .unwrap_or(p)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            Ok((name, read_one(p)?))
        })
        .collect()
}

/// Read an imported file relative to the importing one, only inside `root` and only `.malloy`.
pub fn import_loader(root: &Path) -> impl Fn(&str, &str) -> Option<(String, String)> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    move |importing: &str, spec: &str| {
        static URL: OnceLock<Regex> = OnceLock::new();
        let url = URL.get_or_init(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:").expect("valid"));
        if url.is_match(spec)
            || spec.starts_with(['/', '\\'])
            || spec.contains('\0')
            || Path::new(spec).is_absolute()
        {
            return None;
        }
        let base = Path::new(importing)
            .parent()
            .unwrap_or_else(|| Path::new(""));
        let target = root.join(base).join(spec).canonicalize().ok()?;
        if !target.starts_with(&root)
            || !target
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("malloy"))
            || !target.is_file()
        {
            return None;
        }
        let name = target
            .strip_prefix(&root)
            .ok()?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        read_one(&target).ok().map(|text| (name, text))
    }
}

/// Forward-slash path of `target` relative to `root`, when `target` lies inside `root`.
fn relative_inside(root: &Path, target: &Path) -> Option<String> {
    target.strip_prefix(root).ok().map(|rel| {
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    })
}

/// Resolve the canonical import boundary root for `path` and read its `.malloy` files named
/// relative to that root.
///
/// When `explicit_root` is given, it must be an existing directory that canonically encloses
/// `path`. When `None`, the root is `path` itself (for a folder) or `path.parent()` (for a file).
pub fn read_files_with_root(
    path: &Path,
    explicit_root: Option<&Path>,
) -> Result<(Vec<(String, String)>, PathBuf), MalloyInputError> {
    read_files_with_root_ignoring(path, explicit_root, &[])
}

/// Like [`read_files_with_root`], skipping files whose path (relative to the root) matches any
/// glob in `ignore`.
pub fn read_files_with_root_ignoring(
    path: &Path,
    explicit_root: Option<&Path>,
    ignore: &[String],
) -> Result<(Vec<(String, String)>, PathBuf), MalloyInputError> {
    let patterns = reader::compile_ignore_globs(ignore).map_err(MalloyInputError)?;
    let canon_path = path.canonicalize().map_err(|_| {
        MalloyInputError(format!(
            "no such file or folder: {}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    let canon_root = match explicit_root {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(MalloyInputError(format!(
                    "models root {} is not a directory",
                    kumosql_core::fs_paths::display_path(dir)
                )));
            }
            let r = dir.canonicalize().map_err(|_| {
                MalloyInputError(format!(
                    "cannot access models root {}",
                    kumosql_core::fs_paths::display_path(dir)
                ))
            })?;
            if !canon_path.starts_with(&r) {
                return Err(MalloyInputError(format!(
                    "{} is outside models root {}",
                    kumosql_core::fs_paths::display_path(path),
                    kumosql_core::fs_paths::display_path(dir)
                )));
            }
            r
        }
        None => {
            if canon_path.is_dir() {
                canon_path.clone()
            } else {
                canon_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default()
            }
        }
    };
    let raw = read_files_ignoring(path, if explicit_root.is_none() { ignore } else { &[] })?;
    if explicit_root.is_none() {
        return Ok((raw, canon_root));
    }
    let prefix = if canon_path.is_dir() {
        relative_inside(&canon_root, &canon_path).unwrap_or_default()
    } else {
        String::new()
    };
    let files: Vec<(String, String)> = raw
        .into_iter()
        .map(|(name, text)| {
            let rel = if canon_path.is_dir() {
                if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                }
            } else {
                relative_inside(&canon_root, &canon_path).unwrap_or(name)
            };
            (rel, text)
        })
        .filter(|(rel, _)| !reader::path_matches_ignore(rel, &patterns))
        .collect();
    if files.is_empty() {
        return Err(MalloyInputError(format!(
            "no .malloy files under {}",
            kumosql_core::fs_paths::display_path(path)
        )));
    }
    Ok((files, canon_root))
}

/// [`check`] the `.malloy` file or folder at `path`, following its imports inside it.
pub fn check_path(path: &Path, evidence: &Evidence<'_>) -> Result<Report, MalloyInputError> {
    check_path_with_root(path, None, evidence)
}

/// Like [`check_path`], bounding imports at `models_root` when provided.
pub fn check_path_with_root(
    path: &Path,
    models_root: Option<&Path>,
    evidence: &Evidence<'_>,
) -> Result<Report, MalloyInputError> {
    check_path_with_root_ignoring(path, models_root, &[], evidence)
}

/// Like [`check_path_with_root`], skipping files whose path matches any glob in `ignore`.
pub fn check_path_with_root_ignoring(
    path: &Path,
    models_root: Option<&Path>,
    ignore: &[String],
    evidence: &Evidence<'_>,
) -> Result<Report, MalloyInputError> {
    let (files, root) = read_files_with_root_ignoring(path, models_root, ignore)?;
    let loader = import_loader(&root);
    Ok(check(&files, evidence, Some(&loader)))
}
