//! Shared validation, quoting, and Dataform SQLX assertion emission helpers for typed contracts.

use std::path::Path;

use kumosql_sql::quote::quote_backtick_ident_strict;
use serde::{Deserialize, Serialize};

/// Longest contract ID accepted, in characters.
pub const MAX_CONTRACT_ID_CHARS: usize = 128;
/// Longest owner string accepted, in characters.
pub const MAX_OWNER_CHARS: usize = 128;
/// Longest description accepted, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 1024;
/// Longest single SQL predicate expression accepted, in bytes.
pub const MAX_PREDICATE_BYTES: usize = 4096;
/// Longest contract document accepted, in bytes.
pub const MAX_CONTRACT_DOCUMENT_BYTES: usize = 1024 * 1024;

/// A Dataform SQLX assertion file (`type: "assertion"`) generated from a typed contract.
///
/// The text is returned in memory and never written to disk or executed against a warehouse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractAssertion {
    /// The contract identifier that produced this assertion.
    pub contract_id: String,
    /// The Dataform assertion action name (`[A-Za-z_][A-Za-z0-9_]*`).
    pub name: String,
    /// Suggested file name (`<name>.sqlx`), conventionally placed in `definitions/assertions/`.
    pub file_name: String,
    /// Human-readable assertion description.
    pub description: String,
    /// The standalone read-only BigQuery violation SQL query (zero rows means the contract holds).
    pub sql: String,
    /// Complete Dataform `.sqlx` source (`config { type: "assertion", ... }` followed by the query).
    pub source: String,
}

/// Validates a non-empty printable identifier/label without ASCII control characters.
pub(crate) fn validate_bounded_text(
    value: &str,
    max_chars: usize,
    field: &str,
) -> Result<(), (String, String)> {
    if value.trim().is_empty() {
        return Err((field.to_owned(), "must not be empty".to_owned()));
    }
    if value.chars().count() > max_chars {
        return Err((
            field.to_owned(),
            format!("must be at most {max_chars} characters"),
        ));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err((
            field.to_owned(),
            "must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

/// Validates an optional description (may contain newlines, rejects other control chars).
pub(crate) fn validate_description(value: &str) -> Result<(), (String, String)> {
    if value.trim().is_empty() {
        return Err(("description".to_owned(), "must not be empty".to_owned()));
    }
    if value.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err((
            "description".to_owned(),
            format!("must be at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err((
            "description".to_owned(),
            "must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

/// Strict SQL column identifier: `[A-Za-z_][A-Za-z0-9_]*`, max 128 chars.
pub(crate) fn is_valid_column_ident(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validates and backtick-quotes a strict column identifier without echoing unsafe text.
pub(crate) fn quote_column(name: &str, field: &str) -> Result<String, (String, String)> {
    if !is_valid_column_ident(name) {
        return Err((
            field.to_owned(),
            "must be a valid unquoted SQL column identifier".to_owned(),
        ));
    }
    quote_backtick_ident_strict(name)
        .map_err(|_| (field.to_owned(), "unsafe SQL column identifier".to_owned()))
}

fn is_valid_project_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.len() > 128 {
        return false;
    }
    let mut chars = seg.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Validates a canonical unquoted table identifier with 1, 2, or 3 dot-separated segments
/// (`table`, `dataset.table`, or `project.dataset.table`).
pub(crate) fn validate_table_ident(table: &str, field: &str) -> Result<(), (String, String)> {
    if table.is_empty() || table.len() > 384 {
        return Err((
            field.to_owned(),
            "must be an unquoted table, dataset.table, or project.dataset.table identifier"
                .to_owned(),
        ));
    }
    let parts: Vec<&str> = table.split('.').collect();
    let ok = match parts.as_slice() {
        [t] => is_valid_column_ident(t),
        [d, t] => is_valid_column_ident(d) && is_valid_column_ident(t),
        [p, d, t] => {
            is_valid_project_segment(p) && is_valid_column_ident(d) && is_valid_column_ident(t)
        }
        _ => false,
    };
    if !ok || quote_backtick_ident_strict(table).is_err() {
        return Err((
            field.to_owned(),
            "must be an unquoted table, dataset.table, or project.dataset.table identifier"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Validates and backtick-quotes a canonical 1-, 2-, or 3-segment table path.
pub(crate) fn quote_table(table: &str, field: &str) -> Result<String, (String, String)> {
    validate_table_ident(table, field)?;
    quote_backtick_ident_strict(table).map_err(|_| {
        (
            field.to_owned(),
            "must be an unquoted table identifier".to_owned(),
        )
    })
}

/// Validates a SQL boolean predicate expression as a single read-only expression without
/// trailing tokens, semicolons, or DML/DDL subqueries.
pub(crate) fn validate_readonly_predicate(
    expr: &str,
    table_ident: &str,
    field: &str,
) -> Result<(), (String, String)> {
    if expr.trim().is_empty() {
        return Err((field.to_owned(), "must not be empty".to_owned()));
    }
    if expr.len() > MAX_PREDICATE_BYTES {
        return Err((
            field.to_owned(),
            format!("must be at most {MAX_PREDICATE_BYTES} bytes"),
        ));
    }
    if expr.contains(';') {
        return Err((
            field.to_owned(),
            "must be a single SQL predicate expression without semicolons".to_owned(),
        ));
    }
    kumosql_sql::parse_expr(expr).map_err(|_| {
        (
            field.to_owned(),
            "must be a valid SQL predicate expression".to_owned(),
        )
    })?;
    let quoted_table = quote_table(table_ident, "table")?;
    let probe = format!("SELECT 1 FROM {quoted_table} WHERE ({expr})");
    kumosql_sql::validate_generated_readonly_query(&probe).map_err(|_| {
        (
            field.to_owned(),
            "must be a read-only SQL predicate expression".to_owned(),
        )
    })?;
    Ok(())
}

/// Validates that a generated SQL query is a single read-only SELECT statement.
pub(crate) fn ensure_generated_readonly(sql: &str) -> Result<(), (String, String)> {
    kumosql_sql::validate_generated_readonly_query(sql).map_err(|_| {
        (
            "sql".to_owned(),
            "generated query failed single-statement read-only validation".to_owned(),
        )
    })
}

/// Checks document size against [`MAX_CONTRACT_DOCUMENT_BYTES`].
pub(crate) fn check_doc_size(text: &str) -> Result<(), (String, String)> {
    if text.len() > MAX_CONTRACT_DOCUMENT_BYTES {
        return Err((
            "$".to_owned(),
            format!("contract document exceeds {MAX_CONTRACT_DOCUMENT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Returns `true` when `source` has one of the given file extensions (ASCII case-insensitive).
pub(crate) fn has_extension(source: &str, exts: &[&str]) -> bool {
    Path::new(source)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Whether a document is read as JSON rather than YAML: as its `.json`, `.yaml` or `.yml`
/// extension says, else by a leading `{` or `[` (after whitespace and an optional BOM).
pub(crate) fn reads_as_json(source: &str, text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    has_extension(source, &["json"])
        || (!has_extension(source, &["yaml", "yml"]) && text.starts_with(['{', '[']))
}

/// Privacy-safe classification of a JSON parse error (never echoes input values).
pub(crate) fn json_error_detail(err: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let class = match err.classify() {
        Category::Eof => "unexpected end of input",
        Category::Syntax => "syntax error",
        Category::Data => "invalid value, type, or unknown field",
        Category::Io => "input error",
    };
    format!(
        "not valid JSON (line {}, column {}): {class}",
        err.line(),
        err.column()
    )
}

/// Privacy-safe classification of a YAML parse error (never echoes input values).
pub(crate) fn yaml_error_detail(err: &serde_yaml::Error) -> String {
    let place = match err.location() {
        Some(loc) => format!(" (line {}, column {})", loc.line(), loc.column()),
        None => String::new(),
    };
    let raw = err.to_string();
    let class = if raw.starts_with("EOF while parsing") {
        "unexpected end of input"
    } else if raw.contains("more than one document") {
        "multiple YAML documents are not supported"
    } else if raw.contains("unknown field") {
        "unknown field"
    } else if raw.contains("missing field") {
        "missing required field"
    } else {
        "syntax error or invalid value"
    };
    format!("not valid YAML{place}: {class}")
}

/// Strips newlines and control characters so a label cannot break out of a SQL `--` comment.
pub(crate) fn comment_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || c == '\n' || c == '\r' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Validates an explicit Dataform assertion name (`[A-Za-z_][A-Za-z0-9_]*`).
pub(crate) fn validate_assertion_name(name: &str) -> Result<(), (String, String)> {
    if !is_valid_column_ident(name) {
        return Err((
            "assertion_name".to_owned(),
            "assertion name must use ASCII letters, digits, and underscores and not start with a digit".to_owned(),
        ));
    }
    Ok(())
}

/// Derives a valid Dataform assertion name from a contract kind prefix and ID.
pub(crate) fn derive_assertion_name(prefix: &str, id: &str) -> String {
    let mut name = String::with_capacity(prefix.len() + 1 + id.len());
    name.push_str(prefix);
    name.push('_');
    let mut prev_underscore = true;
    for c in id.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            name.push('_');
            prev_underscore = true;
        }
    }
    while name.ends_with('_') {
        name.pop();
    }
    if name.len() <= prefix.len() {
        format!("{prefix}_assertion")
    } else if name.len() > 128 {
        name.truncate(128);
        while name.ends_with('_') {
            name.pop();
        }
        name
    } else {
        name
    }
}

/// Renders a validated read-only SQL query into a Dataform `.sqlx` assertion document.
pub(crate) fn build_sqlx_assertion(
    contract_id: &str,
    prefix: &str,
    assertion_name: Option<&str>,
    kind_label: &str,
    description: &str,
    sql: String,
) -> Result<ContractAssertion, (String, String)> {
    let name = match assertion_name {
        Some(n) => {
            validate_assertion_name(n)?;
            n.to_owned()
        }
        None => derive_assertion_name(prefix, contract_id),
    };
    let header = format!(
        "-- KumoSQL contract assertion\n\
         -- kind: {kind_label}\n\
         -- id: {}\n\
         -- meaning: {}\n\
         -- Zero rows: the contract holds on this data.\n\
         -- Generated text only. KumoSQL does not run it.\n",
        comment_text(contract_id),
        comment_text(description),
    );
    let body = format!("{header}{sql}\n");
    if body.contains("${") || body.contains('\\') {
        return Err((
            "sql".to_owned(),
            "generated assertion contains characters Dataform SQLX could reinterpret".to_owned(),
        ));
    }
    let desc_json = serde_json::to_string(&format!(
        "KumoSQL contract assertion, zero rows expected: {}",
        comment_text(description)
    ))
    .expect("serializing a string cannot fail");
    let source = format!(
        "config {{\n  type: \"assertion\",\n  name: \"{name}\",\n  description: {desc_json},\n}}\n\n{body}"
    );
    Ok(ContractAssertion {
        contract_id: contract_id.to_owned(),
        file_name: format!("{name}.sqlx"),
        name,
        description: description.to_owned(),
        sql,
        source,
    })
}

/// Parses a JSON value strictly (rejecting unknown fields via serde's `deny_unknown_fields`)
/// with privacy-safe error reporting.
pub(crate) fn parse_json_strict<T: serde::de::DeserializeOwned>(
    text: &str,
) -> Result<T, (String, String)> {
    check_doc_size(text)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(text).map_err(|e| ("$".to_owned(), json_error_detail(&e)))
}

/// Parses a YAML value strictly (rejecting unknown fields via serde's `deny_unknown_fields`)
/// with privacy-safe error reporting.
pub(crate) fn parse_yaml_strict<T: serde::de::DeserializeOwned>(
    text: &str,
) -> Result<T, (String, String)> {
    check_doc_size(text)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Err((
            "$".to_owned(),
            "not valid YAML: unexpected end of input".to_owned(),
        ));
    }
    serde_yaml::from_str(text).map_err(|e| ("$".to_owned(), yaml_error_detail(&e)))
}

// ------------------------------------------------------------ column expressions and side CTEs

/// A validated column name or scalar SQL expression over the columns of one table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColumnExpr {
    /// The column name when the text is a bare identifier.
    pub bare: Option<String>,
    /// The SQL to emit: the quoted column, or the parenthesized expression as KumoSQL prints it
    /// (comments and layout of the source text are not carried over).
    pub sql: String,
    /// Lower-case names of the columns the expression reads, in first-use order.
    pub columns: Vec<String>,
}

fn has_disallowed_control(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

/// The lower-case columns an expression reads (unqualified identifiers outside subqueries), or
/// the reason it cannot be used as a per-row column expression.
fn expression_columns(
    expr: &kumosql_sql::ast::Expr,
    allow_subqueries: bool,
    allow_aggregates: bool,
) -> Result<Vec<String>, &'static str> {
    use kumosql_sql::ast::Expr;
    use kumosql_sql::ast::FunctionArg;
    use std::ops::ControlFlow;
    let mut columns: Vec<String> = Vec::new();
    let mut problem: Option<&'static str> = None;
    // date-part keywords (`MONTH` in `DATE_TRUNC(d, MONTH)`, `YEAR` in `EXTRACT(YEAR FROM d)`)
    // parse as identifiers: the walk is pre-order, so their parent marks them first
    let mut date_parts: Vec<*const Expr> = Vec::new();
    let _ = kumosql_sql::expr_walk::walk_expr_cf(expr, false, &mut |e| {
        match e {
            Expr::Extract { part, .. } => date_parts.push(&**part as *const Expr),
            Expr::Function(f) => {
                let name = f.name.dotted().to_ascii_uppercase();
                if name.contains("DATE") || name.contains("TIME") || name.contains("LAST_DAY") {
                    for arg in &f.args {
                        if let FunctionArg::Expr(a @ Expr::Identifier(id)) = arg {
                            if kumosql_sql::catalog::is_date_part(&id.value) {
                                date_parts.push(a as *const Expr);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        match e {
            Expr::Identifier(_) if date_parts.contains(&(e as *const Expr)) => {}
            Expr::Identifier(id) => {
                let lower = id.value.to_ascii_lowercase();
                if !columns.contains(&lower) {
                    columns.push(lower);
                }
            }
            Expr::CompoundIdentifier(_) => {
                problem = Some("must name columns without a table qualifier or field path");
            }
            Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
            | Expr::InSubquery { .. }
                if !allow_subqueries =>
            {
                problem = Some("must not contain a subquery");
            }
            Expr::Lambda { .. } => problem = Some("must not contain a lambda"),
            Expr::Parameter(_) => problem = Some("must not contain a query parameter"),
            Expr::Function(f) => {
                let name = f.name.dotted().to_ascii_uppercase();
                let name = name.strip_prefix("SAFE.").unwrap_or(&name).to_string();
                if f.over.is_some() || kumosql_sql::catalog::is_window_name(&name) {
                    problem = Some("must not use a window function");
                } else if !allow_aggregates && kumosql_sql::catalog::is_aggregate_name(&name) {
                    problem =
                        Some("must not aggregate (declare `aggregate` on the mapping instead)");
                } else if kumosql_sql::catalog::is_volatile_function(&name) {
                    // a reconciliation over it would not be repeatable
                    problem = Some("must not call a nondeterministic function");
                }
            }
            _ => {}
        }
        if problem.is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    match problem {
        Some(p) => Err(p),
        None => Ok(columns),
    }
}

/// Validates `text` as a column name or a deterministic, read-only scalar SQL expression over the
/// unqualified columns of `table_ident` (no subquery, aggregate, window function, parameter or
/// table qualifier), and returns how to emit it.
pub(crate) fn parse_column_expr(
    text: &str,
    table_ident: &str,
    field: &str,
) -> Result<ColumnExpr, (String, String)> {
    if is_valid_column_ident(text) {
        return Ok(ColumnExpr {
            bare: Some(text.to_owned()),
            sql: quote_column(text, field)?,
            columns: vec![text.to_ascii_lowercase()],
        });
    }
    if text.trim().is_empty() {
        return Err((field.to_owned(), "must not be empty".to_owned()));
    }
    if text.len() > MAX_PREDICATE_BYTES {
        return Err((
            field.to_owned(),
            format!("must be at most {MAX_PREDICATE_BYTES} bytes"),
        ));
    }
    if text.contains(';') || has_disallowed_control(text) {
        return Err((
            field.to_owned(),
            "must be one SQL expression without semicolons or control characters".to_owned(),
        ));
    }
    let parsed = kumosql_sql::parse_expr(text).map_err(|_| {
        (
            field.to_owned(),
            "must be a column name or a valid SQL expression".to_owned(),
        )
    })?;
    let columns = expression_columns(&parsed, false, false)
        .map_err(|why| (field.to_owned(), why.to_owned()))?;
    let sql = format!("({})", kumosql_sql::expr_to_sql(&parsed));
    let quoted_table = quote_table(table_ident, "table")?;
    let probe = format!("SELECT {sql} AS _kumosql_probe FROM {quoted_table}");
    kumosql_sql::validate_generated_readonly_query(&probe).map_err(|_| {
        (
            field.to_owned(),
            "must be a read-only SQL expression".to_owned(),
        )
    })?;
    Ok(ColumnExpr {
        bare: None,
        sql,
        columns,
    })
}

/// A validated read-only predicate over one table: the SQL to emit (as KumoSQL prints it) and the
/// lower-case columns it reads outside subqueries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScopePredicate {
    pub sql: String,
    pub columns: Vec<String>,
}

/// Validates a scope predicate like [`validate_readonly_predicate`] and returns its printed form
/// and the columns it reads.
pub(crate) fn parse_scope_predicate(
    text: &str,
    table_ident: &str,
    field: &str,
) -> Result<ScopePredicate, (String, String)> {
    validate_readonly_predicate(text, table_ident, field)?;
    let parsed = kumosql_sql::parse_expr(text).map_err(|_| {
        (
            field.to_owned(),
            "must be a valid SQL predicate expression".to_owned(),
        )
    })?;
    let columns = expression_columns(&parsed, true, true)
        .map_err(|why| (field.to_owned(), why.to_owned()))?;
    Ok(ScopePredicate {
        sql: kumosql_sql::expr_to_sql(&parsed),
        columns,
    })
}

/// The columns a validated predicate reads (unqualified identifiers outside subqueries), or
/// `None` when it cannot be read that way.
pub(crate) fn predicate_columns(text: &str) -> Option<Vec<String>> {
    let parsed = kumosql_sql::parse_expr(text).ok()?;
    expression_columns(&parsed, true, true).ok()
}

/// How the finer side of a grouped reconciliation reduces a mapped value to one per key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aggregate {
    /// `SUM(x)`.
    Sum,
    /// `MIN(x)`.
    Min,
    /// `MAX(x)`.
    Max,
    /// `AVG(x)`.
    Avg,
    /// `COUNT(x)` (non-null values).
    Count,
    /// `COUNT(DISTINCT x)`.
    CountDistinct,
    /// `LOGICAL_OR(x)`.
    LogicalOr,
    /// `LOGICAL_AND(x)`.
    LogicalAnd,
    /// `ANY_VALUE(x)`: the check also reports a key whose rows disagree on the value.
    AnyValue,
}

impl Aggregate {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg => "avg",
            Self::Count => "count",
            Self::CountDistinct => "count_distinct",
            Self::LogicalOr => "logical_or",
            Self::LogicalAnd => "logical_and",
            Self::AnyValue => "any_value",
        }
    }

    /// The aggregate applied to the emitted SQL `x`.
    pub fn apply(self, x: &str) -> String {
        match self {
            Self::Sum => format!("SUM({x})"),
            Self::Min => format!("MIN({x})"),
            Self::Max => format!("MAX({x})"),
            Self::Avg => format!("AVG({x})"),
            Self::Count => format!("COUNT({x})"),
            Self::CountDistinct => format!("COUNT(DISTINCT {x})"),
            Self::LogicalOr => format!("LOGICAL_OR({x})"),
            Self::LogicalAnd => format!("LOGICAL_AND({x})"),
            Self::AnyValue => format!("ANY_VALUE({x})"),
        }
    }
}

/// One value a reconciliation side projects.
#[derive(Clone, Debug)]
pub(crate) enum SideValue {
    /// A per-row expression (grouped sides aggregate it).
    Plain {
        sql: String,
        aggregate: Option<Aggregate>,
    },
    /// The value of one attribute row: `ANY_VALUE(IF(attr = 'name', value, NULL))`, with a
    /// duplicate check on the attribute.
    Attribute {
        attribute_column: String,
        attribute: String,
        value_sql: String,
    },
}

/// One side of a generalized reconciliation, rendered as a CTE that projects
/// `_kumosql_k<i>` (keys), `_kumosql_v<j>` (values), optionally `_kumosql_ambiguous` and
/// `TRUE AS _kumosql_present`.
#[derive(Clone, Debug)]
pub(crate) struct SideSpec {
    pub cte_name: &'static str,
    pub table_sql: String,
    pub filters: Vec<String>,
    pub keys: Vec<String>,
    pub values: Vec<SideValue>,
    /// Aggregate rows to the keys (`GROUP BY` the key expressions).
    pub grouped: bool,
}

impl SideSpec {
    /// Whether the rendered CTE carries `_kumosql_ambiguous`.
    pub fn has_ambiguity(&self) -> bool {
        self.grouped
            && self.values.iter().any(|v| {
                matches!(
                    v,
                    SideValue::Attribute { .. }
                        | SideValue::Plain {
                            aggregate: Some(Aggregate::AnyValue),
                            ..
                        }
                )
            })
    }

    pub fn render(&self) -> String {
        let mut items: Vec<String> = self
            .keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{k} AS _kumosql_k{i}"))
            .collect();
        let mut ambiguous: Vec<String> = Vec::new();
        for (j, value) in self.values.iter().enumerate() {
            let rendered = match value {
                SideValue::Plain { sql, aggregate } => match (self.grouped, aggregate) {
                    (true, Some(agg)) => {
                        if *agg == Aggregate::AnyValue {
                            ambiguous.push(format!("COUNT(DISTINCT TO_JSON_STRING({sql})) > 1"));
                        }
                        agg.apply(sql)
                    }
                    (true, None) => format!("ANY_VALUE({sql})"),
                    (false, _) => sql.clone(),
                },
                SideValue::Attribute {
                    attribute_column,
                    attribute,
                    value_sql,
                } => {
                    let lit = kumosql_sql::quote_string_literal(attribute);
                    ambiguous.push(format!("COUNTIF({attribute_column} = {lit}) > 1"));
                    format!("ANY_VALUE(IF({attribute_column} = {lit}, {value_sql}, NULL))")
                }
            };
            items.push(format!("{rendered} AS _kumosql_v{j}"));
        }
        if !ambiguous.is_empty() {
            items.push(format!(
                "({}) AS _kumosql_ambiguous",
                ambiguous.join(" OR ")
            ));
        }
        items.push("TRUE AS _kumosql_present".to_owned());
        let where_sql = if self.filters.is_empty() {
            String::new()
        } else {
            let joined = self
                .filters
                .iter()
                .map(|p| format!("({p})"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!("\n  WHERE {joined}")
        };
        let group_sql = if self.grouped && !self.keys.is_empty() {
            format!("\n  GROUP BY {}", self.keys.join(", "))
        } else {
            String::new()
        };
        format!(
            "{} AS (\n  SELECT\n    {}\n  FROM {}{where_sql}{group_sql}\n)",
            self.cte_name,
            items.join(",\n    "),
            self.table_sql
        )
    }
}

/// How two value columns are compared in a reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Comparison {
    /// Null-safe equality.
    NullSafe,
    /// Equality where both sides are non-null.
    NonNull,
}

/// `a` and `b` disagree under `comparison` and an optional absolute numeric tolerance.
pub(crate) fn mismatch_sql(
    a: &str,
    b: &str,
    tolerance: Option<f64>,
    comparison: Comparison,
) -> String {
    match (comparison, tolerance) {
        (Comparison::NullSafe, None) => format!("{a} IS DISTINCT FROM {b}"),
        (Comparison::NonNull, None) => {
            format!("({a} IS NOT NULL AND {b} IS NOT NULL AND {a} != {b})")
        }
        (Comparison::NullSafe, Some(tol)) => {
            let t = format_tolerance(tol);
            format!(
                "(({a} IS NULL) != ({b} IS NULL) OR ({a} IS NOT NULL AND {b} IS NOT NULL AND ABS(CAST({a} AS FLOAT64) - CAST({b} AS FLOAT64)) > {t}))"
            )
        }
        (Comparison::NonNull, Some(tol)) => {
            let t = format_tolerance(tol);
            format!(
                "({a} IS NOT NULL AND {b} IS NOT NULL AND ABS(CAST({a} AS FLOAT64) - CAST({b} AS FLOAT64)) > {t})"
            )
        }
    }
}

/// A float literal for a tolerance (`0.0`, `0.5`, `1.0`, `1e-9`).
pub(crate) fn format_tolerance(tol: f64) -> String {
    if tol == 0.0 {
        "0.0".to_owned()
    } else {
        let s = format!("{tol}");
        if s.contains('.') || s.contains('e') || s.contains('E') {
            s
        } else {
            format!("{s}.0")
        }
    }
}

/// Which side's rows a reconciliation enumerates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Enumerate {
    /// `FULL OUTER JOIN`: both sides (exact key coverage).
    Both,
    /// `stand_in LEFT JOIN canonical`: every stand-in key must be in the canonical side.
    StandIn,
    /// `canonical LEFT JOIN stand_in`: every canonical key must be in the stand-in side.
    Canonical,
}

/// The generalized reconciliation query between two side CTEs (`s` = stand-in, `c` =
/// canonical): zero rows means the sides agree.
pub(crate) fn reconciliation_sql(
    stand_in: &SideSpec,
    canonical: &SideSpec,
    key_names: &[String],
    tolerances: &[Option<f64>],
    comparison: Comparison,
    enumerate: Enumerate,
) -> String {
    let join_on = (0..key_names.len())
        .map(|i| format!("s._kumosql_k{i} IS NOT DISTINCT FROM c._kumosql_k{i}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mismatches = tolerances
        .iter()
        .enumerate()
        .map(|(j, tol)| {
            mismatch_sql(
                &format!("s._kumosql_v{j}"),
                &format!("c._kumosql_v{j}"),
                *tol,
                comparison,
            )
        })
        .collect::<Vec<_>>()
        .join("\n    OR ");
    let mut ambiguity_cases = Vec::new();
    let mut ambiguity_where = Vec::new();
    if stand_in.has_ambiguity() {
        ambiguity_cases.push("    WHEN s._kumosql_ambiguous THEN 'ambiguous_stand_in_value'\n");
        ambiguity_where.push("\n  OR s._kumosql_ambiguous");
    }
    if canonical.has_ambiguity() {
        ambiguity_cases.push("    WHEN c._kumosql_ambiguous THEN 'ambiguous_canonical_value'\n");
        ambiguity_where.push("\n  OR c._kumosql_ambiguous");
    }
    let ambiguity_cases = ambiguity_cases.concat();
    let ambiguity_where = ambiguity_where.concat();
    let mismatch_where = if mismatches.is_empty() {
        String::new()
    } else {
        format!("\n  OR (\n    {mismatches}\n  )")
    };
    let ctes = format!("WITH {},\n{}", stand_in.render(), canonical.render());
    let (key_proj, missing_cases, from, join, presence) = match enumerate {
        Enumerate::Both => (
            key_names
                .iter()
                .enumerate()
                .map(|(i, k)| format!("COALESCE(s._kumosql_k{i}, c._kumosql_k{i}) AS {k}"))
                .collect::<Vec<_>>(),
            "    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'\n    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'\n",
            "_kumosql_stand_in AS s",
            "FULL OUTER JOIN _kumosql_canonical AS c",
            "s._kumosql_present IS NULL\n  OR c._kumosql_present IS NULL",
        ),
        Enumerate::StandIn => (
            key_names
                .iter()
                .enumerate()
                .map(|(i, k)| format!("s._kumosql_k{i} AS {k}"))
                .collect::<Vec<_>>(),
            "    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'\n",
            "_kumosql_stand_in AS s",
            "LEFT JOIN _kumosql_canonical AS c",
            "c._kumosql_present IS NULL",
        ),
        Enumerate::Canonical => (
            key_names
                .iter()
                .enumerate()
                .map(|(i, k)| format!("c._kumosql_k{i} AS {k}"))
                .collect::<Vec<_>>(),
            "    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'\n",
            "_kumosql_canonical AS c",
            "LEFT JOIN _kumosql_stand_in AS s",
            "s._kumosql_present IS NULL",
        ),
    };
    format!(
        "{ctes}\nSELECT\n  {},\n  CASE\n{missing_cases}{ambiguity_cases}    ELSE 'column_mismatch'\n  END AS violation_reason\nFROM {from}\n{join}\n  ON {join_on}\nWHERE {presence}{ambiguity_where}{mismatch_where}",
        key_proj.join(",\n  ")
    )
}

/// The reconciliation query of a function stand-in: every canonical (crosswalk) row whose
/// output disagrees with the function applied to its inputs.
pub(crate) fn function_reconciliation_sql(
    canonical: &SideSpec,
    function_sql: &str,
    arguments: &[String],
    key_names: &[String],
    tolerance: Option<f64>,
    comparison: Comparison,
) -> String {
    let key_proj = key_names
        .iter()
        .enumerate()
        .map(|(i, k)| format!("c._kumosql_k{i} AS {k}"))
        .collect::<Vec<_>>()
        .join(",\n  ");
    let call = format!("{function_sql}({})", arguments.join(", "));
    let mut side = canonical.clone();
    // the function's value rides along as an extra value of the canonical side
    side.values.push(SideValue::Plain {
        sql: call,
        aggregate: None,
    });
    let output = canonical.values.len() - 1;
    let result = side.values.len() - 1;
    let mismatch = mismatch_sql(
        &format!("c._kumosql_v{result}"),
        &format!("c._kumosql_v{output}"),
        tolerance,
        comparison,
    );
    format!(
        "WITH {}\nSELECT\n  {key_proj},\n  'function_mismatch' AS violation_reason\nFROM _kumosql_canonical AS c\nWHERE {mismatch}",
        side.render()
    )
}
