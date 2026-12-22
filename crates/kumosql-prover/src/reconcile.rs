//! Read-only reconciliation SQL for two queries: pin one snapshot, join on a business key and
//! compare numeric columns within a tolerance.
//!
//! [`build_bag_verifier_sql`](crate::build_bag_verifier_sql) compares whole rows as bags. This
//! module adds three optional controls on top of it, all in [`ReconcileOptions`]:
//!
//! * [`SnapshotPin`] (`--as-of`): `FOR SYSTEM_TIME AS OF <one expression>` on every base-table
//!   read of both queries, so concurrent loads cannot make the two sides differ. The pin is its
//!   own type so other generators (for example per-assumption check SQL) pin their reads the same
//!   way.
//! * `key`: one row per key on each side, joined `FULL OUTER JOIN`, and one summary row that
//!   counts keys per difference class, counts the keys that differ in each column, and samples
//!   differing keys.
//! * `tolerance`: an absolute or relative tolerance for columns **known** to be `FLOAT64` or
//!   `NUMERIC` (from [`ReconcileOptions::column_types`], for instance filled from a
//!   [`ProverSchema`]). A column whose type is unknown is compared exactly, and the header says so.
//!
//! With default options the result is exactly what `build_bag_verifier_sql` returns, byte for byte.
//!
//! Nothing is run and nothing is read: the generator returns text. Every query it returns passes
//! [`kumosql_sql::validate_readonly_query`] (one `SELECT`, no DML, at most 20,000 characters).
//!
//! # Difference classes (keyed mode)
//!
//! One row per distinct key value on each side is compared; the classes are mutually exclusive and
//! applied in this order:
//!
//! 1. `null_key_left`, `null_key_right`: a key column is `NULL`. **A `NULL` key never matches**
//!    (the join uses `=`, which is also what BigQuery hash joins need), so these rows are reported
//!    as their own class and are not compared.
//! 2. `duplicate_key`: the key occurs more than once on a side. A key comparison is only meaningful
//!    for unique keys, so presence and values of such a key are not compared; the summary also
//!    counts `duplicate_keys_left` and `duplicate_keys_right`.
//! 3. `missing_right`: the key is on the left only. `missing_left`: on the right only.
//! 4. `value_differs`: both sides have the key once and at least one compared column differs.
//! 5. `match`.
//!
//! # Column comparison
//!
//! * Unknown or plain types: `a IS DISTINCT FROM b` (two `NULL`s agree, a `NULL` and a value
//!   differ).
//! * Known `ARRAY`, `STRUCT`, `JSON`, `GEOGRAPHY` columns: `TO_JSON_STRING` of both, exactly.
//! * Known `FLOAT64`: two `NULL`s agree; equal values agree (so equal infinities); two `NaN` agree
//!   (BigQuery says `NaN = NaN` is false, so it is spelled out); an infinity or a `NaN` never
//!   agrees with anything else, tolerance or not.
//! * Tolerance, for finite `FLOAT64` and for `NUMERIC`/`BIGNUMERIC`: absolute `ABS(a - b) <= t`;
//!   relative `ABS(a - b) <= t * GREATEST(ABS(a), ABS(b))` (so it is exact when both are `0`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::schema::ProverSchema;

const L: &str = "kumo_recon_l";
const R: &str = "kumo_recon_r";
const J: &str = "kumo_recon_j";
const C: &str = "kumo_recon_c";
const SRC: &str = "kumo_src";

/// Why reconciliation SQL could not be generated. Messages name options and columns, never SQL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReconcileSqlError {
    #[error("the {0} input is not a single read-only query")]
    NotReadOnly(&'static str),
    #[error("the {0} input uses ${{...}} templating; compile it first")]
    Templated(&'static str),
    #[error("`{0}` is not a timestamp (use YYYY-MM-DD[ HH:MM:SS[.ffffff]][ UTC|Z|+HH:MM])")]
    InvalidTimestamp(String),
    #[error("the tolerance must be a finite number that is not negative")]
    InvalidTolerance,
    #[error("a tolerance needs a key: it applies per column of keyed rows")]
    ToleranceNeedsKey,
    #[error("the {0} query's output columns are not all known (SELECT * or a pipe query); list them in `columns`")]
    UnknownColumns(&'static str),
    #[error("key column `{column}` is not an output column of the {side} query")]
    MissingKeyColumn { side: &'static str, column: String },
    #[error("column name `{0}` cannot be compared: it must not be empty, start with `kumo_`, or contain a backtick, backslash or control character")]
    UnsafeName(String),
    #[error("column `{0}` is named twice")]
    DuplicateColumn(String),
    #[error("a table path with a leading alias or table name (an implicit array path such as `t.items`) cannot be pinned safely; write UNNEST")]
    AmbiguousTableReference,
    #[error("a query reads a table named like one of the generated names ({0})")]
    NameCollision(&'static str),
    #[error("the generated SQL is {0} characters, over the 20,000-character limit for a read-only query; compare fewer columns or shorten the inputs")]
    TooLong(usize),
    #[error("the generated SQL is not one read-only query")]
    NotReadOnlyOutput,
}

/// Where the snapshot time comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsOf {
    /// A fixed timestamp literal, validated and written as `TIMESTAMP '...'`.
    Timestamp(String),
    /// `CURRENT_TIMESTAMP()`. BigQuery returns one value for every call in a statement, so all reads
    /// share it. The statement is a single query (a script with `DECLARE` is not allowed by
    /// `validate_readonly_query`), so this is the shared value.
    Auto,
    /// The query parameter `@as_of`, bound by the caller when the query runs: one value for the
    /// statement and reusable across queries.
    Parameter,
}

/// One snapshot time for every base-table read of a generated query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPin {
    as_of: AsOf,
}

fn timestamp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\d{4}-\d{2}-\d{2}([T ]\d{2}:\d{2}:\d{2}(\.\d{1,9})?)?[ ]?(Z|UTC|[+-]\d{2}(:\d{2})?)?$",
        )
        .expect("regex")
    })
}

impl SnapshotPin {
    /// Pin with an explicit source; a timestamp literal is validated.
    pub fn new(as_of: AsOf) -> Result<Self, ReconcileSqlError> {
        if let AsOf::Timestamp(text) = &as_of {
            if !timestamp_re().is_match(text) {
                return Err(ReconcileSqlError::InvalidTimestamp(
                    text.chars().take(40).collect(),
                ));
            }
        }
        Ok(SnapshotPin { as_of })
    }

    /// `auto` is [`AsOf::Auto`]; `@as_of` is [`AsOf::Parameter`]; anything else a timestamp.
    pub fn parse(text: &str) -> Result<Self, ReconcileSqlError> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("auto") {
            return Self::new(AsOf::Auto);
        }
        if text == "@as_of" {
            return Self::new(AsOf::Parameter);
        }
        Self::new(AsOf::Timestamp(text.to_string()))
    }

    pub fn as_of(&self) -> &AsOf {
        &self.as_of
    }

    /// The timestamp expression, one text for every read.
    pub fn expression(&self) -> String {
        match &self.as_of {
            AsOf::Timestamp(t) => format!("TIMESTAMP '{t}'"),
            AsOf::Auto => "CURRENT_TIMESTAMP()".to_string(),
            AsOf::Parameter => "@as_of".to_string(),
        }
    }

    /// The table clause to append to a table reference: `FOR SYSTEM_TIME AS OF <expression>`.
    pub fn clause(&self) -> String {
        format!("FOR SYSTEM_TIME AS OF {}", self.expression())
    }

    /// Add the clause to every base-table read of one read-only query. A read that already has its
    /// own `FOR SYSTEM_TIME` keeps it (and is counted in `already_pinned`); CTE references,
    /// `INFORMATION_SCHEMA` views and wildcard tables are not base-table reads that time travel
    /// covers (counted in `skipped`); table functions are not pinned (see the module docs).
    /// Comments of the input are not kept.
    pub fn pin_query(&self, sql: &str) -> Result<PinnedQuery, ReconcileSqlError> {
        let mut query =
            kumosql_sql::parse_query(sql).map_err(|_| ReconcileSqlError::NotReadOnly("pinned"))?;
        let expr = kumosql_sql::parse_expr(&self.expression())
            .map_err(|_| ReconcileSqlError::NotReadOnly("pinned"))?;
        let mut aliases = BTreeSet::new();
        query.visit_tables_mut(&mut |factor, is_cte| {
            if let kumosql_sql::TableFactor::Table { name, alias, .. } = factor {
                if is_cte {
                    return;
                }
                let parts = name.parts();
                let own = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| parts.last().cloned());
                aliases.extend(own.map(|s| s.to_ascii_lowercase()));
            }
        });
        let mut out = PinnedQuery::default();
        let mut ambiguous = false;
        query.visit_tables_mut(&mut |factor, is_cte| {
            let kumosql_sql::TableFactor::Table {
                name, system_time, ..
            } = factor
            else {
                return;
            };
            if is_cte {
                return;
            }
            let parts = name.parts();
            if parts.len() == 2 && aliases.contains(&parts[0].to_ascii_lowercase()) {
                ambiguous = true;
                return;
            }
            let wildcard = parts.last().is_some_and(|p| p.contains('*'));
            let info = parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case("INFORMATION_SCHEMA"));
            if wildcard || info {
                out.skipped += 1;
            } else if system_time.is_some() {
                out.already_pinned += 1;
            } else {
                *system_time = Some(expr.clone());
                out.pinned += 1;
            }
        });
        if ambiguous {
            return Err(ReconcileSqlError::AmbiguousTableReference);
        }
        out.sql = kumosql_sql::query_to_sql(&query);
        Ok(out)
    }
}

/// A query after [`SnapshotPin::pin_query`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PinnedQuery {
    pub sql: String,
    /// Reads that received the clause.
    pub pinned: usize,
    /// Reads that already had their own `FOR SYSTEM_TIME`.
    pub already_pinned: usize,
    /// `INFORMATION_SCHEMA` and wildcard-table reads, which time travel does not cover.
    pub skipped: usize,
}

/// How a numeric tolerance is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToleranceMode {
    /// `ABS(a - b) <= t`
    Absolute,
    /// `ABS(a - b) <= t * GREATEST(ABS(a), ABS(b))`
    Relative,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NumericTolerance {
    pub value: f64,
    pub mode: ToleranceMode,
}

impl NumericTolerance {
    pub fn new(value: f64, mode: ToleranceMode) -> Result<Self, ReconcileSqlError> {
        if !value.is_finite() || value < 0.0 {
            return Err(ReconcileSqlError::InvalidTolerance);
        }
        Ok(NumericTolerance { value, mode })
    }

    fn literal(&self) -> String {
        format!("{:e}", self.value)
    }

    /// The condition "`a` and `b` agree within this tolerance" over two numeric expressions.
    pub fn bound(&self, a: &str, b: &str) -> String {
        match self.mode {
            ToleranceMode::Absolute => format!("ABS({a} - {b}) <= {}", self.literal()),
            ToleranceMode::Relative => format!(
                "ABS({a} - {b}) <= {} * GREATEST(ABS({a}), ABS({b}))",
                self.literal()
            ),
        }
    }

    fn describe(&self) -> String {
        let mode = match self.mode {
            ToleranceMode::Absolute => "absolute: ABS(a - b) <= t",
            ToleranceMode::Relative => "relative: ABS(a - b) <= t * GREATEST(ABS(a), ABS(b))",
        };
        format!("t = {}, {mode}", self.literal())
    }
}

/// Everything optional about the generated SQL. The default asks for nothing and yields the plain
/// bag verifier.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileOptions {
    pub snapshot: Option<SnapshotPin>,
    /// Business key columns. Empty: whole-row bag comparison.
    pub key: Vec<String>,
    pub tolerance: Option<NumericTolerance>,
    /// Column name (any case) to BigQuery type text. A column not listed has an unknown type.
    pub column_types: BTreeMap<String, String>,
    /// The output columns of both queries, when a query does not name them (`SELECT *`).
    pub columns: Option<Vec<String>>,
    /// Columns left out of the comparison.
    pub ignore_columns: Vec<String>,
    /// Differing keys to sample; `0` selects no key value at all.
    pub sample_limit: usize,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        ReconcileOptions {
            snapshot: None,
            key: Vec::new(),
            tolerance: None,
            column_types: BTreeMap::new(),
            columns: None,
            ignore_columns: Vec::new(),
            sample_limit: 5,
        }
    }
}

impl ReconcileOptions {
    /// Copy the declared column types of `table` from a schema.
    pub fn with_schema_types(mut self, schema: &ProverSchema, table: &str) -> Self {
        if let Some(t) = schema.table(table) {
            for (column, ty) in &t.types {
                self.column_types
                    .insert(column.to_ascii_lowercase(), ty.clone());
            }
        }
        self
    }

    fn plain(&self) -> bool {
        self.snapshot.is_none() && self.key.is_empty() && self.tolerance.is_none()
    }
}

/// The generated SQL and what was decided while writing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileSql {
    pub sql: String,
    pub keyed: bool,
    /// Columns compared (keyed mode).
    pub compared: Vec<String>,
    /// Columns the tolerance applies to.
    pub tolerance_columns: Vec<String>,
    /// Columns compared exactly because their type is unknown while a tolerance was requested.
    pub exact_unknown_type: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Float,
    Decimal,
    Complex,
    Other,
    Unknown,
}

fn kind_of(types: &BTreeMap<String, String>, column: &str) -> Kind {
    let Some(ty) = types.get(&column.to_ascii_lowercase()) else {
        return Kind::Unknown;
    };
    let upper = ty.trim().to_ascii_uppercase();
    let base = upper
        .split(['(', '<', ' '])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    match base.as_str() {
        "FLOAT64" | "FLOAT" | "DOUBLE" => Kind::Float,
        "NUMERIC" | "DECIMAL" | "BIGNUMERIC" | "BIGDECIMAL" => Kind::Decimal,
        "ARRAY" | "STRUCT" | "RECORD" | "JSON" | "GEOGRAPHY" | "RANGE" => Kind::Complex,
        "" => Kind::Unknown,
        _ => Kind::Other,
    }
}

fn safe_name(name: &str) -> Result<(), ReconcileSqlError> {
    if name.is_empty()
        || name.to_ascii_lowercase().starts_with("kumo_")
        || name
            .chars()
            .any(|c| c == '`' || c == '\\' || c.is_control())
    {
        return Err(ReconcileSqlError::UnsafeName(
            name.chars().take(40).collect(),
        ));
    }
    Ok(())
}

fn q(name: &str) -> String {
    format!("`{name}`")
}

/// One read-only query, with its statement delimiters (never its comments or literals) removed.
fn embed(sql: &str, side: &'static str) -> Result<String, ReconcileSqlError> {
    let sql = sql.trim();
    if sql.contains("${") {
        return Err(ReconcileSqlError::Templated(side));
    }
    kumosql_sql::validate_readonly_query(sql).map_err(|_| ReconcileSqlError::NotReadOnly(side))?;
    let mut query = sql.to_owned();
    let tokens = kumosql_sql::tokenize(sql).map_err(|_| ReconcileSqlError::NotReadOnly(side))?;
    for token in tokens.iter().rev() {
        if token.text == ";" {
            query.replace_range(token.span.start..token.span.end, " ");
        }
    }
    Ok(query)
}

fn check_names(query: &str) -> Result<(), ReconcileSqlError> {
    let parsed =
        kumosql_sql::parse_query(query).map_err(|_| ReconcileSqlError::NotReadOnly("keyed"))?;
    for table in parsed.referenced_tables() {
        if table.project.is_none() && table.dataset.is_none() {
            for name in [L, R, J, C, SRC] {
                if table.name.eq_ignore_ascii_case(name) {
                    return Err(ReconcileSqlError::NameCollision(name));
                }
            }
        }
    }
    Ok(())
}

fn output_names(
    query: &str,
    side: &'static str,
    columns: &Option<Vec<String>>,
) -> Result<Vec<String>, ReconcileSqlError> {
    let names = match columns {
        Some(c) => c.clone(),
        None => kumosql_sql::parse_query(query)
            .ok()
            .and_then(|q| q.output_names())
            .ok_or(ReconcileSqlError::UnknownColumns(side))?,
    };
    let mut seen = BTreeSet::new();
    for n in &names {
        safe_name(n)?;
        if !seen.insert(n.to_ascii_lowercase()) {
            return Err(ReconcileSqlError::DuplicateColumn(n.clone()));
        }
    }
    Ok(names)
}

/// The SQL text of "column `a` and column `b` differ" for one compared column, ignoring presence.
fn difference(kind: Kind, a: &str, b: &str, tolerance: Option<&NumericTolerance>) -> String {
    match kind {
        Kind::Float => {
            let mut agree = format!(
                "({a} IS NULL AND {b} IS NULL) OR {a} = {b} OR (IS_NAN({a}) AND IS_NAN({b}))"
            );
            if let Some(t) = tolerance {
                agree.push_str(&format!(
                    " OR (NOT IS_NAN({a}) AND NOT IS_NAN({b}) AND NOT IS_INF({a}) AND NOT IS_INF({b}) AND {})",
                    t.bound(a, b)
                ));
            }
            format!("NOT COALESCE({agree}, FALSE)")
        }
        Kind::Decimal => {
            let mut agree = format!("({a} IS NULL AND {b} IS NULL) OR {a} = {b}");
            if let Some(t) = tolerance {
                agree.push_str(&format!(" OR {}", t.bound(a, b)));
            }
            format!("NOT COALESCE({agree}, FALSE)")
        }
        Kind::Complex => format!("TO_JSON_STRING({a}) IS DISTINCT FROM TO_JSON_STRING({b})"),
        Kind::Other | Kind::Unknown => format!("{a} IS DISTINCT FROM {b}"),
    }
}

fn backticked(names: &[String]) -> String {
    names.iter().map(|n| q(n)).collect::<Vec<_>>().join(", ")
}

/// Write the reconciliation SQL for two read-only queries.
///
/// With default options this is [`build_bag_verifier_sql`](crate::build_bag_verifier_sql) exactly.
pub fn build_reconcile_sql(
    left: &str,
    right: &str,
    options: &ReconcileOptions,
) -> Result<ReconcileSql, ReconcileSqlError> {
    if options.plain() {
        let sql = crate::build_bag_verifier_sql(left, right)
            .ok_or(ReconcileSqlError::NotReadOnly("left or right"))?;
        return Ok(ReconcileSql {
            sql,
            keyed: false,
            compared: Vec::new(),
            tolerance_columns: Vec::new(),
            exact_unknown_type: Vec::new(),
            notes: Vec::new(),
        });
    }
    if options.key.is_empty() && options.tolerance.is_some() {
        return Err(ReconcileSqlError::ToleranceNeedsKey);
    }
    let mut left = embed(left, "left")?;
    let mut right = embed(right, "right")?;
    let mut header = vec![
        "-- KumoSQL reconciliation SQL: read-only, generated offline, never run by KumoSQL"
            .to_string(),
    ];
    let mut notes = Vec::new();
    if let Some(pin) = &options.snapshot {
        let l = pin.pin_query(&left)?;
        let r = pin.pin_query(&right)?;
        header.push(format!(
            "-- snapshot: {} on every base-table read (pinned: {} left, {} right; already pinned: {} left, {} right; not coverable: {} left, {} right)",
            pin.clause(), l.pinned, r.pinned, l.already_pinned, r.already_pinned, l.skipped, r.skipped
        ));
        if matches!(pin.as_of(), AsOf::Parameter) {
            header.push("-- bind the query parameter @as_of (TIMESTAMP) when running".to_string());
        }
        if l.pinned + r.pinned == 0 {
            notes.push("no base-table read was pinned".to_string());
        }
        left = l.sql;
        right = r.sql;
    }
    if options.key.is_empty() {
        let sql = crate::build_bag_verifier_sql(&left, &right)
            .ok_or(ReconcileSqlError::NotReadOnly("left or right"))?;
        let sql = format!("{}\n{sql}", header.join("\n"));
        finish(&sql)?;
        return Ok(ReconcileSql {
            sql,
            keyed: false,
            compared: Vec::new(),
            tolerance_columns: Vec::new(),
            exact_unknown_type: Vec::new(),
            notes,
        });
    }
    check_names(&left)?;
    check_names(&right)?;

    let lnames = output_names(&left, "left", &options.columns)?;
    let rnames = output_names(&right, "right", &options.columns)?;
    let has = |names: &[String], c: &str| names.iter().any(|n| n.eq_ignore_ascii_case(c));
    let mut key: Vec<String> = Vec::new();
    for k in &options.key {
        safe_name(k)?;
        if key.iter().any(|x| x.eq_ignore_ascii_case(k)) {
            return Err(ReconcileSqlError::DuplicateColumn(k.clone()));
        }
        for (side, names) in [("left", &lnames), ("right", &rnames)] {
            if !has(names, k) {
                return Err(ReconcileSqlError::MissingKeyColumn {
                    side,
                    column: k.clone(),
                });
            }
        }
        key.push(k.clone());
    }
    let ignored = |c: &str| {
        options
            .ignore_columns
            .iter()
            .any(|i| i.eq_ignore_ascii_case(c))
    };
    let skip = |c: &String| has(&key, c) || ignored(c);
    let compared: Vec<String> = lnames
        .iter()
        .filter(|c| !skip(c) && has(&rnames, c))
        .cloned()
        .collect();
    let only_left: Vec<String> = lnames
        .iter()
        .filter(|c| !skip(c) && !has(&rnames, c))
        .cloned()
        .collect();
    let only_right: Vec<String> = rnames
        .iter()
        .filter(|c| !skip(c) && !has(&lnames, c))
        .cloned()
        .collect();

    let mut tolerance_columns = Vec::new();
    let mut exact_unknown = Vec::new();
    let kinds: Vec<Kind> = compared
        .iter()
        .map(|c| kind_of(&options.column_types, c))
        .collect();
    for (c, kind) in compared.iter().zip(&kinds) {
        match (kind, options.tolerance.is_some()) {
            (Kind::Float | Kind::Decimal, true) => tolerance_columns.push(c.clone()),
            (Kind::Unknown, true) => exact_unknown.push(c.clone()),
            _ => {}
        }
    }

    header.push(format!("-- key: {}", backticked(&key)));
    header.push(
        "-- one row per key on each side; a NULL key never matches and is reported as null_key_left / null_key_right"
            .to_string(),
    );
    header.push(
        "-- a key that repeats on a side is reported as duplicate_key; its presence and values are not compared"
            .to_string(),
    );
    header.push(
        "-- classes: match, value_differs, missing_right (left only), missing_left (right only), duplicate_key, null_key_left, null_key_right"
            .to_string(),
    );
    header.push(format!(
        "-- compared columns: {}",
        if compared.is_empty() {
            "(none)".to_string()
        } else {
            backticked(&compared)
        }
    ));
    if let Some(t) = &options.tolerance {
        header.push(format!(
            "-- numeric tolerance ({}) applies to FLOAT64 and NUMERIC columns only: {}",
            t.describe(),
            if tolerance_columns.is_empty() {
                "(no compared column is known to be numeric)".to_string()
            } else {
                backticked(&tolerance_columns)
            }
        ));
        header.push(
            "-- FLOAT64: NaN agrees only with NaN, an infinity only with the same infinity; all other columns are exact"
                .to_string(),
        );
        if !exact_unknown.is_empty() {
            header.push(format!(
                "-- compared exactly because their type is unknown: {}",
                backticked(&exact_unknown)
            ));
        }
    }
    if !only_left.is_empty() {
        header.push(format!(
            "-- only in the left query (not compared): {}",
            backticked(&only_left)
        ));
    }
    if !only_right.is_empty() {
        header.push(format!(
            "-- only in the right query (not compared): {}",
            backticked(&only_right)
        ));
    }

    let on = key
        .iter()
        .map(|k| format!("l.{} = r.{}", q(k), q(k)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let side = |name: &str, query: &str| {
        let values: String = compared
            .iter()
            .map(|c| format!(", ANY_VALUE({}) AS {}", q(c), q(c)))
            .collect();
        format!(
            "{name} AS (\n  SELECT {keys}, COUNT(*) AS kumo_n{values}\n  FROM (\n    {query}\n  ) AS {SRC}\n  GROUP BY {keys}\n)",
            keys = backticked(&key)
        )
    };
    let mut j_cols: Vec<String> = key
        .iter()
        .map(|k| format!("COALESCE(l.{0}, r.{0}) AS {0}", q(k)))
        .collect();
    j_cols.push("l.kumo_n AS kumo_ln".into());
    j_cols.push("r.kumo_n AS kumo_rn".into());
    for (i, (c, kind)) in compared.iter().zip(&kinds).enumerate() {
        let a = format!("l.{}", q(c));
        let b = format!("r.{}", q(c));
        let tol = options.tolerance.as_ref();
        j_cols.push(format!(
            "IF(l.kumo_n = 1 AND r.kumo_n = 1, {}, FALSE) AS kumo_d{i}",
            difference(*kind, &a, &b, tol)
        ));
    }
    let null_key = key
        .iter()
        .map(|k| format!("{} IS NULL", q(k)))
        .collect::<Vec<_>>()
        .join(" OR ");
    let any_diff = if compared.is_empty() {
        "FALSE".to_string()
    } else {
        (0..compared.len())
            .map(|i| format!("kumo_d{i}"))
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    let differing = if compared.is_empty() {
        "ARRAY<STRING>[]".to_string()
    } else {
        format!(
            "ARRAY(SELECT n FROM UNNEST([{}]) AS n WHERE n IS NOT NULL)",
            compared
                .iter()
                .enumerate()
                .map(|(i, c)| format!(
                    "IF(kumo_d{i}, {}, NULL)",
                    kumosql_sql::quote_string_literal(c)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut summary: Vec<String> = vec![
        "COUNTIF(kumo_ln IS NOT NULL) AS left_keys".into(),
        "COUNTIF(kumo_rn IS NOT NULL) AS right_keys".into(),
    ];
    for class in [
        "match",
        "value_differs",
        "missing_right",
        "missing_left",
        "duplicate_key",
        "null_key_left",
        "null_key_right",
    ] {
        let alias = if class == "match" { "matched" } else { class };
        summary.push(format!("COUNTIF(kumo_class = '{class}') AS {alias}"));
    }
    summary.push("COUNTIF(kumo_ln > 1) AS duplicate_keys_left".into());
    summary.push("COUNTIF(kumo_rn > 1) AS duplicate_keys_right".into());
    summary.push(if compared.is_empty() {
        "ARRAY<STRUCT<column_name STRING, keys_differing INT64>>[] AS column_differences".into()
    } else {
        format!(
            "[{}] AS column_differences",
            compared
                .iter()
                .enumerate()
                .map(|(i, c)| format!(
                    "STRUCT({} AS column_name, COUNTIF(kumo_class = 'value_differs' AND kumo_d{i}) AS keys_differing)",
                    kumosql_sql::quote_string_literal(c)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    if options.sample_limit > 0 {
        let key_struct = format!("STRUCT({})", backticked(&key));
        summary.push(format!(
            "ARRAY_AGG(IF(kumo_class != 'match', STRUCT(kumo_class AS difference, {key_struct} AS `key`, kumo_dc AS differing_columns), NULL) IGNORE NULLS ORDER BY kumo_class, TO_JSON_STRING({key_struct}) LIMIT {}) AS sample_keys",
            options.sample_limit
        ));
    }
    let sql = format!(
        "{header}\nWITH {l},\n{r},\n{J} AS (\n  SELECT {j_cols}\n  FROM {L} AS l\n  FULL OUTER JOIN {R} AS r ON {on}\n),\n{C} AS (\n  SELECT *,\n    CASE\n      WHEN ({null_key}) AND kumo_rn IS NULL THEN 'null_key_left'\n      WHEN ({null_key}) THEN 'null_key_right'\n      WHEN kumo_ln > 1 OR kumo_rn > 1 THEN 'duplicate_key'\n      WHEN kumo_rn IS NULL THEN 'missing_right'\n      WHEN kumo_ln IS NULL THEN 'missing_left'\n      WHEN {any_diff} THEN 'value_differs'\n      ELSE 'match'\n    END AS kumo_class,\n    {differing} AS kumo_dc\n  FROM {J}\n)\nSELECT\n  {summary}\nFROM {C}",
        header = header.join("\n"),
        l = side(L, &left),
        r = side(R, &right),
        j_cols = j_cols.join(",\n    "),
        summary = summary.join(",\n  "),
    );
    finish(&sql)?;
    Ok(ReconcileSql {
        sql,
        keyed: true,
        compared,
        tolerance_columns,
        exact_unknown_type: exact_unknown,
        notes,
    })
}

/// The generated text must itself be one read-only query.
fn finish(sql: &str) -> Result<(), ReconcileSqlError> {
    let chars = sql.chars().count();
    if chars > kumosql_sql::validation::MAX_READONLY_QUERY_CHARS {
        return Err(ReconcileSqlError::TooLong(chars));
    }
    kumosql_sql::validate_readonly_query(sql).map_err(|_| ReconcileSqlError::NotReadOnlyOutput)
}

impl NumericTolerance {
    /// Read a flag value: `abs:1e-6` (absolute), `rel:1e-6` (relative) or a bare number
    /// (absolute).
    pub fn parse(text: &str) -> Result<Self, ReconcileSqlError> {
        let text = text.trim();
        let (mode, number) = match text.split_once(':') {
            Some((m, n)) if m.eq_ignore_ascii_case("abs") => (ToleranceMode::Absolute, n),
            Some((m, n)) if m.eq_ignore_ascii_case("rel") => (ToleranceMode::Relative, n),
            Some(_) => return Err(ReconcileSqlError::InvalidTolerance),
            None => (ToleranceMode::Absolute, text),
        };
        let value: f64 = number
            .trim()
            .parse()
            .map_err(|_| ReconcileSqlError::InvalidTolerance)?;
        Self::new(value, mode)
    }
}

/// Column name (lower case) to type for every column of `schema` whose declared type is the same
/// in every table that has it. A name typed differently in two tables is left out (its type is
/// then unknown), because an output column of a query does not say which table it came from.
pub fn column_types_from_schema(schema: &ProverSchema) -> BTreeMap<String, String> {
    let mut seen: BTreeMap<String, Option<String>> = BTreeMap::new();
    for table in schema.tables.values() {
        for (column, ty) in &table.types {
            let slot = seen
                .entry(column.to_ascii_lowercase())
                .or_insert_with(|| Some(ty.clone()));
            if slot.as_ref().is_some_and(|t| !t.eq_ignore_ascii_case(ty)) {
                *slot = None;
            }
        }
    }
    seen.into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect()
}
