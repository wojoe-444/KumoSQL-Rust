//! The decision of the nondeterminism gate, over a summary of what a query or statement runs.
//! `gate_lower` builds the summary from parsed SQL and the schema, and renders the [`Note`]s
//! this module returns. `smt::nondeterminism_with_keys` (the query gate, VP-03.O1) and
//! `statement_premises::{statement_nondeterminism, header_nondeterminism}` (the statement gate,
//! VP-06.O1 and VP-05) report what [`query_gate`], [`gate`] and [`header_gate`] decide.
//!
//! The summary keeps every source of nondeterminism the gate reads as an explicit item: the
//! function calls (by name, with their window), system variables, sampling, table functions, the
//! row picks and row orders with the tie analysis's report on each, the column defaults a
//! statement writes, the relations it reads (with the view bodies the schema records) and the
//! statements nested in it. This module classifies the calls with the volatility catalog and
//! decides what blocks a proof and what a proof assumes.
//!
//! This module is kernel Rust: it stays inside the subset that
//! `experiments/proof-coverage` translates to Lean with `--kernel` (see KERNEL.md there), and the
//! committed translation must match it byte for byte. Keep every function total and pure: no
//! indexing, no `unwrap`, no unchecked arithmetic, structural recursion only.

/// How a function behaves across evaluations (`volatile::Volatility`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volatility {
    Deterministic,
    StablePerQuery,
    PerRow,
    OrderDependent,
    Approximate,
    Routine,
}

/// `volatile::PER_ROW`.
pub fn per_row() -> Vec<&'static str> {
    vec![
        "RAND",
        "GENERATE_UUID",
        "NEWID",
        "UUID",
        "KEYS.NEW_KEYSET",
        "KEYS.NEW_WRAPPED_KEYSET",
        "KEYS.ROTATE_KEYSET",
        "KEYS.ROTATE_WRAPPED_KEYSET",
        "AEAD.ENCRYPT",
        "KEYS.REWRAP_KEYSET",
        "AI.GENERATE",
        "AI.GENERATE_BOOL",
        "AI.GENERATE_DOUBLE",
        "AI.GENERATE_INT",
        "AI.IF",
        "AI.SCORE",
        "AI.CLASSIFY",
        "AI.EMBED",
        "AI.SIMILARITY",
    ]
}

/// `volatile::STABLE`.
pub fn stable() -> Vec<&'static str> {
    vec![
        "CURRENT_DATE",
        "CURRENT_DATETIME",
        "CURRENT_TIME",
        "CURRENT_TIMESTAMP",
        "SESSION_USER",
        "CURRENT_USER",
    ]
}

/// `volatile::ORDER_DEPENDENT`.
pub fn order_dependent() -> Vec<&'static str> {
    vec![
        "ANY_VALUE",
        "ARRAY_AGG",
        "STRING_AGG",
        "ARRAY_CONCAT_AGG",
        "MAX_BY",
        "MIN_BY",
    ]
}

/// `volatile::APPROXIMATE`.
pub fn approximate() -> Vec<&'static str> {
    vec![
        "APPROX_COUNT_DISTINCT",
        "APPROX_QUANTILES",
        "APPROX_TOP_COUNT",
        "APPROX_TOP_SUM",
        "HLL_COUNT.MERGE",
        "HLL_COUNT.EXTRACT",
        "HLL_COUNT.INIT",
        "HLL_COUNT.MERGE_PARTIAL",
    ]
}

/// `volatile::POSITIONAL_WINDOWS`.
pub fn positional_windows() -> Vec<&'static str> {
    vec![
        "ROW_NUMBER",
        "NTILE",
        "LAG",
        "LEAD",
        "FIRST_VALUE",
        "LAST_VALUE",
        "NTH_VALUE",
        "ANY_VALUE",
    ]
}

/// `volatile::AGGREGATES`.
pub fn aggregates() -> Vec<&'static str> {
    vec![
        "COUNT",
        "SUM",
        "MIN",
        "MAX",
        "AVG",
        "COUNTIF",
        "LOGICAL_AND",
        "LOGICAL_OR",
        "BIT_AND",
        "BIT_OR",
        "BIT_XOR",
        "ANY_VALUE",
        "ARRAY_AGG",
        "STRING_AGG",
        "ARRAY_CONCAT_AGG",
        "MAX_BY",
        "MIN_BY",
        "STDDEV",
        "STDDEV_POP",
        "STDDEV_SAMP",
        "VARIANCE",
        "VAR_POP",
        "VAR_SAMP",
        "CORR",
        "COVAR_POP",
        "COVAR_SAMP",
        "APPROX_COUNT_DISTINCT",
        "APPROX_QUANTILES",
        "APPROX_TOP_COUNT",
        "APPROX_TOP_SUM",
        "GROUPING",
    ]
}

/// `volatile::DETERMINISTIC_BUILTINS`.
pub fn deterministic_builtins() -> Vec<&'static str> {
    vec![
        "ABS",
        "ACOS",
        "ASIN",
        "ATAN",
        "ATAN2",
        "CEIL",
        "CEILING",
        "COS",
        "COSH",
        "DIV",
        "EXP",
        "FLOOR",
        "GREATEST",
        "LEAST",
        "LN",
        "LOG",
        "LOG10",
        "MOD",
        "POW",
        "POWER",
        "ROUND",
        "SAFE_DIVIDE",
        "SAFE_MULTIPLY",
        "SAFE_ADD",
        "SAFE_SUBTRACT",
        "SAFE_NEGATE",
        "SIGN",
        "SIN",
        "SINH",
        "SQRT",
        "TAN",
        "TANH",
        "TRUNC",
        "IEEE_DIVIDE",
        "IS_INF",
        "IS_NAN",
        "COALESCE",
        "IFNULL",
        "IF",
        "NULLIF",
        "NULLIFZERO",
        "ZEROIFNULL",
        "CONCAT",
        "LENGTH",
        "CHAR_LENGTH",
        "CHARACTER_LENGTH",
        "BYTE_LENGTH",
        "LOWER",
        "UPPER",
        "LTRIM",
        "RTRIM",
        "TRIM",
        "LPAD",
        "RPAD",
        "REPLACE",
        "REPEAT",
        "REVERSE",
        "SUBSTR",
        "SUBSTRING",
        "STRPOS",
        "STARTS_WITH",
        "ENDS_WITH",
        "CONTAINS_SUBSTR",
        "INSTR",
        "LEFT",
        "RIGHT",
        "SPLIT",
        "REGEXP_CONTAINS",
        "REGEXP_EXTRACT",
        "REGEXP_EXTRACT_ALL",
        "REGEXP_REPLACE",
        "REGEXP_INSTR",
        "FORMAT",
        "INITCAP",
        "ASCII",
        "CHR",
        "CODE_POINTS_TO_STRING",
        "TO_CODE_POINTS",
        "TO_BASE64",
        "FROM_BASE64",
        "TO_HEX",
        "FROM_HEX",
        "MD5",
        "SHA1",
        "SHA256",
        "SHA512",
        "FARM_FINGERPRINT",
        "NORMALIZE",
        "NORMALIZE_AND_CASEFOLD",
        "SOUNDEX",
        "TRANSLATE",
        "UNICODE",
        "COLLATE",
        "DATE",
        "DATETIME",
        "TIME",
        "TIMESTAMP",
        "DATE_ADD",
        "DATE_SUB",
        "DATE_DIFF",
        "DATE_TRUNC",
        "DATETIME_ADD",
        "DATETIME_SUB",
        "DATETIME_DIFF",
        "DATETIME_TRUNC",
        "TIMESTAMP_ADD",
        "TIMESTAMP_SUB",
        "TIMESTAMP_DIFF",
        "TIMESTAMP_TRUNC",
        "TIME_ADD",
        "TIME_SUB",
        "TIME_DIFF",
        "TIME_TRUNC",
        "FORMAT_DATE",
        "FORMAT_DATETIME",
        "FORMAT_TIMESTAMP",
        "FORMAT_TIME",
        "PARSE_DATE",
        "PARSE_DATETIME",
        "PARSE_TIMESTAMP",
        "PARSE_TIME",
        "UNIX_DATE",
        "UNIX_SECONDS",
        "UNIX_MILLIS",
        "UNIX_MICROS",
        "DATE_FROM_UNIX_DATE",
        "TIMESTAMP_SECONDS",
        "TIMESTAMP_MILLIS",
        "TIMESTAMP_MICROS",
        "LAST_DAY",
        "EXTRACT",
        "GENERATE_ARRAY",
        "GENERATE_DATE_ARRAY",
        "GENERATE_TIMESTAMP_ARRAY",
        "ARRAY_LENGTH",
        "ARRAY_TO_STRING",
        "ARRAY_REVERSE",
        "ARRAY_CONCAT",
        "ARRAY_FIRST",
        "ARRAY_LAST",
        "ARRAY_SLICE",
        "ARRAY_INCLUDES",
        "OFFSET",
        "ORDINAL",
        "SAFE_OFFSET",
        "SAFE_ORDINAL",
        "TO_JSON",
        "TO_JSON_STRING",
        "JSON_EXTRACT",
        "JSON_EXTRACT_SCALAR",
        "JSON_QUERY",
        "JSON_VALUE",
        "JSON_EXTRACT_ARRAY",
        "JSON_QUERY_ARRAY",
        "JSON_VALUE_ARRAY",
        "PARSE_JSON",
        "JSON_TYPE",
        "INT64",
        "FLOAT64",
        "BOOL",
        "STRING",
        "LAX_INT64",
        "LAX_FLOAT64",
        "LAX_BOOL",
        "LAX_STRING",
        "ST_GEOGPOINT",
        "ST_DISTANCE",
        "ST_CONTAINS",
        "ST_INTERSECTS",
        "ST_ASTEXT",
        "ST_GEOGFROMTEXT",
        "NET.HOST",
        "NET.REG_DOMAIN",
        "NET.PUBLIC_SUFFIX",
        "BIT_COUNT",
        "RANGE",
        "RANGE_START",
        "RANGE_END",
        "STRUCT",
        "ARRAY",
        "CAST",
        "SAFE_CAST",
        "FORMAT_NUMBER",
        "DATE_BUCKET",
        "DATETIME_BUCKET",
        "TIMESTAMP_BUCKET",
        "JUSTIFY_DAYS",
        "JUSTIFY_HOURS",
        "JUSTIFY_INTERVAL",
        "MAKE_INTERVAL",
        "ROW_NUMBER",
        "RANK",
        "DENSE_RANK",
        "PERCENT_RANK",
        "CUME_DIST",
        "NTILE",
        "LAG",
        "LEAD",
        "FIRST_VALUE",
        "LAST_VALUE",
        "NTH_VALUE",
        "PERCENTILE_CONT",
        "PERCENTILE_DISC",
        "EDIT_DISTANCE",
        "ERROR",
    ]
}

/// Strip a `SAFE.` prefix: `SAFE.DIVIDE` behaves like `DIVIDE` apart from errors.
pub fn base_name(upper: &str) -> &str {
    upper.strip_prefix("SAFE.").unwrap_or(upper)
}

/// The volatility class of an upper-cased function name: the catalog the gate trusts.
pub fn classify(upper: &str) -> Volatility {
    let name = base_name(upper);
    if per_row().contains(&name) {
        Volatility::PerRow
    } else if stable().contains(&name) {
        Volatility::StablePerQuery
    } else if order_dependent().contains(&name) {
        Volatility::OrderDependent
    } else if approximate().contains(&name)
        || name.starts_with("APPROX_")
        || name.starts_with("HLL_COUNT.")
    {
        Volatility::Approximate
    } else if aggregates().contains(&name) || deterministic_builtins().contains(&name) {
        Volatility::Deterministic
    } else {
        Volatility::Routine
    }
}

// ------------------------------------------------------------------ sites

/// The window a call runs over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Over {
    /// No `OVER` clause.
    Plain,
    /// `OVER (...)`, set when its frame is in `ROWS` and it orders rows.
    Spec(bool),
    /// `OVER name`: a named window could hide any frame.
    Named,
}

/// One function call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The upper-case name as written, `SAFE.` included.
    pub name: String,
    /// The call's SQL, for messages.
    pub text: String,
    pub over: Over,
    /// An ordering inside the call decides an order-dependent aggregate: `ARRAY_AGG(x ORDER BY x)`
    /// orders by every value it collects, so ties hold identical values.
    pub order_decides: bool,
}

/// A source of nondeterminism a scan reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Site {
    Call(Call),
    /// A system variable, as written (`@@current_job_id`).
    System(String),
    /// A `TABLESAMPLE` clause.
    Sample,
}

/// What a site is, for the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    PerRow,
    Stable,
    OrderDependent,
    Approximate,
    Positional,
    RowFrame,
    Routine,
    System,
    Sample,
    Clear,
}

/// A classified site, with its text for messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub kind: Kind,
    pub text: String,
}

/// Classify one call: its window first, then the catalog.
pub fn call_kind(call: &Call) -> Kind {
    let base = base_name(&call.name);
    let windowed = match &call.over {
        Over::Plain => None,
        Over::Named => Some(Kind::Positional),
        Over::Spec(rows_ordered) => {
            if positional_windows().contains(&base) {
                Some(Kind::Positional)
            } else if *rows_ordered {
                Some(Kind::RowFrame)
            } else {
                None
            }
        }
    };
    match windowed {
        Some(kind) => kind,
        None => match classify(&call.name) {
            Volatility::PerRow => Kind::PerRow,
            Volatility::StablePerQuery => Kind::Stable,
            Volatility::OrderDependent => {
                if call.order_decides {
                    Kind::Clear
                } else {
                    Kind::OrderDependent
                }
            }
            Volatility::Approximate => Kind::Approximate,
            Volatility::Routine => Kind::Routine,
            Volatility::Deterministic => Kind::Clear,
        },
    }
}

/// Classify one site. A routine is reported by name, everything else by its text.
pub fn classify_site(site: &Site) -> Found {
    match site {
        Site::Call(call) => {
            let kind = call_kind(call);
            if kind == Kind::Routine {
                Found {
                    kind,
                    text: call.name.clone(),
                }
            } else {
                Found {
                    kind,
                    text: call.text.clone(),
                }
            }
        }
        Site::System(name) => Found {
            kind: Kind::System,
            text: name.clone(),
        },
        Site::Sample => Found {
            kind: Kind::Sample,
            text: String::new(),
        },
    }
}

/// Classify every site, in order.
pub fn scan(sites: &[Site]) -> Vec<Found> {
    sites.iter().map(classify_site).collect()
}

/// The texts of the sites of one kind, in order.
pub fn texts(found: &[Found], kind: Kind) -> Vec<String> {
    found
        .iter()
        .filter(|f| f.kind == kind)
        .map(|f| f.text.clone())
        .collect()
}

/// Whether some site is of this kind.
pub fn has(found: &[Found], kind: Kind) -> bool {
    found.iter().any(|f| f.kind == kind)
}

// ------------------------------------------------------------------ notes

/// What blocks a proof, or what a proof assumes. `gate_lower::render` gives each its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// A per-row volatile call.
    Volatile(String),
    /// An approximate aggregate.
    Approximate(String),
    /// `TABLESAMPLE`.
    Sampling,
    /// A system variable.
    System(String),
    /// An aggregate whose value depends on ties.
    OrderDependent(String),
    /// An array whose element order the tie analysis could not read.
    ArrayUnchecked,
    /// An array whose element order depends on ties.
    TiedArray(String),
    /// A `LIMIT` inside a subquery.
    InnerLimit,
    /// A window whose value depends on ties.
    TiedWindow(String),
    /// Window calls the tie analysis could not read.
    WindowsUnread,
    /// A `LIMIT` without `ORDER BY` at the top of a query.
    LimitWithoutOrder,
    /// A key or fact the tie analysis judged a site deterministic on.
    Judged(String),
    /// `CURRENT_DATE`-style calls in a query.
    StableQuery,
    /// Calls of user-defined routines.
    Routine,
    /// A tie-dependent site, taken as broken alike on both sides.
    SameTies(Box<Note>),
    /// `EXECUTE IMMEDIATE`.
    ExecuteImmediate,
    /// A statement the prover does not model.
    Unmodeled,
    /// A routine created inside a compound statement.
    NestedRoutine,
    /// A table function.
    TableFunction(String),
    /// `CURRENT_DATE`-style calls in a statement.
    StableStatement,
    /// `ORDER BY ... LIMIT` at the top of a query a statement consumes.
    OrderedLimit,
    /// A pipe `LIMIT` at the top of a query a statement consumes.
    PipeLimit,
    /// The row order an `ARRAY(SELECT ...)` or `FOR ... IN` keeps.
    RowOrder,
    /// Column defaults the schema does not record.
    DefaultsPremise,
    /// A declared default that does not parse.
    DefaultUnreadable(String),
    /// A declared default that reads rows.
    DefaultReadsRows(String),
    /// A note on the declared default of this column.
    InDefault(String, Box<Note>),
    /// Relations the schema does not record as tables or views.
    ViewsPremise,
    /// A view that reads itself.
    ViewCycle(String),
    /// A view body that does not parse.
    ViewUnreadable(String),
    /// A note on the body of this view.
    InView(String, Box<Note>),
}

/// What blocks a proof and what a proof assumes, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub blocking: Vec<Note>,
    pub assumptions: Vec<Note>,
}

fn when(condition: bool, note: Note) -> Vec<Note> {
    if condition {
        vec![note]
    } else {
        Vec::new()
    }
}

fn empty() -> Verdict {
    Verdict {
        blocking: Vec::new(),
        assumptions: Vec::new(),
    }
}

fn blocks(note: Note) -> Verdict {
    Verdict {
        blocking: vec![note],
        assumptions: Vec::new(),
    }
}

fn assumes(notes: Vec<Note>) -> Verdict {
    Verdict {
        blocking: Vec::new(),
        assumptions: notes,
    }
}

fn join(a: &Verdict, b: &Verdict) -> Verdict {
    Verdict {
        blocking: vec![a.blocking.clone(), b.blocking.clone()].concat(),
        assumptions: vec![a.assumptions.clone(), b.assumptions.clone()].concat(),
    }
}

fn joined(verdicts: Vec<Verdict>) -> Verdict {
    Verdict {
        blocking: verdicts.iter().flat_map(|v| v.blocking.clone()).collect(),
        assumptions: verdicts
            .iter()
            .flat_map(|v| v.assumptions.clone())
            .collect(),
    }
}

/// Tie-dependent sites block, or are assumed broken alike when `same_tie_breaking` is set.
fn settle(
    blocking: Vec<Note>,
    ties: Vec<Note>,
    assumptions: Vec<Note>,
    same_tie_breaking: bool,
) -> Verdict {
    if same_tie_breaking {
        Verdict {
            blocking,
            assumptions: vec![assumptions, same_ties(&ties)].concat(),
        }
    } else {
        Verdict {
            blocking: vec![blocking, ties].concat(),
            assumptions,
        }
    }
}

fn same_ties(ties: &[Note]) -> Vec<Note> {
    ties.iter()
        .map(|t| Note::SameTies(Box::new(t.clone())))
        .collect()
}

/// What no assumption makes provable: per-row volatility, approximation, sampling, system
/// variables.
pub fn hard(found: &[Found]) -> Vec<Note> {
    vec![
        volatile_notes(found),
        approximate_notes(found),
        when(has(found, Kind::Sample), Note::Sampling),
        system_notes(found),
    ]
    .concat()
}

fn volatile_notes(found: &[Found]) -> Vec<Note> {
    texts(found, Kind::PerRow)
        .iter()
        .map(|s| Note::Volatile(s.clone()))
        .collect()
}

fn approximate_notes(found: &[Found]) -> Vec<Note> {
    texts(found, Kind::Approximate)
        .iter()
        .map(|s| Note::Approximate(s.clone()))
        .collect()
}

fn system_notes(found: &[Found]) -> Vec<Note> {
    texts(found, Kind::System)
        .iter()
        .map(|s| Note::System(s.clone()))
        .collect()
}

/// Aggregates whose value depends on ties.
pub fn tie_notes(found: &[Found]) -> Vec<Note> {
    texts(found, Kind::OrderDependent)
        .iter()
        .map(|s| Note::OrderDependent(s.clone()))
        .collect()
}

// ------------------------------------------------------------------ tie reports

/// The kind of a site the tie analysis found tie-dependent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TieKind {
    Window,
    Limit,
    Array,
    Other,
}

/// One tie-dependent site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TieFinding {
    pub kind: TieKind,
    pub detail: String,
}

/// The tie analysis's report on a query (`tie_determinism::TieReport`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TieReport {
    /// The analysis could not read the query.
    pub unsupported: bool,
    pub findings: Vec<TieFinding>,
    /// The keys and facts deterministic verdicts rest on.
    pub judged: Vec<String>,
}

fn tied(report: &TieReport, kind: TieKind) -> bool {
    report.findings.iter().any(|f| f.kind == kind)
}

fn details(report: &TieReport, kind: TieKind) -> Vec<String> {
    report
        .findings
        .iter()
        .filter(|f| f.kind == kind)
        .map(|f| f.detail.clone())
        .collect()
}

fn judged(report: &TieReport) -> Vec<Note> {
    report
        .judged
        .iter()
        .map(|j| Note::Judged(j.clone()))
        .collect()
}

// ------------------------------------------------------------------ the query gate

/// What the query gate reads of one query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryFacts {
    /// Every site of the query, subqueries and CTEs included, in walk order.
    pub sites: Vec<Site>,
    /// The tie report, when the query builds an `ARRAY(SELECT ...)`.
    pub arrays: Option<TieReport>,
    /// The tie report, when the query has a `LIMIT` below its root.
    pub inner_limits: Option<TieReport>,
    /// The tie report with output keys, when the query calls a function with `OVER`.
    pub windows: Option<TieReport>,
    /// The query's own `LIMIT` has no `ORDER BY`.
    pub limit_without_order: bool,
}

fn array_blocks(report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => when(r.unsupported, Note::ArrayUnchecked),
        None => Vec::new(),
    }
}

fn array_ties(report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => details(r, TieKind::Array)
            .iter()
            .map(|d| Note::TiedArray(d.clone()))
            .collect(),
        None => Vec::new(),
    }
}

fn array_judged(report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => judged(r),
        None => Vec::new(),
    }
}

fn inner_blocks(report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => when(r.unsupported, Note::InnerLimit),
        None => Vec::new(),
    }
}

fn inner_ties(report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => when(!r.unsupported && tied(r, TieKind::Limit), Note::InnerLimit),
        None => Vec::new(),
    }
}

fn inner_judged(report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => {
            if r.unsupported || tied(r, TieKind::Limit) {
                Vec::new()
            } else {
                judged(r)
            }
        }
        None => Vec::new(),
    }
}

/// Window calls the tie analysis did not report on block.
fn window_blocks(windowed: bool, report: &Option<TieReport>) -> Vec<Note> {
    if !windowed {
        return Vec::new();
    }
    match report {
        Some(r) => when(r.unsupported, Note::WindowsUnread),
        None => vec![Note::WindowsUnread],
    }
}

fn window_ties(windowed: bool, report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => {
            if windowed {
                details(r, TieKind::Window)
                    .iter()
                    .map(|d| Note::TiedWindow(d.clone()))
                    .collect()
            } else {
                Vec::new()
            }
        }
        None => Vec::new(),
    }
}

fn window_judged(windowed: bool, report: &Option<TieReport>) -> Vec<Note> {
    match report {
        Some(r) => {
            if windowed {
                judged(r)
            } else {
                Vec::new()
            }
        }
        None => Vec::new(),
    }
}

/// The query gate (VP-03.O1): what blocks a proof about a query, and what a proof assumes.
pub fn query_gate(same_tie_breaking: bool, query: &QueryFacts) -> Verdict {
    let found = scan(&query.sites);
    let windowed = has(&found, Kind::Positional) || has(&found, Kind::RowFrame);
    let blocking = vec![
        hard(&found),
        array_blocks(&query.arrays),
        inner_blocks(&query.inner_limits),
        window_blocks(windowed, &query.windows),
        when(query.limit_without_order, Note::LimitWithoutOrder),
    ]
    .concat();
    let ties = vec![
        tie_notes(&found),
        array_ties(&query.arrays),
        inner_ties(&query.inner_limits),
        window_ties(windowed, &query.windows),
    ]
    .concat();
    let assumptions = vec![
        array_judged(&query.arrays),
        when(has(&found, Kind::Stable), Note::StableQuery),
        when(has(&found, Kind::Routine), Note::Routine),
        inner_judged(&query.inner_limits),
        window_judged(windowed, &query.windows),
    ]
    .concat();
    settle(blocking, ties, assumptions, same_tie_breaking)
}

// ------------------------------------------------------------------ the statement gate

/// What kind of statement the gate judges, as far as its decision depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    ExecuteImmediate,
    /// A statement the prover does not model.
    Unmodeled,
    Call,
    CreateFunction,
    /// A statement that creates a routine in a nested statement.
    NestedRoutine,
    Other,
}

/// The row pick at the top of a query whose rows a statement consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopLimit {
    /// The tie report, when the query has `ORDER BY ... LIMIT` at its top.
    pub ordered: Option<TieReport>,
    /// The query has a pipe `LIMIT`.
    pub pipe: bool,
}

/// A row order a statement keeps: an `ARRAY(SELECT ...)` outside its queries, or a `FOR ... IN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowOrder {
    /// The tie report on `SELECT ARRAY(query)`.
    pub report: TieReport,
    /// The query is in pipe syntax.
    pub pipe: bool,
}

/// One outermost query of a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementQuery {
    pub facts: QueryFacts,
    pub top: TopLimit,
}

/// A declared column default a statement writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredDefault {
    /// `table.column`.
    pub column: String,
    /// The expression holds a subquery.
    pub reads: bool,
    pub sites: Vec<Site>,
}

/// A use of column defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultUse {
    /// The schema does not record the defaults used.
    Undeclared,
    /// A declared default that does not parse, by column.
    Unreadable(String),
    Declared(DeclaredDefault),
}

/// A relation a statement reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewRead {
    /// The schema records a table.
    Table,
    /// The schema does not record whether it is a table or a view.
    Unrecorded,
    /// A view that reads itself, by name.
    Cycle(String),
    /// A view whose recorded body does not parse, by name.
    Unreadable(String),
    /// A view and its body, run as a query statement.
    Body(String, Box<Gate>),
}

/// What the statement gate reads of one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    pub kind: StatementKind,
    /// The sites outside the statement's queries.
    pub outside: Vec<Site>,
    /// The table functions the statement calls, at any depth.
    pub table_functions: Vec<String>,
    pub queries: Vec<StatementQuery>,
    pub defaults: Vec<DefaultUse>,
    pub views: Vec<ViewRead>,
    pub orders: Vec<RowOrder>,
    /// The statements nested in it, each judged with the facts that hold before it.
    pub runs: Vec<Gate>,
}

/// What the gate reads of a statement that writes a header (`CREATE TABLE ... AS`,
/// `INSERT ... SELECT`) from two queries a proof compares.
#[derive(Debug, Clone)]
pub struct Header {
    pub tops: Vec<TopLimit>,
    pub defaults: Vec<DefaultUse>,
    pub views: Vec<ViewRead>,
}

fn kind_blocks(kind: StatementKind) -> Vec<Note> {
    match kind {
        StatementKind::ExecuteImmediate => vec![Note::ExecuteImmediate],
        StatementKind::Unmodeled => vec![Note::Unmodeled],
        StatementKind::NestedRoutine => vec![Note::NestedRoutine],
        StatementKind::Call | StatementKind::CreateFunction | StatementKind::Other => Vec::new(),
    }
}

fn top_limit(top: &TopLimit, same_tie_breaking: bool) -> Verdict {
    let ordered = match &top.ordered {
        None => empty(),
        Some(r) => {
            if r.unsupported {
                blocks(Note::OrderedLimit)
            } else if !tied(r, TieKind::Limit) {
                assumes(judged(r))
            } else if same_tie_breaking {
                assumes(vec![Note::SameTies(Box::new(Note::OrderedLimit))])
            } else {
                blocks(Note::OrderedLimit)
            }
        }
    };
    let pipe = if top.pipe {
        blocks(Note::PipeLimit)
    } else {
        empty()
    };
    join(&ordered, &pipe)
}

fn tops_verdict(tops: &[TopLimit], same_tie_breaking: bool) -> Verdict {
    joined(
        tops.iter()
            .map(|t| top_limit(t, same_tie_breaking))
            .collect::<Vec<_>>(),
    )
}

fn row_order(order: &RowOrder, same_tie_breaking: bool) -> Verdict {
    if order.report.unsupported || order.pipe {
        blocks(Note::RowOrder)
    } else if !tied(&order.report, TieKind::Array) {
        assumes(judged(&order.report))
    } else if same_tie_breaking {
        assumes(vec![Note::SameTies(Box::new(Note::RowOrder))])
    } else {
        blocks(Note::RowOrder)
    }
}

fn statement_query(query: &StatementQuery, same_tie_breaking: bool) -> Verdict {
    join(
        &query_gate(same_tie_breaking, &query.facts),
        &top_limit(&query.top, same_tie_breaking),
    )
}

fn in_default(column: &str, notes: &[Note]) -> Vec<Note> {
    notes
        .iter()
        .map(|n| Note::InDefault(column.to_string(), Box::new(n.clone())))
        .collect()
}

/// A declared default, classified with the catalog as an expression outside queries.
fn judge_default(default: &DeclaredDefault, same_tie_breaking: bool) -> Verdict {
    let found = scan(&default.sites);
    let reads = default.reads || has(&found, Kind::Positional) || has(&found, Kind::RowFrame);
    let ties = in_default(&default.column, &tie_notes(&found));
    let blocking = vec![
        when(reads, Note::DefaultReadsRows(default.column.clone())),
        in_default(&default.column, &hard(&found)),
    ]
    .concat();
    let assumptions = vec![
        when(has(&found, Kind::Stable), Note::StableStatement),
        when(has(&found, Kind::Routine), Note::Routine),
    ]
    .concat();
    if same_tie_breaking {
        Verdict {
            blocking,
            assumptions: vec![same_ties(&ties), assumptions].concat(),
        }
    } else {
        Verdict {
            blocking: vec![blocking, ties].concat(),
            assumptions,
        }
    }
}

fn default_use(used: &DefaultUse, same_tie_breaking: bool) -> Verdict {
    match used {
        DefaultUse::Undeclared => assumes(vec![Note::DefaultsPremise]),
        DefaultUse::Unreadable(column) => blocks(Note::DefaultUnreadable(column.clone())),
        DefaultUse::Declared(default) => judge_default(default, same_tie_breaking),
    }
}

fn defaults_verdict(defaults: &[DefaultUse], same_tie_breaking: bool) -> Verdict {
    joined(
        defaults
            .iter()
            .map(|d| default_use(d, same_tie_breaking))
            .collect::<Vec<_>>(),
    )
}

fn in_view(name: &str, notes: &[Note]) -> Vec<Note> {
    notes
        .iter()
        .map(|n| Note::InView(name.to_string(), Box::new(n.clone())))
        .collect()
}

fn view_read(same_tie_breaking: bool, read: &ViewRead) -> Verdict {
    match read {
        ViewRead::Table => empty(),
        ViewRead::Unrecorded => assumes(vec![Note::ViewsPremise]),
        ViewRead::Cycle(name) => blocks(Note::ViewCycle(name.clone())),
        ViewRead::Unreadable(name) => blocks(Note::ViewUnreadable(name.clone())),
        ViewRead::Body(name, body) => {
            let inner = gate(same_tie_breaking, body);
            Verdict {
                blocking: in_view(name, &inner.blocking),
                assumptions: inner.assumptions,
            }
        }
    }
}

fn views_verdict(same_tie_breaking: bool, reads: &[ViewRead]) -> Verdict {
    match reads {
        [] => empty(),
        [read, rest @ ..] => join(
            &view_read(same_tie_breaking, read),
            &views_verdict(same_tie_breaking, rest),
        ),
    }
}

fn runs_verdict(same_tie_breaking: bool, runs: &[Gate]) -> Verdict {
    match runs {
        [] => empty(),
        [run, rest @ ..] => join(
            &gate(same_tie_breaking, run),
            &runs_verdict(same_tie_breaking, rest),
        ),
    }
}

fn orders_verdict(orders: &[RowOrder], same_tie_breaking: bool) -> Verdict {
    joined(
        orders
            .iter()
            .map(|o| row_order(o, same_tie_breaking))
            .collect::<Vec<_>>(),
    )
}

fn queries_verdict(queries: &[StatementQuery], same_tie_breaking: bool) -> Verdict {
    joined(
        queries
            .iter()
            .map(|q| statement_query(q, same_tie_breaking))
            .collect::<Vec<_>>(),
    )
}

/// The statement gate (VP-06.O1): what blocks treating two identical statements as having the
/// same effect, and what doing so assumes.
pub fn gate(same_tie_breaking: bool, statement: &Gate) -> Verdict {
    let Gate {
        kind,
        outside,
        table_functions,
        queries,
        defaults,
        views,
        orders,
        runs,
    } = statement;
    let found = scan(outside);
    let ties = tie_notes(&found);
    let functions = table_functions
        .iter()
        .map(|f| Note::TableFunction(f.clone()))
        .collect();
    let own = Verdict {
        blocking: vec![
            kind_blocks(*kind),
            functions,
            hard(&found),
            if same_tie_breaking {
                Vec::new()
            } else {
                ties.clone()
            },
        ]
        .concat(),
        assumptions: vec![
            when(*kind == StatementKind::Call, Note::Routine),
            if same_tie_breaking {
                same_ties(&ties)
            } else {
                Vec::new()
            },
            when(has(&found, Kind::Stable), Note::StableStatement),
            when(has(&found, Kind::Routine), Note::Routine),
        ]
        .concat(),
    };
    let parts = vec![
        own,
        queries_verdict(queries, same_tie_breaking),
        defaults_verdict(defaults, same_tie_breaking),
        views_verdict(same_tie_breaking, views),
        orders_verdict(orders, same_tie_breaking),
        runs_verdict(same_tie_breaking, runs),
    ];
    joined(parts)
}

/// The gate of a header statement: the row picks at the top of both queries, the column
/// defaults the header writes and the views both queries read.
pub fn header_gate(same_tie_breaking: bool, header: &Header) -> Verdict {
    let parts = vec![
        tops_verdict(&header.tops, same_tie_breaking),
        defaults_verdict(&header.defaults, same_tie_breaking),
        views_verdict(same_tie_breaking, &header.views),
    ];
    joined(parts)
}
