//! Why lineage is incomplete, how each referenced table is produced, and where a trace may end.
//!
//! Three questions a caller asks before building a lineage table from a [`Pipeline`]:
//!
//! * **Why is this column incomplete?** [`IncompleteKind`] sorts every reason code the analysis
//!   gives (`unexpanded_star`, `opaque_view`, `temporary_table`, ...) into a small, stable set of
//!   kinds. [`ColumnTrace::incompleteness`] lists each gap of a trace with its kind, the column it
//!   is at and the raw reason.
//! * **What produces this table?** [`Pipeline::table_statuses`] gives every table the pipeline
//!   references a [`TableStatus`]: produced by a model or loaded job, a caller root, a declaration,
//!   an opaque view, or written by nothing loaded ([`TableStatusKind::NoWriterInWindow`]).
//! * **Where may a trace stop?** A [`RootSet`] names the tables lineage is meant to end at (raw
//!   landing tables, exact names or patterns such as `proj.raw.*`). [`Pipeline::trace_column_with`]
//!   stops at them and classifies every other end ([`SourceEnd`]), so a trace that reaches a root is
//!   complete and one that ends at a table nothing loaded writes says so.
//!
//! Everything here reads the loaded pipeline only. Nothing contacts BigQuery or runs SQL.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};

use crate::pipeline::{split_reference, Pipeline};
use crate::types::{ColumnRef, ColumnTrace};

// ------------------------------------------------------------------------ incompleteness kinds

/// The kind of gap that makes a column's lineage incomplete.
///
/// Each kind has a stable `snake_case` code ([`IncompleteKind::code`]); JSON output uses the code.
/// [`IncompleteKind::from_reason`] sorts any reason code into a kind. A code it does not know
/// becomes [`IncompleteKind::Other`] with the code kept, so new codes never fail.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IncompleteKind {
    /// The conditions that limit a model's rows could not be worked out (`filters_unknown`). The
    /// column's sources are known; which rows reach it is not.
    FiltersUnknown,
    /// A `SELECT *` over a table whose columns are not known (`unexpanded_star`).
    UnexpandedStar,
    /// The column is not among the columns known for its table (`unknown_column`).
    UnknownColumn,
    /// A column reference could not be matched to exactly one input (`unresolved_column`,
    /// `ambiguous_column`, `untraceable_source`, `nested_field`, ...).
    Unresolved,
    /// An `INSERT` without a column list into a table whose columns are not known
    /// (`insert_target_columns`).
    InsertColumnsUnknown,
    /// The value comes from a script's temporary table that could not be followed
    /// (`temporary_table`).
    TemporaryTable,
    /// The table was dropped (by the script that built it, or since); its lineage is kept but the
    /// table no longer exists.
    Dropped,
    /// A table the lineage reads does not exist in the schema snapshot (`source_table_missing`).
    SourceMissing,
    /// A view whose definition is not loaded, so what it reads is not seen (`opaque_view`).
    OpaqueView,
    /// The model's SQL could not be read (`unparsed_model`, `parse_error`, `no_query`, ...).
    UnparsedModel,
    /// A `CALL` whose procedure body was not inlined (`job_call_not_inlined`).
    CallNotInlined,
    /// `EXECUTE IMMEDIATE` text that is not known before the script runs.
    DynamicSql,
    /// A Dataform template expression that could not be resolved (`unresolved_template`,
    /// `template_columns`).
    Template,
    /// SQL whose columns are not traced: table functions, recursive CTEs, pipe syntax,
    /// `MATCH_RECOGNIZE`, functions with no SQL body, nesting past the depth limit.
    UnsupportedSql,
    /// Column tracing of the model was cut short by its time limit (`lineage_skipped`).
    TimeLimit,
    /// The trace ends at a table nothing loaded writes and the caller did not name as a root
    /// (`no_producer`, `job_writer_missing`): the job that builds it is outside the loaded history.
    NoProducer,
    /// More than one loaded writer builds the table and none was chosen
    /// (`job_writer_ambiguous`, `multiple_writers`).
    MultipleWriters,
    /// A known writer of the table could not be traced: the job history has no query text for it,
    /// its SQL does not show the write, or its lineage could not be worked out
    /// (`job_writer_untraced`, `no_query_text`, `not_found_in_sql`, `not_traced`).
    WritersUntraced,
    /// The model sits on a dependency cycle (`cycle`).
    Cycle,
    /// A reason code this version does not know, kept as written (its part before any `:`).
    Other(String),
}

/// Every kind with a fixed code, in the order of [`IncompleteKind`].
const KINDS: &[IncompleteKind] = &[
    IncompleteKind::FiltersUnknown,
    IncompleteKind::UnexpandedStar,
    IncompleteKind::UnknownColumn,
    IncompleteKind::Unresolved,
    IncompleteKind::InsertColumnsUnknown,
    IncompleteKind::TemporaryTable,
    IncompleteKind::Dropped,
    IncompleteKind::SourceMissing,
    IncompleteKind::OpaqueView,
    IncompleteKind::UnparsedModel,
    IncompleteKind::CallNotInlined,
    IncompleteKind::DynamicSql,
    IncompleteKind::Template,
    IncompleteKind::UnsupportedSql,
    IncompleteKind::TimeLimit,
    IncompleteKind::NoProducer,
    IncompleteKind::MultipleWriters,
    IncompleteKind::WritersUntraced,
    IncompleteKind::Cycle,
];

/// Known reason codes and the kind each one is. Codes are compared after lower-casing and turning
/// spaces and dashes into `_`, on the part before any `:`.
const REASON_KINDS: &[(&str, IncompleteKind)] = &[
    ("filters_unknown", IncompleteKind::FiltersUnknown),
    ("unexpanded_star", IncompleteKind::UnexpandedStar),
    ("unknown_column", IncompleteKind::UnknownColumn),
    ("not_written", IncompleteKind::UnknownColumn),
    ("unresolved_column", IncompleteKind::Unresolved),
    ("ambiguous_column", IncompleteKind::Unresolved),
    ("ambiguous_reference", IncompleteKind::Unresolved),
    ("untraceable_source", IncompleteKind::Unresolved),
    ("qualify_error", IncompleteKind::Unresolved),
    ("nested_field", IncompleteKind::Unresolved),
    ("unnest_element", IncompleteKind::Unresolved),
    (
        "pattern_variable_shadows_column",
        IncompleteKind::Unresolved,
    ),
    ("unknown_reads", IncompleteKind::Unresolved),
    (
        "insert_target_columns",
        IncompleteKind::InsertColumnsUnknown,
    ),
    ("temporary_table", IncompleteKind::TemporaryTable),
    ("dropped", IncompleteKind::Dropped),
    ("dropped_table", IncompleteKind::Dropped),
    ("dropped_in_script", IncompleteKind::Dropped),
    ("table_dropped", IncompleteKind::Dropped),
    ("source_table_missing", IncompleteKind::SourceMissing),
    ("source_missing", IncompleteKind::SourceMissing),
    ("table_missing", IncompleteKind::SourceMissing),
    ("opaque_view", IncompleteKind::OpaqueView),
    ("unparsed_model", IncompleteKind::UnparsedModel),
    ("unparsed", IncompleteKind::UnparsedModel),
    ("parse_error", IncompleteKind::UnparsedModel),
    ("unparsed_operation", IncompleteKind::UnparsedModel),
    ("no_query", IncompleteKind::UnparsedModel),
    ("skipped_statements", IncompleteKind::UnparsedModel),
    ("lineage_error", IncompleteKind::UnparsedModel),
    ("job_sql_unread", IncompleteKind::UnparsedModel),
    ("call_not_inlined", IncompleteKind::CallNotInlined),
    ("job_call_not_inlined", IncompleteKind::CallNotInlined),
    ("dynamic_sql", IncompleteKind::DynamicSql),
    ("dynamic_sql_text", IncompleteKind::DynamicSql),
    ("unresolved_template", IncompleteKind::Template),
    ("template_columns", IncompleteKind::Template),
    ("masked_expression", IncompleteKind::Template),
    ("table_function", IncompleteKind::UnsupportedSql),
    ("recursive_cte", IncompleteKind::UnsupportedSql),
    ("too_deep", IncompleteKind::UnsupportedSql),
    ("pipe_operator", IncompleteKind::UnsupportedSql),
    ("match_recognize", IncompleteKind::UnsupportedSql),
    ("match_recognize_partition", IncompleteKind::UnsupportedSql),
    ("udf_not_modeled", IncompleteKind::UnsupportedSql),
    ("unsupported_source", IncompleteKind::UnsupportedSql),
    ("set_operation_width", IncompleteKind::UnsupportedSql),
    ("by_name_set_operation", IncompleteKind::UnsupportedSql),
    ("lineage_skipped", IncompleteKind::TimeLimit),
    ("no_producer", IncompleteKind::NoProducer),
    ("no_writer", IncompleteKind::NoProducer),
    ("no_writer_in_window", IncompleteKind::NoProducer),
    ("job_writer_missing", IncompleteKind::NoProducer),
    ("prior_values", IncompleteKind::NoProducer),
    ("multiple_writers", IncompleteKind::MultipleWriters),
    ("writers_unresolved", IncompleteKind::MultipleWriters),
    ("job_writer_ambiguous", IncompleteKind::MultipleWriters),
    ("writers_untraced", IncompleteKind::WritersUntraced),
    ("writer_untraced", IncompleteKind::WritersUntraced),
    ("job_writer_untraced", IncompleteKind::WritersUntraced),
    ("no_query_text", IncompleteKind::WritersUntraced),
    ("not_found_in_sql", IncompleteKind::WritersUntraced),
    ("not_traced", IncompleteKind::WritersUntraced),
    ("sql_unread", IncompleteKind::UnparsedModel),
    (
        "insert_column_count_mismatch",
        IncompleteKind::InsertColumnsUnknown,
    ),
    ("job_destination_ambiguous", IncompleteKind::Unresolved),
    ("view_definition_unreadable", IncompleteKind::OpaqueView),
    ("cycle", IncompleteKind::Cycle),
];

/// Diagnostic codes that note something without being a gap. They stay
/// [`IncompleteKind::Other`] rather than being sorted by their words.
const NOT_GAPS: &[&str] = &[
    "job_writers_unioned",
    "job_sql_loaded",
    "project_model",
    "runs_folded",
    "script_summary",
    "external_tables",
];

impl IncompleteKind {
    /// Every kind with a fixed code (all but [`IncompleteKind::Other`]).
    pub fn all() -> &'static [IncompleteKind] {
        KINDS
    }

    /// The stable `snake_case` code (`other` for [`IncompleteKind::Other`]).
    pub fn code(&self) -> &str {
        match self {
            IncompleteKind::FiltersUnknown => "filters_unknown",
            IncompleteKind::UnexpandedStar => "unexpanded_star",
            IncompleteKind::UnknownColumn => "unknown_column",
            IncompleteKind::Unresolved => "unresolved",
            IncompleteKind::InsertColumnsUnknown => "insert_columns_unknown",
            IncompleteKind::TemporaryTable => "temporary_table",
            IncompleteKind::Dropped => "dropped",
            IncompleteKind::SourceMissing => "source_missing",
            IncompleteKind::OpaqueView => "opaque_view",
            IncompleteKind::UnparsedModel => "unparsed_model",
            IncompleteKind::CallNotInlined => "call_not_inlined",
            IncompleteKind::DynamicSql => "dynamic_sql",
            IncompleteKind::Template => "template",
            IncompleteKind::UnsupportedSql => "unsupported_sql",
            IncompleteKind::TimeLimit => "time_limit",
            IncompleteKind::NoProducer => "no_producer",
            IncompleteKind::MultipleWriters => "multiple_writers",
            IncompleteKind::WritersUntraced => "writers_untraced",
            IncompleteKind::Cycle => "cycle",
            IncompleteKind::Other(_) => "other",
        }
    }

    /// The kind a reason code is.
    ///
    /// Only the part before the first `:` counts (`nested_field: payload.x` is `nested_field`), and
    /// case, spaces and dashes are ignored (`dynamic SQL text` is `dynamic_sql_text`). A known code
    /// maps by the table in the docs; an unknown one is sorted by the words it contains (`dropped`,
    /// `missing`, `writer`, `star`, `temp`, ...), and failing that it is
    /// [`IncompleteKind::Other`] with the code kept. An empty reason is `Other("unknown")`.
    pub fn from_reason(reason: &str) -> IncompleteKind {
        let head = normalize_code(reason);
        if head.is_empty() {
            return IncompleteKind::Other("unknown".to_string());
        }
        if let Some((_, kind)) = REASON_KINDS.iter().find(|(code, _)| *code == head) {
            return kind.clone();
        }
        if let Some(kind) = KINDS.iter().find(|k| k.code() == head) {
            return kind.clone();
        }
        if NOT_GAPS.contains(&head.as_str()) {
            return IncompleteKind::Other(head);
        }
        let words: BTreeSet<&str> = head.split('_').filter(|w| !w.is_empty()).collect();
        let has = |options: &[&str]| options.iter().any(|w| words.contains(w));
        if has(&["filters", "filter"]) && has(&["unknown", "opaque"]) {
            IncompleteKind::FiltersUnknown
        } else if has(&["dropped", "drop"]) {
            IncompleteKind::Dropped
        } else if has(&["writer", "writers", "producer", "producers"]) {
            if has(&["ambiguous", "multiple", "multi", "many", "unresolved"]) {
                IncompleteKind::MultipleWriters
            } else if has(&["untraced", "traced", "unread"]) {
                IncompleteKind::WritersUntraced
            } else {
                IncompleteKind::NoProducer
            }
        } else if has(&["missing", "gone", "absent", "deleted"]) {
            IncompleteKind::SourceMissing
        } else if has(&["star", "wildcard"]) {
            IncompleteKind::UnexpandedStar
        } else if has(&["temp", "temporary"]) {
            IncompleteKind::TemporaryTable
        } else if has(&["opaque"]) && has(&["view", "views"]) {
            IncompleteKind::OpaqueView
        } else if has(&["dynamic", "immediate"]) {
            IncompleteKind::DynamicSql
        } else if has(&["call", "procedure"]) {
            IncompleteKind::CallNotInlined
        } else if has(&["template", "templates"]) {
            IncompleteKind::Template
        } else if has(&["parse", "unparsed", "unread"]) {
            IncompleteKind::UnparsedModel
        } else if has(&["ambiguous", "unresolved", "untraceable"]) {
            IncompleteKind::Unresolved
        } else if has(&["skipped", "timeout"]) {
            IncompleteKind::TimeLimit
        } else if has(&["cycle", "cyclic"]) {
            IncompleteKind::Cycle
        } else {
            IncompleteKind::Other(head)
        }
    }

    /// The kind a code from [`IncompleteKind::code`] names, or what [`IncompleteKind::from_reason`]
    /// makes of any other text.
    pub fn from_code(code: &str) -> IncompleteKind {
        Self::from_reason(code)
    }
}

impl fmt::Display for IncompleteKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IncompleteKind::Other(code) => write!(f, "other ({code})"),
            kind => f.write_str(kind.code()),
        }
    }
}

impl Serialize for IncompleteKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.code())
    }
}

impl<'de> Deserialize<'de> for IncompleteKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = String::deserialize(deserializer)?;
        Ok(IncompleteKind::from_code(&code))
    }
}

/// The part of a reason before any `:`, lower case, spaces and dashes as `_`.
fn normalize_code(reason: &str) -> String {
    let head = reason.split(':').next().unwrap_or(reason).trim();
    let mut out = String::with_capacity(head.len());
    for c in head.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if (c == '_' || c == ' ' || c == '-') && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// One gap of a [`ColumnTrace`]: what kind it is, where it is and the reason as the analysis gave
/// it.
///
/// `at` is the column the gap is at: a column whose inputs are unknown, a column the trace ended
/// on without reaching a root, or (for [`IncompleteKind::FiltersUnknown`]) the column of the trace
/// in the model whose filters are unknown. `model` is the table key of `at`. `job_id` names the
/// scheduled job that built `at` when it was loaded from one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Incompleteness {
    pub kind: IncompleteKind,
    pub at: ColumnRef,
    /// The reason code as the analysis gave it (`unexpanded_star`, `no_producer`, ...).
    pub reason: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

impl Incompleteness {
    /// JSON row `{kind, reason, node, column[, field][, job_id]}`.
    pub fn to_json(&self) -> Value {
        let mut row = self.at.to_row();
        row["kind"] = json!(self.kind.code());
        row["reason"] = json!(self.reason);
        if let Some(job) = &self.job_id {
            row["job_id"] = json!(job);
        }
        row
    }
}

// ------------------------------------------------------------------------ roots

/// The tables a caller says lineage is meant to end at: raw landing tables, external feeds,
/// anything whose producer is outside the pipeline on purpose.
///
/// Each entry is an exact table (`proj.raw.orders`) or a pattern where `*` matches any run of
/// characters (dots included) and `?` matches one: `proj.*` is every table of a project,
/// `proj.raw.*` every table of a dataset, `proj.raw_*.*` every table of the datasets that start
/// with `raw_`. Matching ignores case and backticks, and reads `project:dataset.table` as
/// `project.dataset.table`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSet {
    patterns: Vec<String>,
}

impl RootSet {
    /// An empty set: no table is a root.
    pub fn new() -> Self {
        RootSet::default()
    }

    /// A set of the given tables and patterns.
    pub fn from_patterns<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut set = RootSet::new();
        for p in patterns {
            set.add(p);
        }
        set
    }

    /// Add a table or pattern (an empty one is ignored).
    pub fn add(&mut self, pattern: impl AsRef<str>) -> &mut Self {
        let p = normalize_table(pattern.as_ref());
        if !p.is_empty() && !self.patterns.contains(&p) {
            self.patterns.push(p);
        }
        self
    }

    /// The set with one more table or pattern.
    pub fn with(mut self, pattern: impl AsRef<str>) -> Self {
        self.add(pattern);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// The entries as added, normalized (lower case, no backticks).
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Whether `table` is a root.
    pub fn matches(&self, table: &str) -> bool {
        self.matching_pattern(table).is_some()
    }

    /// The first entry that matches `table`.
    pub fn matching_pattern(&self, table: &str) -> Option<&str> {
        let name = normalize_table(table);
        self.patterns
            .iter()
            .find(|p| glob_match(p.as_bytes(), name.as_bytes()))
            .map(String::as_str)
    }
}

impl<S: AsRef<str>> FromIterator<S> for RootSet {
    fn from_iter<I: IntoIterator<Item = S>>(iter: I) -> Self {
        RootSet::from_patterns(iter)
    }
}

fn normalize_table(name: &str) -> String {
    name.trim()
        .replace('`', "")
        .replacen(':', ".", 1)
        .to_lowercase()
}

/// `*` any run of characters, `?` one character, everything else literal.
fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// Options of [`Pipeline::trace_column_with`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TraceOptions {
    /// Tables where the trace stops: a column of a root is an end, never expanded or unknown.
    pub roots: RootSet,
}

impl TraceOptions {
    /// Options with no roots: every end is classified, and an end nothing loaded writes is a gap.
    pub fn new() -> Self {
        TraceOptions::default()
    }

    /// The options with these roots.
    pub fn with_roots(mut self, roots: RootSet) -> Self {
        self.roots = roots;
        self
    }
}

// ------------------------------------------------------------------------ trace ends

/// How a column a trace ended on ends: the table has no model to trace further.
///
/// [`Pipeline::trace_column_with`] records one per column of [`ColumnTrace::sources`] in
/// [`ColumnTrace::ends`]. `Root` and `Declared` are complete ends; the others are gaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceEnd {
    /// The table is in the caller's [`RootSet`].
    Root,
    /// The project declares the table (a Dataform declaration or a schema file), and no loaded
    /// job history says its writer is missing.
    Declared,
    /// Nothing loaded writes the table and it is neither a root nor declared: whatever builds it
    /// is outside the loaded jobs (for job history, outside the time window it covers).
    NoProducer,
    /// Several loaded writers build the table and none was chosen, so lineage stops here.
    MultipleWriters,
    /// Loaded jobs write the table, but none of their writes could be traced.
    WritersUntraced,
    /// The table was dropped.
    Dropped,
    /// The table is absent from the schema snapshot.
    Missing,
    /// The column's values predate the loaded history: loaded jobs only change rows already in
    /// the table (`UPDATE`, `DELETE`, `MERGE` without `INSERT`) and none of them sets this column,
    /// or a writer sets it from its own earlier value. The table itself is traced; what wrote
    /// these values ran before the history.
    PriorValues,
}

impl SourceEnd {
    /// Whether the trace may end here and still be complete.
    pub fn is_complete(self) -> bool {
        matches!(self, SourceEnd::Root | SourceEnd::Declared)
    }

    /// The `snake_case` code of the end.
    pub fn code(self) -> &'static str {
        match self {
            SourceEnd::Root => "root",
            SourceEnd::Declared => "declared",
            SourceEnd::NoProducer => "no_producer",
            SourceEnd::MultipleWriters => "multiple_writers",
            SourceEnd::WritersUntraced => "writers_untraced",
            SourceEnd::Dropped => "dropped",
            SourceEnd::Missing => "source_table_missing",
            SourceEnd::PriorValues => "prior_values",
        }
    }

    /// The incompleteness kind of an end that is a gap.
    pub fn kind(self) -> Option<IncompleteKind> {
        match self {
            SourceEnd::Root | SourceEnd::Declared => None,
            SourceEnd::NoProducer => Some(IncompleteKind::NoProducer),
            SourceEnd::MultipleWriters => Some(IncompleteKind::MultipleWriters),
            SourceEnd::WritersUntraced => Some(IncompleteKind::WritersUntraced),
            SourceEnd::Dropped => Some(IncompleteKind::Dropped),
            SourceEnd::Missing => Some(IncompleteKind::SourceMissing),
            SourceEnd::PriorValues => Some(IncompleteKind::NoProducer),
        }
    }
}

// ------------------------------------------------------------------------ ColumnTrace

impl ColumnTrace {
    /// Every gap of the trace, each with its kind, the column it is at and the reason.
    ///
    /// In order: the columns whose inputs are unknown ([`ColumnTrace::unknown`]), the ends that are
    /// not complete ([`ColumnTrace::ends`], filled by [`Pipeline::trace_column_with`]), then one
    /// [`IncompleteKind::FiltersUnknown`] per model whose row filters could not be worked out
    /// (skipped for a model whose only column on the path is already unknown). An empty list means
    /// the trace is complete and every filter on the way is known.
    pub fn incompleteness(&self) -> Vec<Incompleteness> {
        let job_of = |at: &ColumnRef| {
            self.hops
                .iter()
                .find(|h| &h.column == at)
                .and_then(|h| h.job_id.clone())
        };
        let mut out: Vec<Incompleteness> = Vec::new();
        for (at, reason) in &self.unknown {
            out.push(Incompleteness {
                kind: IncompleteKind::from_reason(reason),
                at: at.clone(),
                reason: reason.clone(),
                model: at.table.clone(),
                job_id: job_of(at),
            });
        }
        for (at, end) in &self.ends {
            if let Some(kind) = end.kind() {
                out.push(Incompleteness {
                    kind,
                    at: at.clone(),
                    reason: end.code().to_string(),
                    model: at.table.clone(),
                    job_id: None,
                });
            }
        }
        for model in &self.filters_unknown {
            let hop = self.hops.iter().find(|h| {
                &h.model == model
                    && h.filters_unknown
                    && h.status != crate::types::LineageStatus::Unknown
            });
            if let Some(hop) = hop {
                out.push(Incompleteness {
                    kind: IncompleteKind::FiltersUnknown,
                    at: hop.column.clone(),
                    reason: "filters_unknown".to_string(),
                    model: model.clone(),
                    job_id: hop.job_id.clone(),
                });
            }
        }
        out
    }

    /// The distinct kinds of [`ColumnTrace::incompleteness`].
    pub fn incomplete_kinds(&self) -> BTreeSet<IncompleteKind> {
        self.incompleteness().into_iter().map(|g| g.kind).collect()
    }

    /// The tables of the caller's roots the trace ended at.
    pub fn roots_reached(&self) -> BTreeSet<String> {
        self.ends
            .iter()
            .filter(|(_, end)| *end == SourceEnd::Root)
            .map(|(c, _)| c.table.clone())
            .collect()
    }
}

/// `kinds` (codes) and `reasons` (raw reasons) of a list of gaps, each sorted and distinct.
pub(crate) fn kinds_and_reasons(gaps: &[Incompleteness]) -> (Vec<String>, Vec<String>) {
    let kinds: BTreeSet<&str> = gaps.iter().map(|g| g.kind.code()).collect();
    let reasons: BTreeSet<&str> = gaps.iter().map(|g| g.reason.as_str()).collect();
    (
        kinds.into_iter().map(str::to_string).collect(),
        reasons.into_iter().map(str::to_string).collect(),
    )
}

// ------------------------------------------------------------------------ table status

/// What a table is, as far as the loaded pipeline can tell. See [`TableStatus`].
///
/// When more than one applies the first in this order wins: `Root`, `Dropped`, `Temporary`, `Produced`,
/// `Missing`, `WritersUntraced`, `MultipleWriters`, `OpaqueView`, `Declared`, `NoWriterInWindow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableStatusKind {
    /// In the caller's [`RootSet`]: lineage is meant to end here.
    Root,
    /// Written by a model or loaded job, then dropped. Its lineage is kept.
    Dropped,
    /// A script's temporary table ([`crate::TableLifecycle::Temporary`]): its script builds it,
    /// and it is gone when the script ends. Its lineage is kept.
    Temporary,
    /// A model or a loaded job step writes values into it and its lineage is traced;
    /// [`TableStatus::writers`] says which. A job that only removes rows (`DELETE`) does not make
    /// a table produced.
    Produced,
    /// Referenced but absent from the warehouse schema snapshot.
    Missing,
    /// Loaded jobs write it, but none of their writes could be traced (no query text, unread SQL,
    /// ...). [`TableStatus::writers`] lists them with the reason.
    WritersUntraced,
    /// Several loaded writers build it and none was chosen.
    MultipleWriters,
    /// A view whose definition is not loaded.
    OpaqueView,
    /// Declared by the project (a Dataform declaration or a schema file), written by nothing
    /// loaded.
    Declared,
    /// Referenced, but nothing loaded writes it, and it is neither a root nor declared. For job
    /// history: no job in the loaded time window wrote it.
    NoWriterInWindow,
}

impl TableStatusKind {
    /// The `snake_case` code.
    pub fn code(self) -> &'static str {
        match self {
            TableStatusKind::Root => "root",
            TableStatusKind::Dropped => "dropped",
            TableStatusKind::Temporary => "temporary",
            TableStatusKind::Produced => "produced",
            TableStatusKind::Missing => "missing",
            TableStatusKind::WritersUntraced => "writers_untraced",
            TableStatusKind::MultipleWriters => "multiple_writers",
            TableStatusKind::OpaqueView => "opaque_view",
            TableStatusKind::Declared => "declared",
            TableStatusKind::NoWriterInWindow => "no_writer_in_window",
        }
    }
}

/// One writer of a table: the model that builds it, a model whose statements write it, or one
/// loaded scheduled-job writer of it (see [`crate::Pipeline::table_writers`] for the full detail
/// of job writers).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TableProducer {
    /// The writing model's key (the table itself when the model builds it, or for a job writer).
    pub model: String,
    /// The scheduled job ([`crate::Model::job_id`], or the job writer's latest run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The job's step that writes the table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// What the statement is (`create_table`, `insert`, `merge`, ...), for a job writer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_kind: Option<String>,
    /// The end time of the job writer's latest run, when the history gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_end_time: Option<String>,
    /// Whether this writer's lineage is part of the table's.
    pub traced: bool,
    /// Why an untraced writer is not part of it ([`crate::WriterGap`] code, `no_query_text`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<String>,
}

impl TableProducer {
    /// Whether this writer is traced and writes values into the table's columns: not a job that
    /// only removes rows (`DELETE`), which is traced as row scope.
    pub fn writes_values(&self) -> bool {
        self.traced && self.statement_kind.as_deref() != Some("delete")
    }
}

/// How one table a pipeline references is produced: every table gets either lineage (writers)
/// or an explicit reason it has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableStatus {
    pub kind: TableStatusKind,
    /// The models and job writers that write it, traced or not (empty when nothing loaded does).
    pub writers: Vec<TableProducer>,
    /// The models that read it.
    pub readers: BTreeSet<String>,
    /// It matches the caller's roots (then `kind` is `Root`, and `writers` still lists writers).
    pub root: bool,
    /// The project declares it.
    pub declared: bool,
    /// Codes of what decided its status (`job_writer_missing`, `job_writer_ambiguous`,
    /// `source_table_missing`, ...).
    pub notes: Vec<String>,
}

impl TableStatus {
    /// Whether some loaded model or job writer writes it and is traced, so its columns have
    /// lineage.
    pub fn has_writer(&self) -> bool {
        self.writers.iter().any(TableProducer::writes_values)
    }

    /// JSON row `{table, status, writers, readers[, root][, declared][, notes]}`.
    pub fn to_json(&self, table: &str) -> Value {
        let mut row = json!({
            "table": table,
            "status": self.kind.code(),
            "writers": self.writers,
            "readers": self.readers,
        });
        if self.root {
            row["root"] = json!(true);
        }
        if self.declared {
            row["declared"] = json!(true);
        }
        if !self.notes.is_empty() {
            row["notes"] = json!(self.notes);
        }
        row
    }
}

/// What the pipeline says about a table that bears on its status, by table: diagnostics on it,
/// the snapshot's missing tables and job writers none of which were traced.
#[derive(Debug, Default)]
pub(crate) struct EndSignals {
    by_table: BTreeMap<String, BTreeSet<IncompleteKind>>,
    codes: BTreeMap<String, BTreeSet<String>>,
}

impl EndSignals {
    fn of(pipeline: &Pipeline) -> Self {
        let mut out = EndSignals::default();
        for d in pipeline.all_diagnostics() {
            let kind = IncompleteKind::from_reason(&d.code);
            if matches!(
                kind,
                IncompleteKind::Dropped
                    | IncompleteKind::SourceMissing
                    | IncompleteKind::MultipleWriters
                    | IncompleteKind::WritersUntraced
                    | IncompleteKind::NoProducer
            ) && !d.model.is_empty()
            {
                out.note(&d.model, kind, &d.code);
            }
        }
        for tables in pipeline.missing_source_tables().values() {
            for table in tables {
                out.note(table, IncompleteKind::SourceMissing, "source_table_missing");
            }
        }
        for (key, model) in &pipeline.models {
            if model.lifecycle == crate::types::TableLifecycle::Dropped {
                out.note(key, IncompleteKind::Dropped, "dropped");
            }
        }
        for (table, found) in &pipeline.job_writers {
            if found.kept_model.is_none() && found.writers.is_empty() && !found.untraced.is_empty()
            {
                out.note(
                    table,
                    IncompleteKind::WritersUntraced,
                    "job_writer_untraced",
                );
            }
        }
        out
    }

    fn note(&mut self, table: &str, kind: IncompleteKind, code: &str) {
        self.by_table
            .entry(table.to_string())
            .or_default()
            .insert(kind);
        self.codes
            .entry(table.to_string())
            .or_default()
            .insert(code.to_string());
    }

    fn has(&self, table: &str, kind: IncompleteKind) -> bool {
        self.by_table.get(table).is_some_and(|k| k.contains(&kind))
    }
}

/// Classifies where a rooted trace ends; built once per trace or report.
pub(crate) struct EndClassifier<'a> {
    pipeline: &'a Pipeline,
    roots: &'a RootSet,
    signals: EndSignals,
}

impl<'a> EndClassifier<'a> {
    pub(crate) fn new(pipeline: &'a Pipeline, roots: &'a RootSet) -> Self {
        EndClassifier {
            pipeline,
            roots,
            signals: EndSignals::of(pipeline),
        }
    }

    /// Whether the table is one of the caller's roots.
    pub(crate) fn is_root(&self, table: &str) -> bool {
        is_root(self.pipeline, self.roots, table)
    }

    /// How a trace ending on a column of `table` (a table with no model) ends.
    pub(crate) fn end(&self, table: &str) -> SourceEnd {
        if self.is_root(table) {
            SourceEnd::Root
        } else if self.signals.has(table, IncompleteKind::Dropped) {
            SourceEnd::Dropped
        } else if self.signals.has(table, IncompleteKind::SourceMissing) {
            SourceEnd::Missing
        } else if self.signals.has(table, IncompleteKind::WritersUntraced) {
            SourceEnd::WritersUntraced
        } else if self.signals.has(table, IncompleteKind::MultipleWriters) {
            SourceEnd::MultipleWriters
        } else if self.signals.has(table, IncompleteKind::NoProducer) {
            SourceEnd::NoProducer
        } else if self.pipeline.sources.contains_key(table) {
            SourceEnd::Declared
        } else {
            SourceEnd::NoProducer
        }
    }
}

/// Whether `table` (a key, or a name with fewer parts) matches the roots, qualified with the
/// pipeline's default project and dataset when it has fewer than three parts.
fn is_root(pipeline: &Pipeline, roots: &RootSet, table: &str) -> bool {
    if roots.is_empty() {
        return false;
    }
    if roots.matches(table) {
        return true;
    }
    let parts = split_reference(table);
    let qualified = match parts.len() {
        2 if !pipeline.default_project.is_empty() => {
            format!("{}.{}", pipeline.default_project, parts.join("."))
        }
        1 if !pipeline.default_project.is_empty() && !pipeline.default_dataset.is_empty() => {
            format!(
                "{}.{}.{}",
                pipeline.default_project, pipeline.default_dataset, parts[0]
            )
        }
        _ => parts.join("."),
    };
    roots.matches(&qualified)
}

impl Pipeline {
    /// Trace a column back like [`Pipeline::trace_column`], stopping at the caller's roots and
    /// saying how every end ends.
    ///
    /// A column of a table in `options.roots` is an end ([`SourceEnd::Root`]): it is not traced
    /// further and never unknown, even when the table is a model or an opaque view. The asked
    /// column itself is always traced. Every column in [`ColumnTrace::sources`] gets an entry in
    /// [`ColumnTrace::ends`]; an end that is not a root and not declared is a gap
    /// ([`SourceEnd::NoProducer`], ...), so [`ColumnTrace::complete`] is false for it. With no roots,
    /// only declared sources are complete ends.
    pub fn trace_column_with(&self, column: &ColumnRef, options: &TraceOptions) -> ColumnTrace {
        let ends = EndClassifier::new(self, &options.roots);
        self.trace_column_inner(column, Some(&ends))
    }

    /// Lineage rows like [`Pipeline::lineage_report`], with each row's `complete`, `kinds` and
    /// `reasons` from [`Pipeline::trace_column_with`], and `roots_reached` (tables) when the trace
    /// reached a root.
    pub fn lineage_report_with(&self, options: &TraceOptions) -> Vec<Value> {
        let ends = EndClassifier::new(self, &options.roots);
        self.lineage_rows(|r| self.trace_column_inner(r, Some(&ends)))
    }

    /// The status of every table the pipeline references: each model that builds a table, each
    /// declared source, each table a model reads or a statement writes, and each table loaded jobs
    /// write, by key (or by name as read when it has no key).
    ///
    /// A table some model or traced job writer writes is [`TableStatusKind::Produced`] with its
    /// writers; one with no traced writer says why it has no lineage (a root, a declaration, an
    /// opaque view, untraced job writers, or [`TableStatusKind::NoWriterInWindow`]). Diagnostics
    /// on a table with a code that [`IncompleteKind::from_reason`] sorts as `dropped`,
    /// `source_missing`, `writers_untraced`, `multiple_writers` or `no_producer` set those
    /// statuses, as do the warehouse snapshot's missing tables
    /// ([`Pipeline::missing_source_tables`]).
    pub fn table_statuses(&self, roots: &RootSet) -> BTreeMap<String, TableStatus> {
        let reads = self.table_reads();
        let writes = self.table_writes();
        let signals = EndSignals::of(self);

        let mut tables: BTreeSet<String> = BTreeSet::new();
        tables.extend(
            self.models
                .iter()
                .filter(|(_, m)| m.builds_a_table() || m.job_id.is_some())
                .map(|(k, _)| k.clone()),
        );
        tables.extend(self.sources.keys().cloned());
        tables.extend(self.job_writers.keys().cloned());
        for read in reads.values() {
            tables.extend(read.iter().cloned());
        }
        for written in writes.values() {
            tables.extend(written.iter().cloned());
        }
        for table in signals.by_table.keys() {
            if self.sources.contains_key(table) || reads.values().any(|r| r.contains(table)) {
                tables.insert(table.clone());
            }
        }

        let mut readers: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (model, read) in &reads {
            for table in read {
                if table != model {
                    readers
                        .entry(table.as_str())
                        .or_default()
                        .insert(model.clone());
                }
            }
        }
        let mut writers: BTreeMap<String, BTreeSet<TableProducer>> = BTreeMap::new();
        for report in self.all_table_writers() {
            let entry = writers.entry(report.table.clone()).or_default();
            if let Some(model) = &report.kept_model {
                entry.insert(model_producer(self, model));
            }
            for traced in &report.writers {
                let w = &traced.writer;
                entry.insert(TableProducer {
                    model: report.table.clone(),
                    job_id: Some(w.job_id.clone()),
                    step: Some(w.step),
                    statement_kind: Some(w.statement_kind.clone()).filter(|k| !k.is_empty()),
                    last_end_time: w.last_end_time.clone(),
                    traced: true,
                    gap: None,
                });
            }
            for gap in &report.untraced {
                if gap.reason == crate::writers::WriterGap::ProjectModel {
                    continue;
                }
                entry.insert(TableProducer {
                    model: report.table.clone(),
                    job_id: Some(gap.job_id.clone()),
                    step: gap.step,
                    statement_kind: gap.statement_kind.clone(),
                    last_end_time: gap.last_end_time.clone(),
                    traced: false,
                    gap: Some(gap.reason.as_str().to_string()),
                });
            }
        }
        for (key, model) in &self.models {
            if (model.builds_a_table() || model.job_id.is_some())
                && !self.job_writers.contains_key(key)
            {
                writers
                    .entry(key.clone())
                    .or_default()
                    .insert(model_producer(self, key));
            }
        }
        for (model, written) in &writes {
            for table in written {
                if !self.job_writers.contains_key(table) {
                    writers
                        .entry(table.clone())
                        .or_default()
                        .insert(model_producer(self, model));
                }
            }
        }

        let mut out = BTreeMap::new();
        for table in tables {
            let found: Vec<TableProducer> = writers
                .remove(&table)
                .map(|w| w.into_iter().collect())
                .unwrap_or_default();
            let root = is_root(self, roots, &table);
            let declared = self.sources.contains_key(&table);
            let kind = if root {
                TableStatusKind::Root
            } else if signals.has(&table, IncompleteKind::Dropped) {
                TableStatusKind::Dropped
            } else if self
                .models
                .get(&table)
                .is_some_and(|m| m.lifecycle == crate::types::TableLifecycle::Temporary)
            {
                TableStatusKind::Temporary
            } else if found.iter().any(TableProducer::writes_values) {
                TableStatusKind::Produced
            } else if signals.has(&table, IncompleteKind::SourceMissing) {
                TableStatusKind::Missing
            } else if found.iter().any(|w| !w.traced)
                || signals.has(&table, IncompleteKind::WritersUntraced)
            {
                TableStatusKind::WritersUntraced
            } else if signals.has(&table, IncompleteKind::MultipleWriters) {
                TableStatusKind::MultipleWriters
            } else if crate::view_definitions::is_opaque_view(self, &table) {
                TableStatusKind::OpaqueView
            } else if declared && !signals.has(&table, IncompleteKind::NoProducer) {
                TableStatusKind::Declared
            } else {
                TableStatusKind::NoWriterInWindow
            };
            let notes = signals
                .codes
                .get(&table)
                .map(|c| c.iter().cloned().collect())
                .unwrap_or_default();
            let status = TableStatus {
                kind,
                writers: found,
                readers: readers.remove(table.as_str()).unwrap_or_default(),
                root,
                declared,
                notes,
            };
            out.insert(table, status);
        }
        out
    }
}

/// A model as a traced writer, with the job it was loaded from.
fn model_producer(pipeline: &Pipeline, key: &str) -> TableProducer {
    let m = pipeline.models.get(key);
    TableProducer {
        model: key.to_string(),
        job_id: m.and_then(|m| m.job_id.clone()),
        step: m.and_then(|m| m.job_step),
        statement_kind: None,
        last_end_time: None,
        traced: true,
        gap: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip() {
        for kind in IncompleteKind::all() {
            assert_eq!(&IncompleteKind::from_code(kind.code()), kind, "{kind}");
            let json = serde_json::to_value(kind).unwrap();
            assert_eq!(json, json!(kind.code()));
            let back: IncompleteKind = serde_json::from_value(json).unwrap();
            assert_eq!(&back, kind);
        }
    }

    #[test]
    fn unknown_codes_fall_into_a_bucket_or_other() {
        use IncompleteKind::*;
        let cases = [
            ("table_dropped_in_script", Dropped),
            ("source_gone", SourceMissing),
            ("writer_missing_in_window", NoProducer),
            ("ambiguous_writers", MultipleWriters),
            ("star_not_expanded", UnexpandedStar),
            ("temp_table_unresolved", TemporaryTable),
            ("Dynamic SQL text", DynamicSql),
            ("nested_field: payload.x", Unresolved),
            ("something new", Other("something_new".into())),
            ("", Other("unknown".into())),
            ("   :  ", Other("unknown".into())),
        ];
        for (reason, kind) in cases {
            assert_eq!(IncompleteKind::from_reason(reason), kind, "{reason}");
        }
    }

    #[test]
    fn globs_match_tables() {
        let roots = RootSet::from_patterns(["proj.raw.*", "`other:ds.Exact`", "lake.*", "x?y.d.t"]);
        assert!(roots.matches("proj.raw.orders"));
        assert!(roots.matches("PROJ.RAW.orders"));
        assert!(!roots.matches("proj.rawish.orders"));
        assert!(!roots.matches("proj.staging.orders"));
        assert!(roots.matches("other.ds.exact"));
        assert!(!roots.matches("other.ds.exact2"));
        assert!(roots.matches("lake.a.b"));
        assert!(roots.matches("xzy.d.t"));
        assert!(!roots.matches("xy.d.t"));
        assert!(!RootSet::new().matches("proj.raw.orders"));
        assert_eq!(roots.matching_pattern("lake.a.b"), Some("lake.*"));
    }
}
