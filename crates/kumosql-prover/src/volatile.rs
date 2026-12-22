//! Which calls make a query's result nondeterministic.
//!
//! * per-row volatile (`RAND()`, `GENERATE_UUID()`): a fresh value at every evaluation, so no
//!   proof may rest on a query holding one;
//! * stable per query (`CURRENT_DATE`, `CURRENT_TIMESTAMP()`, `SESSION_USER()`): one value per
//!   query run. Proofs treat them as a parameter shared by both queries and say so;
//! * order dependent aggregates (`ANY_VALUE`, `ARRAY_AGG`/`STRING_AGG` without an ordering that
//!   decides the result, `MAX_BY`/`MIN_BY`) and approximate aggregates (`APPROX_*`);
//! * positional window functions (`ROW_NUMBER`, `LAG`, `FIRST_VALUE`, ...), which depend on how
//!   ties fall unless the window's ordering is total;
//! * `TABLESAMPLE`;
//! * system variables (`@@current_job_id`, `@@row_count`), which can differ between runs;
//! * calls of user-defined routines, assumed deterministic (and listed as an assumption).

use kumosql_sql::ast::*;

/// What a proof whose queries call stable-per-query functions (`CURRENT_DATE`,
/// `CURRENT_TIMESTAMP()`, `SESSION_USER()`, ...) rests on: both queries see one value of each
/// call. An execution assumption (`stable_query`), admitted only with `--admit execution`.
pub const STABLE_QUERY_ASSUMPTION: &str =
    "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries (evaluated at the same time)";

/// Whether `text` is the stable-per-query assumption of a query proof
/// ([`STABLE_QUERY_ASSUMPTION`]) or its statement form ("... in both statements ...").
pub fn is_stable_query_assumption(text: &str) -> bool {
    text == STABLE_QUERY_ASSUMPTION
        || text == crate::statement_premises::STABLE_STATEMENT_ASSUMPTION
}

/// How a function behaves across evaluations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volatility {
    Deterministic,
    StablePerQuery,
    PerRow,
    OrderDependent,
    Approximate,
    Routine,
}

/// Do not assume that repeated calls produce the same random value, key material,
/// ciphertext or model output, even with identical inputs.
const PER_ROW: &[&str] = &[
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
];
const STABLE: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_DATETIME",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "SESSION_USER",
    "CURRENT_USER",
];
const ORDER_DEPENDENT: &[&str] = &[
    "ANY_VALUE",
    "ARRAY_AGG",
    "STRING_AGG",
    "ARRAY_CONCAT_AGG",
    "MAX_BY",
    "MIN_BY",
];
const APPROXIMATE: &[&str] = &[
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.EXTRACT",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE_PARTIAL",
];

/// Window functions whose value depends on a row's position among its peers.
pub const POSITIONAL_WINDOWS: &[&str] = &[
    "ROW_NUMBER",
    "NTILE",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "ANY_VALUE",
];

/// Window functions that give every peer the same value.
pub const PEER_STABLE_WINDOWS: &[&str] = &["RANK", "DENSE_RANK", "PERCENT_RANK", "CUME_DIST"];

/// Aggregates the prover and evaluator understand.
pub const AGGREGATES: &[&str] = &[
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
];

/// Built-in scalar functions known to be deterministic (a subset; anything unknown is treated
/// as a routine call).
const DETERMINISTIC_BUILTINS: &[&str] = &[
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
];

/// Strip a `SAFE.` prefix: `SAFE.DIVIDE` behaves like `DIVIDE` apart from errors.
pub fn base_name(upper: &str) -> &str {
    upper.strip_prefix("SAFE.").unwrap_or(upper)
}

/// The volatility class of an upper-cased function name.
pub fn classify(upper: &str) -> Volatility {
    let name = base_name(upper);
    if PER_ROW.contains(&name) {
        Volatility::PerRow
    } else if STABLE.contains(&name) {
        Volatility::StablePerQuery
    } else if ORDER_DEPENDENT.contains(&name) {
        Volatility::OrderDependent
    } else if APPROXIMATE.contains(&name)
        || name.starts_with("APPROX_")
        || name.starts_with("HLL_COUNT.")
    {
        Volatility::Approximate
    } else if AGGREGATES.contains(&name) || DETERMINISTIC_BUILTINS.contains(&name) {
        Volatility::Deterministic
    } else {
        Volatility::Routine
    }
}

pub fn is_aggregate_name(upper: &str) -> bool {
    AGGREGATES.contains(&base_name(upper))
}

/// Whether a call is an aggregate (not a window call).
pub fn is_aggregate_call(f: &Function) -> bool {
    f.over.is_none() && is_aggregate_name(&f.upper_name())
}

/// What a scan of a query found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Nondeterminism {
    /// Per-row volatile calls (`RAND()`).
    pub per_row: Vec<String>,
    /// Calls with one value per query run (`CURRENT_DATE`).
    pub stable: Vec<String>,
    /// Aggregates whose value depends on row order or ties.
    pub order_dependent: Vec<String>,
    /// Approximate aggregates.
    pub approximate: Vec<String>,
    /// Positional window calls (`ROW_NUMBER() OVER (...)`).
    pub positional_windows: Vec<String>,
    /// Aggregate windows over a `ROWS` frame with an ordering.
    pub row_frames: Vec<String>,
    /// `TABLESAMPLE` clauses.
    pub sampling: bool,
    /// Calls of user-defined (or unknown) routines.
    pub routines: Vec<String>,
    /// `LIMIT`/`OFFSET` clauses inside the query (not at its root).
    pub inner_limits: usize,
    /// System variables read (`@@current_job_id`).
    pub system: Vec<String>,
}

impl Nondeterminism {
    /// Calls that block every proof: per-row volatility, approximations, sampling.
    pub fn blocking(&self) -> Vec<String> {
        let mut out = self.hard_blocking();
        out.extend(self.tie_dependent());
        out
    }

    /// Reads no assumption about ties can make provable: per-row volatility, approximations,
    /// sampling, system variables.
    pub fn hard_blocking(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.extend(self.per_row.iter().map(|s| format!("volatile call {s}")));
        out.extend(
            self.approximate
                .iter()
                .map(|s| format!("approximate aggregate {s}")),
        );
        if self.sampling {
            out.push("TABLESAMPLE picks random rows".to_string());
        }
        out.extend(
            self.system
                .iter()
                .map(|v| format!("system variable {v} can differ between runs")),
        );
        out
    }

    /// Aggregates whose value depends on how ties are broken (`ANY_VALUE`, `ARRAY_AGG` without a
    /// deciding `ORDER BY`, ...).
    pub fn tie_dependent(&self) -> Vec<String> {
        self.order_dependent
            .iter()
            .map(|s| format!("order-dependent aggregate {s}"))
            .collect()
    }
}

/// Whether an order-dependent aggregate is decided anyway: `ARRAY_AGG(x ORDER BY x)` orders by
/// every value it collects, so ties hold identical values.
fn order_decides(f: &Function) -> bool {
    let name = f.upper_name();
    if !matches!(
        name.as_str(),
        "ARRAY_AGG" | "STRING_AGG" | "ARRAY_CONCAT_AGG"
    ) || f.order_by.is_empty()
    {
        return false;
    }
    let first = match f.args.first() {
        Some(FunctionArg::Expr(e)) => e.unnested(),
        _ => return false,
    };
    f.order_by.iter().any(|o| o.expr.unnested() == first)
}

struct Scanner<'a> {
    found: &'a mut Nondeterminism,
}

impl Visitor for Scanner<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let Expr::Parameter(Parameter::System(name)) = expr {
            self.found.system.push(format!("@@{name}"));
        }
        let Expr::Function(f) = expr else { return };
        let name = f.upper_name();
        let text = kumosql_sql::expr_to_sql(expr);
        if f.over.is_some() {
            let base = base_name(&name);
            if POSITIONAL_WINDOWS.contains(&base) {
                self.found.positional_windows.push(text);
                return;
            }
            if let Some(WindowType::Spec(spec)) = &f.over {
                if spec
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.units == FrameUnits::Rows)
                    && !spec.order_by.is_empty()
                {
                    self.found.row_frames.push(text);
                    return;
                }
            }
            if matches!(f.over, Some(WindowType::Named(_))) {
                // a named window could hide any frame: treat as positional
                self.found.positional_windows.push(text);
                return;
            }
        }
        match classify(&name) {
            Volatility::PerRow => self.found.per_row.push(text),
            Volatility::StablePerQuery => self.found.stable.push(text),
            Volatility::OrderDependent => {
                if !order_decides(f) {
                    self.found.order_dependent.push(text)
                }
            }
            Volatility::Approximate => self.found.approximate.push(text),
            Volatility::Routine => self.found.routines.push(name),
            Volatility::Deterministic => {}
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        if let TableFactor::Table {
            sample: Some(_), ..
        }
        | TableFactor::Derived {
            sample: Some(_), ..
        } = factor
        {
            self.found.sampling = true;
        }
    }

    fn visit_query(&mut self, query: &Query) {
        for pipe in &query.pipes {
            if matches!(pipe, PipeOperator::TableSample(_)) {
                self.found.sampling = true;
            }
        }
    }
}

/// Why two evaluations of what was scanned can differ within one run, or `None`: the one
/// judgment behind every "may this SQL be moved, repeated or built once" check. A caller that
/// allows a class clears it from the scan first. Routine calls, `LIMIT` and where a table is
/// read from are the caller's question.
pub fn value_variation(scan: &Nondeterminism) -> Option<String> {
    let ties = scan.positional_windows.first().or(scan.row_frames.first());
    scan.blocking()
        .into_iter()
        .next()
        .or_else(|| (scan.stable.first()).map(|s| format!("value nondeterminism: {s}")))
        .or_else(|| ties.map(|s| format!("depends on how ties are broken: {s}")))
}

/// Scan a whole query (subqueries and CTEs included).
pub fn scan_query(query: &Query) -> Nondeterminism {
    let mut found = Nondeterminism::default();
    walk_query(query, &mut Scanner { found: &mut found });
    found.inner_limits = count_inner_limits(query, true);
    found
}

/// Scan one expression.
pub fn scan_expr(expr: &Expr) -> Nondeterminism {
    let mut found = Nondeterminism::default();
    walk_expr(expr, &mut Scanner { found: &mut found });
    found
}

/// Scan what one statement itself runs: its expressions and table factors outside queries, and
/// the outermost queries it holds (returned for the query gate). Statements nested in control
/// flow are not scanned, nor are the bodies of the views and routines a statement only stores.
pub fn scan_statement(statement: &Statement) -> (Nondeterminism, Vec<Query>) {
    let shallow = scan_shallow(statement);
    (shallow.found, shallow.queries)
}

/// What [`scan_statement`] finds, with three reads the query gate does not judge for a statement:
/// the queries whose rows an `ARRAY(...)` outside queries collects in an order the statement
/// keeps, the table functions called at any depth (the query paths refuse them; the volatility
/// catalog does not classify what they return), and the relations the statement reads (in its
/// queries, or outside them as a `MERGE` source or `UPDATE ... FROM`), whose views run their
/// bodies.
pub(crate) struct Shallow {
    pub found: Nondeterminism,
    pub queries: Vec<Query>,
    pub arrays: Vec<Query>,
    pub table_functions: Vec<String>,
    pub relations: Vec<TableName>,
}

pub(crate) fn scan_shallow(statement: &Statement) -> Shallow {
    struct Outside<'a> {
        scanner: Scanner<'a>,
        depth: usize,
        queries: Vec<Query>,
        arrays: Vec<Query>,
        table_functions: Vec<String>,
        relations: Vec<TableName>,
    }
    impl Visitor for Outside<'_> {
        fn visit_query(&mut self, query: &Query) {
            if self.depth == 0 {
                self.queries.push(query.clone());
            }
            self.depth += 1;
        }
        fn leave_query(&mut self, _query: &Query) {
            self.depth -= 1;
        }
        fn visit_expr(&mut self, expr: &Expr) {
            if self.depth == 0 {
                if let Expr::ArraySubquery(q) = expr {
                    self.arrays.push((**q).clone());
                }
                self.scanner.visit_expr(expr);
            }
        }
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::TableFunction { function, .. } = factor {
                self.table_functions.push(function.name.dotted());
            }
            if self.depth == 0 {
                if let TableFactor::Table { name, .. } = factor {
                    self.relations.push(name.table_name());
                }
                self.scanner.visit_table_factor(factor);
            }
        }
    }
    let mut shallow = statement.clone();
    match &mut shallow {
        Statement::CreateView(_) | Statement::CreateTableFunction(_) => {
            return Shallow {
                found: Nondeterminism::default(),
                queries: Vec::new(),
                arrays: Vec::new(),
                table_functions: Vec::new(),
                relations: Vec::new(),
            }
        }
        // assigned, not read
        Statement::Set { targets, .. } => targets.clear(),
        Statement::CreateFunction(f) => f.body = FunctionBody::None,
        Statement::CreateProcedure(p) => {
            p.body.clear();
            p.exception = None;
        }
        Statement::BeginEnd {
            body, exception, ..
        } => {
            body.clear();
            *exception = None;
        }
        Statement::If {
            branches,
            else_branch,
        }
        | Statement::Case {
            branches,
            else_branch,
            ..
        } => {
            for b in branches {
                b.body.clear();
            }
            *else_branch = None;
        }
        Statement::Loop { body, .. }
        | Statement::While { body, .. }
        | Statement::ForIn { body, .. }
        | Statement::Repeat { body, .. } => body.clear(),
        _ => {}
    }
    let mut found = Nondeterminism::default();
    let mut v = Outside {
        scanner: Scanner { found: &mut found },
        depth: 0,
        queries: Vec::new(),
        arrays: Vec::new(),
        table_functions: Vec::new(),
        relations: Vec::new(),
    };
    walk_statement(&shallow, &mut v);
    let (queries, arrays, table_functions, mut relations) =
        (v.queries, v.arrays, v.table_functions, v.relations);
    for q in &queries {
        relations.extend(q.referenced_tables());
    }
    Shallow {
        found,
        queries,
        arrays,
        table_functions,
        relations,
    }
}

fn count_inner_limits(query: &Query, root: bool) -> usize {
    struct Limits(usize, bool);
    impl Visitor for Limits {
        fn visit_query(&mut self, query: &Query) {
            if self.1 {
                self.1 = false;
                return;
            }
            if query.limit.is_some()
                || query
                    .pipes
                    .iter()
                    .any(|p| matches!(p, PipeOperator::Limit(_)))
            {
                self.0 += 1;
            }
        }
    }
    let mut v = Limits(0, root);
    walk_query(query, &mut v);
    v.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_query;

    #[test]
    fn every_class_of_the_prover_scan_counts_as_variation() {
        // no `..`: a class added to the scan fails to build here until it is placed
        let Nondeterminism {
            per_row: _,
            stable: _,
            order_dependent: _,
            approximate: _,
            positional_windows: _,
            row_frames: _,
            sampling: _,
            system: _,
            // judged by the callers that doubt routines or `LIMIT`
            routines: _,
            inner_limits: _,
        } = Nondeterminism::default();
        let site = || vec!["f()".to_string()];
        let mut scans: [Nondeterminism; 8] = Default::default();
        scans[0].per_row = site();
        scans[1].stable = site();
        scans[2].order_dependent = site();
        scans[3].approximate = site();
        scans[4].positional_windows = site();
        scans[5].row_frames = site();
        scans[6].sampling = true;
        scans[7].system = site();
        for scan in scans {
            assert!(value_variation(&scan).is_some(), "{scan:?}");
        }
        assert_eq!(value_variation(&Nondeterminism::default()), None);
    }

    #[test]
    fn classifies_calls() {
        let q = parse_query(
            "SELECT RAND(), CURRENT_DATE, ANY_VALUE(x), ARRAY_AGG(x ORDER BY x), APPROX_COUNT_DISTINCT(y), my_ds.f(x), ROW_NUMBER() OVER (ORDER BY x) FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
        )
        .unwrap();
        let n = scan_query(&q);
        assert_eq!(n.per_row.len(), 1);
        assert_eq!(n.stable.len(), 1);
        assert_eq!(n.order_dependent, vec!["ANY_VALUE(x)".to_string()]);
        assert_eq!(n.approximate.len(), 1);
        assert_eq!(n.routines, vec!["MY_DS.F".to_string()]);
        assert_eq!(n.positional_windows.len(), 1);
        assert!(n.sampling);
        assert!(!n.blocking().is_empty());
    }

    #[test]
    fn deterministic_query_is_clear() {
        let q = parse_query("SELECT a, COUNT(*), SUM(b) FROM t WHERE c > 1 GROUP BY a").unwrap();
        let n = scan_query(&q);
        assert!(n.blocking().is_empty());
        assert!(n.routines.is_empty());
    }

    #[test]
    fn the_kernel_catalog_is_this_catalog() {
        use crate::gate_kernel as k;
        for (kernel, here) in [
            (k::per_row(), PER_ROW),
            (k::stable(), STABLE),
            (k::order_dependent(), ORDER_DEPENDENT),
            (k::approximate(), APPROXIMATE),
            (k::positional_windows(), POSITIONAL_WINDOWS),
            (k::aggregates(), AGGREGATES),
            (k::deterministic_builtins(), DETERMINISTIC_BUILTINS),
        ] {
            assert_eq!(kernel, here.to_vec());
            for name in here {
                assert_eq!(k::classify(name) as u8, classify(name) as u8, "{name}");
            }
        }
    }

    #[test]
    fn the_shared_catalog_is_this_catalog() {
        use kumosql_sql::catalog as c;
        assert_eq!(PER_ROW, c::PER_ROW_FUNCTIONS);
        assert_eq!(STABLE, [c::CLOCK_FUNCTIONS, c::USER_FUNCTIONS].concat());
        assert_eq!(ORDER_DEPENDENT, c::ORDER_DEPENDENT_AGGREGATES);
        for name in APPROXIMATE {
            assert_eq!(c::volatility(name), Some(c::Volatility::Approximate));
        }
    }

    #[test]
    fn inner_limits_are_counted() {
        let q = parse_query("SELECT * FROM (SELECT a FROM t LIMIT 5) LIMIT 3").unwrap();
        assert_eq!(scan_query(&q).inner_limits, 1);
    }
}
