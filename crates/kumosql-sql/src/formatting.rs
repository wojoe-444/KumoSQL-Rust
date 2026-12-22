//! SQL formatting and structural complexity scoring.
//!
//! Mirrors `kumosql.formatting`. [`format_sql`] lays BigQuery SQL out again from its tokens:
//! keywords, built-in function names, literals and types take the chosen case, clauses start new
//! lines, subqueries and blocks are indented, and every comment is kept in order. Formatting only
//! ever changes whitespace and case: the result is lexed again and compared token for token (and
//! parsed again and compared tree for tree) before it is returned, and anything that would change
//! is left as written. In Dataform SQLX only the SQL sections are formatted. Blocks and
//! interpolations stay byte for byte as written, without evaluating JavaScript.
//!
//! [`complexity`] scores a query's structure from its syntax tree with the same weights and bands
//! as the reference.

use kumosql_core::num::round_half_away;
use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::ast::*;
use crate::error::{Result, SqlError};
use crate::parser::{parse_script, parse_statements, TokenRole};
use crate::sqlx::{
    looks_like_sqlx, mask_sqlx, restore_sqlx, split_sqlx_sections, with_preserved_whitespace,
    MaskedSqlx,
};
use crate::token::{tokenize_with_trivia, CommentKind, Punct, Token, TokenKind};

// ------------------------------------------------------------------------ preferences

/// Indentation with spaces or tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum IndentUnit {
    #[default]
    Space,
    Tab,
}

/// The case keywords, function names, literals and types take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KeywordCase {
    #[default]
    Upper,
    Lower,
    /// The case of the first one written.
    Consistent,
    /// `Select`
    Capitalise,
}

/// Where a list's commas go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CommaPosition {
    #[default]
    Trailing,
    Leading,
}

/// Formatting preferences (the reference's sqlfluff settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatPreferences {
    /// Rule codes or group names to apply (`LT01`, `layout`, `capitalisation.keywords`).
    pub rules: Vec<String>,
    /// Rule codes or names to skip even when selected.
    pub exclude_rules: Vec<String>,
    pub max_line_length: usize,
    pub indent_unit: IndentUnit,
    pub tab_space_size: usize,
    pub keyword_case: KeywordCase,
    /// Case of built-in function names (`CP03`); `None` uses `keyword_case`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_case: Option<KeywordCase>,
    /// Case of `TRUE`, `FALSE` and `NULL` (`CP04`); `None` uses `keyword_case`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub literal_case: Option<KeywordCase>,
    /// Case of data type names (`CP05`); `None` uses `keyword_case`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_case: Option<KeywordCase>,
    pub comma_position: CommaPosition,
}

impl Default for FormatPreferences {
    fn default() -> Self {
        FormatPreferences {
            rules: vec!["layout".to_string(), "capitalisation".to_string()],
            exclude_rules: Vec::new(),
            max_line_length: 80,
            indent_unit: IndentUnit::Space,
            tab_space_size: 2,
            keyword_case: KeywordCase::Upper,
            function_case: None,
            literal_case: None,
            type_case: None,
            comma_position: CommaPosition::Trailing,
        }
    }
}

const MAX_RULES: usize = 100;

fn rule_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.]{1,40}$").expect("valid regex"))
}

fn validation(message: impl Into<String>) -> SqlError {
    SqlError::Validation(message.into())
}

fn rule_list(name: &str, value: &serde_json::Value) -> Result<Vec<String>> {
    let items = value
        .as_array()
        .filter(|a| a.len() <= MAX_RULES)
        .ok_or_else(|| validation(format!("{name} must be a list of rule codes or groups")))?;
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .map(str::trim)
            .filter(|t| rule_name_re().is_match(t));
        match text {
            Some(t) => {
                if !out.iter().any(|o| o == t) {
                    out.push(t.to_string());
                }
            }
            None => {
                return Err(validation(format!(
                    "{name} contains an invalid rule: {item}"
                )))
            }
        }
    }
    Ok(out)
}

impl FormatPreferences {
    /// The preferences as JSON (the shape [`parse_preferences`] reads).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    /// Preferences from YAML (validated like [`parse_preferences`]).
    pub fn from_yaml(text: &str) -> Result<Self> {
        let value: serde_json::Value = serde_yaml::from_str(text)
            .map_err(|e| validation(format!("format preferences are not valid YAML: {e}")))?;
        parse_preferences(&value)
    }
}

/// Validate JSON-shaped preferences; missing keys keep their defaults.
pub fn parse_preferences(data: &serde_json::Value) -> Result<FormatPreferences> {
    let mut prefs = FormatPreferences::default();
    if data.is_null() {
        return Ok(prefs);
    }
    let map = data
        .as_object()
        .ok_or_else(|| validation("format preferences must be an object"))?;
    let known = [
        "rules",
        "exclude_rules",
        "max_line_length",
        "indent_unit",
        "tab_space_size",
        "keyword_case",
        "function_case",
        "literal_case",
        "type_case",
        "comma_position",
    ];
    let mut unknown: Vec<&String> = map
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .collect();
    unknown.sort();
    if let Some(first) = unknown.first() {
        return Err(validation(format!("unknown format preference: {first}")));
    }
    if let Some(v) = map.get("rules") {
        prefs.rules = rule_list("rules", v)?;
    }
    if let Some(v) = map.get("exclude_rules") {
        prefs.exclude_rules = rule_list("exclude_rules", v)?;
    }
    if prefs.rules.is_empty() {
        return Err(validation(
            "select at least one formatting rule to format with",
        ));
    }
    for (key, low, high) in [("max_line_length", 20u64, 500u64), ("tab_space_size", 1, 8)] {
        if let Some(v) = map.get(key) {
            let n = v
                .as_u64()
                .filter(|n| (low..=high).contains(n) && !v.is_boolean())
                .ok_or_else(|| {
                    validation(format!(
                        "{key} must be a whole number between {low} and {high}"
                    ))
                })?;
            if key == "max_line_length" {
                prefs.max_line_length = n as usize;
            } else {
                prefs.tab_space_size = n as usize;
            }
        }
    }
    let choice = |key: &str, choices: &[&str]| -> Result<Option<String>> {
        match map.get(key) {
            None => Ok(None),
            Some(v) => match v.as_str().filter(|s| choices.contains(s)) {
                Some(s) => Ok(Some(s.to_string())),
                None => Err(validation(format!(
                    "{key} must be one of: {}",
                    choices.join(", ")
                ))),
            },
        }
    };
    if let Some(v) = choice("indent_unit", &["space", "tab"])? {
        prefs.indent_unit = if v == "tab" {
            IndentUnit::Tab
        } else {
            IndentUnit::Space
        };
    }
    if let Some(v) = choice(
        "keyword_case",
        &["upper", "lower", "consistent", "capitalise"],
    )? {
        prefs.keyword_case = match v.as_str() {
            "lower" => KeywordCase::Lower,
            "consistent" => KeywordCase::Consistent,
            "capitalise" => KeywordCase::Capitalise,
            _ => KeywordCase::Upper,
        };
    }
    for (key, slot) in [
        ("function_case", &mut prefs.function_case),
        ("literal_case", &mut prefs.literal_case),
        ("type_case", &mut prefs.type_case),
    ] {
        if let Some(v) = choice(key, &["upper", "lower", "consistent", "capitalise"])? {
            *slot = Some(match v.as_str() {
                "lower" => KeywordCase::Lower,
                "consistent" => KeywordCase::Consistent,
                "capitalise" => KeywordCase::Capitalise,
                _ => KeywordCase::Upper,
            });
        }
    }
    if let Some(v) = choice("comma_position", &["trailing", "leading"])? {
        prefs.comma_position = if v == "leading" {
            CommaPosition::Leading
        } else {
            CommaPosition::Trailing
        };
    }
    Ok(prefs)
}

/// One formatting rule this formatter applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatRule {
    pub code: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub groups: Vec<&'static str>,
    pub fixable: bool,
}

const RULES: &[(&str, &str, &str, &[&str])] = &[
    (
        "LT01",
        "layout.spacing",
        "Inappropriate spacing.",
        &["core", "layout"],
    ),
    (
        "LT02",
        "layout.indent",
        "Incorrect indentation.",
        &["core", "layout"],
    ),
    (
        "LT03",
        "layout.operators",
        "Operators should follow a standard for being before/after newlines.",
        &["layout"],
    ),
    (
        "LT04",
        "layout.commas",
        "Leading/trailing comma enforcement.",
        &["layout"],
    ),
    (
        "LT05",
        "layout.long_lines",
        "Line is too long.",
        &["core", "layout"],
    ),
    (
        "LT06",
        "layout.functions",
        "Function name not immediately followed by parenthesis.",
        &["core", "layout"],
    ),
    (
        "LT07",
        "layout.cte_bracket",
        "'WITH' clause closing bracket should be on a new line.",
        &["core", "layout"],
    ),
    (
        "LT08",
        "layout.cte_newline",
        "Blank line expected but not found after CTE closing bracket.",
        &["core", "layout"],
    ),
    (
        "LT09",
        "layout.select_targets",
        "Select targets should be on a new line unless there is only one select target.",
        &["layout"],
    ),
    (
        "LT10",
        "layout.select_modifiers",
        "'SELECT' modifiers (e.g. 'DISTINCT') must be on the same line as 'SELECT'.",
        &["core", "layout"],
    ),
    (
        "LT11",
        "layout.set_operators",
        "Set operators should be surrounded by newlines.",
        &["core", "layout"],
    ),
    (
        "LT12",
        "layout.end_of_file",
        "Files must end with a single trailing newline.",
        &["core", "layout"],
    ),
    (
        "LT13",
        "layout.start_of_file",
        "Files must not begin with newlines or whitespace.",
        &["layout"],
    ),
    (
        "LT14",
        "layout.keyword_newline",
        "Keyword clauses should follow a standard for being before/after newlines.",
        &["layout"],
    ),
    (
        "LT15",
        "layout.newlines",
        "Too many consecutive blank lines.",
        &["layout"],
    ),
    (
        "CP01",
        "capitalisation.keywords",
        "Inconsistent capitalisation of keywords.",
        &["core", "capitalisation"],
    ),
    (
        "CP02",
        "capitalisation.identifiers",
        "Inconsistent capitalisation of unquoted identifiers.",
        &["core", "capitalisation"],
    ),
    (
        "CP03",
        "capitalisation.functions",
        "Inconsistent capitalisation of function names.",
        &["core", "capitalisation"],
    ),
    (
        "CP04",
        "capitalisation.literals",
        "Inconsistent capitalisation of boolean/null literal.",
        &["core", "capitalisation"],
    ),
    (
        "CP05",
        "capitalisation.types",
        "Inconsistent capitalisation of datatypes.",
        &["core", "capitalisation"],
    ),
];

/// Every rule this formatter applies, with its code, name and groups.
pub fn format_rules() -> Vec<FormatRule> {
    RULES
        .iter()
        .map(|(code, name, description, groups)| FormatRule {
            code,
            name,
            description,
            category: name.split('.').next().unwrap_or(name),
            groups: groups.to_vec(),
            fixable: true,
        })
        .collect()
}

/// Which parts of formatting are on, from the selected and excluded rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Flags {
    relayout: bool,
    /// LT03: a binary operator leads its line, even next to a line comment.
    operators: bool,
    /// LT10: `DISTINCT` / `ALL` stay on the `SELECT` line, even next to a comment.
    select_modifiers: bool,
    commas: bool,
    long_lines: bool,
    keywords: bool,
    identifiers: bool,
    functions: bool,
    literals: bool,
    types: bool,
}

/// `CP02` re-cases unquoted names, which can change meaning in BigQuery (table names are case
/// sensitive, an alias names the output column): it runs only when named on its own.
const MEANING_CHANGING: &[(&str, &str)] = &[("CP02", "capitalisation.identifiers")];

fn flags(prefs: &FormatPreferences) -> Flags {
    let selected: Vec<String> = prefs.rules.iter().map(|r| r.to_ascii_lowercase()).collect();
    let excluded: Vec<String> = prefs
        .exclude_rules
        .iter()
        .map(|r| r.to_ascii_lowercase())
        .collect();
    let on = |code: &str| -> bool {
        let Some((_, name, _, groups)) = RULES.iter().find(|r| r.0 == code) else {
            return false;
        };
        let (lc, ln) = (code.to_ascii_lowercase(), name.to_ascii_lowercase());
        if excluded.iter().any(|e| *e == lc || *e == ln) {
            return false;
        }
        let named = selected.iter().any(|s| *s == lc || *s == ln);
        if MEANING_CHANGING.iter().any(|(c, _)| *c == code) {
            return named;
        }
        named
            || selected
                .iter()
                .any(|s| s == "all" || groups.iter().any(|g| g == s))
            || selected.iter().any(|s| ln.starts_with(&format!("{s}.")))
    };
    Flags {
        relayout: [
            "LT01", "LT02", "LT03", "LT06", "LT07", "LT08", "LT09", "LT10", "LT11", "LT12", "LT13",
            "LT14", "LT15",
        ]
        .iter()
        .any(|c| on(c)),
        operators: on("LT03"),
        select_modifiers: on("LT10"),
        commas: on("LT04"),
        long_lines: on("LT05"),
        keywords: on("CP01"),
        identifiers: on("CP02"),
        functions: on("CP03"),
        literals: on("CP04"),
        types: on("CP05"),
    }
}

// ------------------------------------------------------------------------ outcomes

/// A note about one formatting run (`line` is -1 for the whole text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatDiagnostic {
    pub line: i64,
    pub code: String,
    pub message: String,
}

/// What [`format_with_diagnostics`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatOutcome {
    pub sql: String,
    pub changed: bool,
    /// Statements left as written because they could not be parsed.
    pub kept_statements: usize,
    pub diagnostics: Vec<FormatDiagnostic>,
}

/// Format BigQuery SQL or Dataform SQLX with the given preferences.
pub fn format_sql(sql: &str, prefs: &FormatPreferences) -> Result<String> {
    Ok(format_statements(sql, prefs)?.0)
}

/// Format `sql` and return it with the number of statements left as written (ones that do not parse).
pub fn format_statements(sql: &str, prefs: &FormatPreferences) -> Result<(String, usize)> {
    if !looks_like_sqlx(sql) {
        return format_plain(sql, prefs);
    }
    let (formatted, kept) = format_sqlx_pass(sql, prefs)?;
    // A fixed point of the masked SQL alone isn't enough. Section boundaries, masking
    // and the whitespace around restored clauses must also survive the next call.
    if formatted != sql && format_sqlx_pass(&formatted, prefs)?.0 != formatted {
        return Err(SqlError::Format(
            "SQLX formatting did not stabilize; input left unchanged".into(),
        ));
    }
    Ok((formatted, kept))
}

// An expression can supply the entire query. There is no static SQL to lay out or score
// in that case, and parsing the placeholder as a standalone statement would fail.
fn generated_only(masked: &MaskedSqlx) -> bool {
    !masked.restorations.is_empty()
        && crate::tokenize(&masked.masked).is_ok_and(|tokens| {
            tokens.iter().all(|t| {
                t.is_punct(Punct::Semicolon)
                    || masked.restorations.iter().any(|r| r.token == t.text)
            })
        })
}

fn format_sqlx_pass(sql: &str, prefs: &FormatPreferences) -> Result<(String, usize)> {
    let mut out = String::with_capacity(sql.len());
    let mut kept = 0;
    for section in split_sqlx_sections(sql)? {
        let text = &section.text;
        if section.is_block() || text.trim().is_empty() {
            out.push_str(text);
            continue;
        }
        let masked = mask_sqlx(text)?;
        if generated_only(&masked) {
            out.push_str(text);
            continue;
        }
        let (formatted, skipped) = format_plain(&masked.masked, prefs)?;
        kept += skipped;
        let restored = restore_sqlx(&masked, &formatted)?;
        out.push_str(&with_preserved_whitespace(text, &restored));
    }
    Ok((out, kept))
}

fn format_plain(sql: &str, prefs: &FormatPreferences) -> Result<(String, usize)> {
    if sql.trim().is_empty() {
        return Ok((sql.to_string(), 0));
    }
    let flags = flags(prefs);
    let (mut formatted, kept, allowed) = format_once(sql, prefs, flags)?;
    // one pass should be a fixed point; repeat a few times in case it is not
    for _ in 0..5 {
        match format_once(&formatted, prefs, flags) {
            Ok((again, _, again_allowed)) if again != formatted => {
                if !layout_equivalent(&formatted, &again, &again_allowed) {
                    break;
                }
                formatted = again;
            }
            _ => break,
        }
    }
    if !layout_equivalent(sql, &formatted, &allowed) {
        return Err(SqlError::Format(
            "formatting would change how the SQL parses; input left unchanged".to_string(),
        ));
    }
    Ok((formatted, kept))
}

/// Format like the reference's `format_sql` rule: never fails, explains what it left alone.
pub fn format_with_diagnostics(sql: &str, prefs: &FormatPreferences) -> FormatOutcome {
    let unchanged = |code: &str, message: String| FormatOutcome {
        sql: sql.to_string(),
        changed: false,
        kept_statements: 0,
        diagnostics: vec![FormatDiagnostic {
            line: 0,
            code: code.to_string(),
            message,
        }],
    };
    if sql.trim().is_empty() {
        return FormatOutcome {
            sql: String::new(),
            changed: false,
            kept_statements: 0,
            diagnostics: Vec::new(),
        };
    }
    match format_statements(sql, prefs) {
        Ok((formatted, kept)) => {
            let mut diagnostics = Vec::new();
            if kept > 0 {
                diagnostics.push(FormatDiagnostic {
                    line: -1,
                    code: "statements_not_formatted".to_string(),
                    message: format!("cannot parse {kept} statement(s); they are left as written"),
                });
            }
            FormatOutcome {
                changed: formatted != sql,
                sql: formatted,
                kept_statements: kept,
                diagnostics,
            }
        }
        Err(SqlError::Format(message)) if message.contains("change how") => {
            unchanged("format_changed_meaning", message)
        }
        Err(SqlError::Sqlx(message)) => unchanged("sqlx_parse_error", message),
        Err(SqlError::SqlxRestoration(message)) => unchanged("sqlx_restore_error", message),
        Err(error) => unchanged("parse_error", error.message()),
    }
}

// ------------------------------------------------------------------------ casing

/// Whether an unqualified name is a known built-in. Callers must still check for
/// script-local definitions that shadow the built-in.
pub fn is_builtin_function(name: &str) -> bool {
    builtin_functions().contains(name.to_ascii_uppercase().as_str())
}

fn builtin_functions() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        "ABS ACOS ACOSH AEAD APPENDS APPROX_COUNT_DISTINCT APPROX_QUANTILES APPROX_TOP_COUNT APPROX_TOP_SUM ARRAY
        ARRAY_AGG ARRAY_CONCAT ARRAY_CONCAT_AGG ARRAY_FILTER ARRAY_FIRST ARRAY_INCLUDES ARRAY_INCLUDES_ALL
        ARRAY_INCLUDES_ANY ARRAY_IS_DISTINCT ARRAY_LAST ARRAY_LENGTH ARRAY_MAX ARRAY_MIN ARRAY_REVERSE ARRAY_SLICE
        ARRAY_TO_STRING ARRAY_TRANSFORM ASCII ASIN ASINH ATAN ATAN2 ATANH AVG BIT_AND BIT_COUNT BIT_OR BIT_XOR
        BOOL BYTE_LENGTH CASE CAST CBRT CEIL CEILING CHANGES CHAR_LENGTH CHARACTER_LENGTH CHR COALESCE CODE_POINTS_TO_BYTES
        CODE_POINTS_TO_STRING COLLATE CONCAT CONTAINS_SUBSTR CORR COS COSH COSINE_DISTANCE COT COTH COUNT COUNTIF
        COVAR_POP COVAR_SAMP CSC CSCH CUME_DIST CURRENT_DATE CURRENT_DATETIME CURRENT_TIME CURRENT_TIMESTAMP
        CURRENT_USER DATE DATE_ADD DATE_BUCKET DATE_DIFF DATE_FROM_UNIX_DATE DATE_SUB DATE_TRUNC DATETIME
        DATETIME_ADD DATETIME_BUCKET DATETIME_DIFF DATETIME_SUB DATETIME_TRUNC DENSE_RANK DIV DLP_DETERMINISTIC_ENCRYPT
        EDIT_DISTANCE ENDS_WITH ERROR EUCLIDEAN_DISTANCE EXP EXTRACT EXTERNAL_QUERY FARM_FINGERPRINT FIRST_VALUE FLOAT64
        FLOOR FORMAT FORMAT_DATE FORMAT_DATETIME FORMAT_TIME FORMAT_TIMESTAMP FROM_BASE32 FROM_BASE64 FROM_HEX
        GAP_FILL GENERATE_ARRAY GENERATE_DATE_ARRAY GENERATE_RANGE_ARRAY GENERATE_TIMESTAMP_ARRAY GENERATE_UUID
        GREATEST GROUPING HLL_COUNT IEEE_DIVIDE IF IFNULL INITCAP INSTR INT64 INTERVAL IS_INF IS_NAN JSON_ARRAY
        JSON_ARRAY_APPEND JSON_ARRAY_INSERT JSON_EXTRACT JSON_EXTRACT_ARRAY JSON_EXTRACT_SCALAR
        JSON_EXTRACT_STRING_ARRAY JSON_KEYS JSON_OBJECT JSON_QUERY JSON_QUERY_ARRAY JSON_REMOVE JSON_SET
        JSON_STRIP_NULLS JSON_TYPE JSON_VALUE JSON_VALUE_ARRAY JUSTIFY_DAYS JUSTIFY_HOURS JUSTIFY_INTERVAL KEYS
        LAG LAST_DAY LAST_VALUE LAX_BOOL LAX_FLOAT64 LAX_INT64 LAX_STRING LEAD LEAST LEFT LENGTH LN LOG LOG10
        LOGICAL_AND LOGICAL_OR LOWER LPAD LTRIM MAKE_INTERVAL MAX MAX_BY MD5 MIN MIN_BY MOD NET NORMALIZE
        NORMALIZE_AND_CASEFOLD NTH_VALUE NTILE NULLIF NULLIFZERO OCTET_LENGTH PARSE_BIGNUMERIC PARSE_DATE
        PARSE_DATETIME PARSE_JSON PARSE_NUMERIC PARSE_TIME PARSE_TIMESTAMP PERCENT_RANK PERCENTILE_CONT
        PERCENTILE_DISC POW POWER RAND RANGE RANGE_BUCKET RANGE_CONTAINS RANGE_END RANGE_INTERSECT RANGE_OVERLAPS
        RANGE_SESSIONIZE RANGE_START RANK REGEXP_CONTAINS REGEXP_EXTRACT REGEXP_EXTRACT_ALL REGEXP_INSTR
        REGEXP_REPLACE REGEXP_SUBSTR REPEAT REPLACE REVERSE RIGHT ROUND ROW_NUMBER RPAD RTRIM S2_CELLIDFROMPOINT
        S2_COVERINGCELLIDS SAFE_ADD SAFE_CAST SAFE_CONVERT_BYTES_TO_STRING SAFE_DIVIDE SAFE_MULTIPLY SAFE_NEGATE
        SAFE_SUBTRACT SEARCH SEC SECH SESSION_USER SHA1 SHA256 SHA512 SIGN SIN SINH SOUNDEX SPLIT SQRT ST_ANGLE
        ST_AREA ST_ASBINARY ST_ASGEOJSON ST_ASTEXT ST_AZIMUTH ST_BOUNDARY ST_BUFFER ST_CENTROID ST_CLUSTERDBSCAN
        ST_CONTAINS ST_CONVEXHULL ST_COVEREDBY ST_COVERS ST_DIFFERENCE ST_DIMENSION ST_DISJOINT ST_DISTANCE
        ST_DUMP ST_DWITHIN ST_ENDPOINT ST_EQUALS ST_GEOGFROM ST_GEOGFROMGEOJSON ST_GEOGFROMTEXT ST_GEOGFROMWKB
        ST_GEOGPOINT ST_GEOGPOINTFROMGEOHASH ST_GEOHASH ST_INTERSECTION ST_INTERSECTS ST_ISCLOSED ST_ISEMPTY
        ST_LENGTH ST_MAKELINE ST_MAKEPOLYGON ST_MAXDISTANCE ST_NPOINTS ST_PERIMETER ST_POINTN ST_SIMPLIFY
        ST_SNAPTOGRID ST_STARTPOINT ST_TOUCHES ST_UNION ST_UNION_AGG ST_WITHIN ST_X ST_Y STARTS_WITH STDDEV
        STDDEV_POP STDDEV_SAMP STRING STRING_AGG STRPOS STRUCT SUBSTR SUBSTRING SUM TAN TANH TIME TIME_ADD
        TIME_DIFF TIME_SUB TIME_TRUNC TIMESTAMP TIMESTAMP_ADD TIMESTAMP_BUCKET TIMESTAMP_DIFF TIMESTAMP_MICROS
        TIMESTAMP_MILLIS TIMESTAMP_SECONDS TIMESTAMP_SUB TIMESTAMP_TRUNC TO_BASE32 TO_BASE64 TO_CODE_POINTS
        TO_HEX TO_JSON TO_JSON_STRING TRANSLATE TRIM TRUNC UNICODE UNIX_DATE UNIX_MICROS UNIX_MILLIS UNIX_SECONDS
        UPPER VAR_POP VAR_SAMP VARIANCE VECTOR_SEARCH WEEK ZEROIFNULL"
            .split_whitespace()
            .collect()
    })
}

fn apply_case(text: &str, case: KeywordCase) -> String {
    match case {
        KeywordCase::Upper | KeywordCase::Consistent => text.to_ascii_uppercase(),
        KeywordCase::Lower => text.to_ascii_lowercase(),
        KeywordCase::Capitalise => {
            let lower = text.to_ascii_lowercase();
            let mut chars = lower.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => lower,
            }
        }
    }
}

/// The case `text` is written in, for the `consistent` policy.
fn case_of(text: &str) -> KeywordCase {
    let letters: String = text.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    if letters.chars().all(|c| c.is_ascii_uppercase()) {
        KeywordCase::Upper
    } else if letters.chars().all(|c| c.is_ascii_lowercase()) {
        KeywordCase::Lower
    } else if letters
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
        && letters.chars().skip(1).all(|c| c.is_ascii_lowercase())
    {
        KeywordCase::Capitalise
    } else {
        KeywordCase::Upper
    }
}

/// Upper-cased names of the functions the tokens create (every name part after `FUNCTION`).
fn created_functions(tokens: &[Token]) -> HashSet<String> {
    let mut created = HashSet::new();
    for (i, t) in tokens.iter().enumerate() {
        if !t.is_keyword("FUNCTION") {
            continue;
        }
        let mut j = i + 1;
        if tokens.get(j).is_some_and(|t| t.is_keyword("IF")) {
            j += 3;
        }
        while let Some(t) = tokens.get(j) {
            if t.is_punct(Punct::LParen)
                || t.is_punct(Punct::RParen)
                || t.is_punct(Punct::Semicolon)
            {
                break;
            }
            if !t.is_punct(Punct::Dot) {
                created.insert(match &t.kind {
                    TokenKind::QuotedIdentifier(v) => v.to_ascii_uppercase(),
                    _ => t.text.to_ascii_uppercase(),
                });
            }
            j += 1;
        }
    }
    created
}

/// Which significant tokens may change case, and to what. `None` keeps the text. `created` holds
/// the upper-cased names of functions the whole text creates: their calls keep their case.
fn recased(
    tokens: &[Token],
    roles: &[TokenRole],
    prefs: &FormatPreferences,
    flags: Flags,
    created: &HashSet<String>,
) -> Vec<Option<String>> {
    let dotted = |i: usize| {
        (i > 0 && tokens[i - 1].is_punct(Punct::Dot))
            || tokens.get(i + 1).is_some_and(|t| t.is_punct(Punct::Dot))
    };
    #[derive(Clone, Copy, PartialEq)]
    enum Category {
        Keyword,
        Function,
        Literal,
        Type,
        Identifier,
    }
    let category = |i: usize| -> Option<Category> {
        let t = &tokens[i];
        if !t.is_word() {
            return None;
        }
        match roles.get(i).copied().unwrap_or(TokenRole::Other) {
            TokenRole::Keyword if flags.keywords && !dotted(i) => Some(Category::Keyword),
            TokenRole::Function if flags.functions => {
                let upper = t.text.to_ascii_uppercase();
                let builtin = builtin_functions().contains(upper.as_str())
                    && !created.contains(&upper)
                    && !dotted(i);
                builtin.then_some(Category::Function)
            }
            TokenRole::Literal if flags.literals => Some(Category::Literal),
            TokenRole::Type if flags.types && !dotted(i) => Some(Category::Type),
            TokenRole::Identifier if flags.identifiers => Some(Category::Identifier),
            _ => None,
        }
    };
    let mut first_case: IndexMap<u8, KeywordCase> = IndexMap::new();
    let key = |c: Category| c as u8;
    let mut out = vec![None; tokens.len()];
    for (i, t) in tokens.iter().enumerate() {
        let Some(cat) = category(i) else {
            continue;
        };
        let policy = match cat {
            Category::Identifier => KeywordCase::Consistent,
            Category::Function => prefs.function_case.unwrap_or(prefs.keyword_case),
            Category::Literal => prefs.literal_case.unwrap_or(prefs.keyword_case),
            Category::Type => prefs.type_case.unwrap_or(prefs.keyword_case),
            Category::Keyword => prefs.keyword_case,
        };
        let case = match policy {
            KeywordCase::Consistent => *first_case
                .entry(key(cat))
                .or_insert_with(|| case_of(&t.text)),
            other => other,
        };
        out[i] = Some(apply_case(&t.text, case));
    }
    out
}

// ------------------------------------------------------------------------ verification

fn normalize_comment(text: &str) -> String {
    text.trim()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `after` differs from `before` only in whitespace and in the case of the words `allowed`
/// marks (by position among `before`'s significant tokens), with the same comments in the same
/// order and, when both parse, the same statements.
fn layout_equivalent(before: &str, after: &str, allowed: &[bool]) -> bool {
    let (Ok(left), Ok(right)) = (tokenize_with_trivia(before), tokenize_with_trivia(after)) else {
        return false;
    };
    let comments = |tokens: &[Token]| -> Vec<String> {
        tokens
            .iter()
            .filter(|t| t.is_comment())
            .map(|t| normalize_comment(&t.text))
            .collect()
    };
    if comments(&left) != comments(&right) {
        return false;
    }
    let sig = |tokens: Vec<Token>| -> Vec<Token> {
        tokens.into_iter().filter(|t| !t.is_trivia()).collect()
    };
    let (left, right) = (sig(left), sig(right));
    if left.len() != right.len() {
        return false;
    }
    for (index, (a, b)) in left.iter().zip(&right).enumerate() {
        if a.text == b.text {
            continue;
        }
        let recased = allowed.get(index).copied().unwrap_or(false)
            && a.is_word()
            && b.is_word()
            && a.text.eq_ignore_ascii_case(&b.text);
        if !recased {
            return false;
        }
    }
    // two string literals must stay apart (`'a' 'b'` is one concatenated literal)
    let touching = |tokens: &[Token]| -> Vec<bool> {
        tokens
            .windows(2)
            .map(|w| w[0].span.end == w[1].span.start)
            .collect()
    };
    let (tl, tr) = (touching(&left), touching(&right));
    for (i, w) in left.windows(2).enumerate() {
        let strings = matches!(
            w[0].kind,
            TokenKind::String { .. } | TokenKind::Bytes { .. }
        ) && matches!(
            w[1].kind,
            TokenKind::String { .. } | TokenKind::Bytes { .. }
        );
        if strings && tl[i] != tr[i] {
            return false;
        }
    }
    // the same statements once parsed (function names and identifiers compared without case)
    match (parse_statements(before), parse_statements(after)) {
        (Ok(a), Ok(b)) => {
            a.len() == b.len()
                && a.iter().zip(&b).all(|(x, y)| {
                    crate::printer::to_sql_compact(x).to_uppercase()
                        == crate::printer::to_sql_compact(y).to_uppercase()
                })
        }
        (Err(_), _) => true,
        (Ok(_), Err(_)) => false,
    }
}

// ------------------------------------------------------------------------ layout

#[derive(Debug, Clone)]
struct Comment {
    text: String,
    /// A line break comes before it (since the previous token or comment).
    own_line: bool,
    /// A line break comes after it.
    newline_after: bool,
}

/// Comments between significant tokens: `gaps[k]` comes before token `k`, `gaps[n]` after the last.
fn comment_gaps(all: &[Token]) -> (Vec<Token>, Vec<Vec<Comment>>) {
    let mut significant = Vec::new();
    let mut gaps: Vec<Vec<Comment>> = vec![Vec::new()];
    let mut newline_pending = false;
    for (i, t) in all.iter().enumerate() {
        match &t.kind {
            TokenKind::Whitespace => {
                if t.text.contains('\n') {
                    newline_pending = true;
                    if let Some(last) = gaps.last_mut().and_then(|g| g.last_mut()) {
                        last.newline_after = true;
                    }
                }
            }
            TokenKind::Comment(kind) => {
                let own_line = newline_pending
                    || (significant.is_empty() && gaps.last().is_some_and(Vec::is_empty) && i == 0);
                let text = if *kind == CommentKind::Block {
                    t.text.clone()
                } else {
                    t.text.trim_end().to_string()
                };
                gaps.last_mut().expect("gap").push(Comment {
                    text,
                    own_line,
                    newline_after: *kind != CommentKind::Block,
                });
                newline_pending = *kind != CommentKind::Block;
            }
            _ => {
                significant.push(t.clone());
                gaps.push(Vec::new());
                newline_pending = false;
            }
        }
    }
    (significant, gaps)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Statement,
    Query,
    Paren,
    Bracket,
    Angle,
}

#[derive(Debug, Clone)]
struct Frame {
    kind: FrameKind,
    /// Indent of the frame's clause lines.
    indent: usize,
    /// Indent of the line a closing parenthesis goes on.
    close_indent: usize,
    /// Inside a multi-line select list.
    select_multi: bool,
    in_select: bool,
    in_with: bool,
    in_pipe: bool,
    case_depth: usize,
    between: usize,
}

impl Frame {
    fn new(kind: FrameKind, indent: usize, close_indent: usize) -> Self {
        Frame {
            kind,
            indent,
            close_indent,
            select_multi: false,
            in_select: false,
            in_with: false,
            in_pipe: false,
            case_depth: 0,
            between: 0,
        }
    }

    fn is_query(&self) -> bool {
        matches!(self.kind, FrameKind::Statement | FrameKind::Query)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Begin,
    If,
    Case,
    Loop,
    While,
    For,
    Repeat,
}

#[derive(Debug, Clone, Copy)]
struct Block {
    kind: BlockKind,
    /// Still reading the condition (until THEN / DO / WHEN).
    header: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sep {
    None,
    /// No space, deliberately: the pieces of one name (`my-project`, `2020_sales`).
    Touch,
    Space,
    Newline(usize),
}

const JOIN_WORDS: &[&str] = &[
    "NATURAL", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "OUTER", "JOIN",
];
const NO_SPACE_BEFORE_PAREN: &[&str] = &[
    "UNNEST",
    "OPTIONS",
    "ROLLUP",
    "CUBE",
    "SETS",
    "STRUCT",
    "ARRAY",
    "OFFSET",
    "ORDINAL",
    "SAFE_OFFSET",
    "SAFE_ORDINAL",
    "PIVOT",
    "UNPIVOT",
];
const SELECT_END: &[&str] = &[
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "QUALIFY",
    "WINDOW",
    "ORDER",
    "LIMIT",
    "UNION",
    "INTERSECT",
    "EXCEPT",
];

struct Layout<'a> {
    prefs: &'a FormatPreferences,
    flags: Flags,
    tokens: &'a [Token],
    roles: &'a [TokenRole],
    texts: Vec<String>,
    gaps: Vec<Vec<Comment>>,
    out: String,
    line_indent: usize,
    frames: Vec<Frame>,
    blocks: Vec<Block>,
    statement_start: bool,
    statement_word: String,
    breaks: Vec<(usize, usize)>,
    /// The token that last closed a `<...>` type.
    angle_closed: Option<usize>,
}

impl<'a> Layout<'a> {
    fn indent_text(&self, level: usize) -> String {
        match self.prefs.indent_unit {
            IndentUnit::Tab => "\t".repeat(level),
            IndentUnit::Space => " ".repeat(level * self.prefs.tab_space_size),
        }
    }

    fn up(&self, i: usize) -> String {
        self.tokens.get(i).map(Token::upper).unwrap_or_default()
    }

    fn role(&self, i: usize) -> TokenRole {
        self.roles.get(i).copied().unwrap_or(TokenRole::Other)
    }

    fn is_kw(&self, i: usize, word: &str) -> bool {
        self.tokens.get(i).is_some_and(|t| t.is_keyword(word)) && self.role(i) == TokenRole::Keyword
    }

    fn punct(&self, i: usize, p: Punct) -> bool {
        self.tokens.get(i).is_some_and(|t| t.is_punct(p))
    }

    fn frame(&self) -> &Frame {
        self.frames.last().expect("frame")
    }

    fn frame_mut(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("frame")
    }

    fn newline(&mut self, indent: usize) {
        while self.out.ends_with(' ') || self.out.ends_with('\t') {
            self.out.pop();
        }
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        let text = self.indent_text(indent);
        self.out.push_str(&text);
        self.line_indent = indent;
    }

    fn push_sep(&mut self, sep: Sep, next: &str) {
        match sep {
            Sep::Touch => {}
            Sep::Newline(i) => self.newline(i),
            Sep::Space => {
                if !self.out.is_empty() && !self.out.ends_with(['\n', ' ', '\t']) {
                    self.out.push(' ');
                }
            }
            Sep::None => {
                // never let two tokens run together into a different one (`- -1` is not `--1`)
                let last = self.out.chars().next_back();
                let first = next.chars().next();
                if let (Some(a), Some(b)) = (last, first) {
                    let pair = format!("{a}{b}");
                    let joins = [
                        "--", "/*", "|>", "<>", "<=", ">=", "!=", "=>", "->", "||", "::", "<<",
                        ">>", "*/",
                    ];
                    let words = (a.is_alphanumeric()
                        || a == '_'
                        || a == '`'
                        || a == '\''
                        || a == '"')
                        && (b.is_alphanumeric() || b == '_' || b == '`' || b == '\'' || b == '"');
                    if joins.contains(&pair.as_str()) || words {
                        self.out.push(' ');
                    }
                }
            }
        }
    }

    /// Whether the `-`, `+` or `~` at `i` is a prefix operator.
    fn is_unary(&self, i: usize) -> bool {
        let t = &self.tokens[i];
        if !(t.is_punct(Punct::Minus) || t.is_punct(Punct::Plus) || t.is_punct(Punct::Tilde)) {
            return false;
        }
        if i == 0 {
            return true;
        }
        let prev = &self.tokens[i - 1];
        match &prev.kind {
            TokenKind::Punct(p) => !matches!(p, Punct::RParen | Punct::RBracket),
            TokenKind::Word => self.role(i - 1) == TokenRole::Keyword && !prev.is_keyword("END"),
            _ => false,
        }
    }

    /// Items of the select list starting after the SELECT at `i` (trailing comma not counted).
    fn select_items(&self, i: usize) -> usize {
        let mut depth = 0i32;
        let mut commas = 0;
        let mut last_comma = false;
        let mut j = i + 1;
        while let Some(t) = self.tokens.get(j) {
            match &t.kind {
                TokenKind::Punct(Punct::LParen | Punct::LBracket) => depth += 1,
                TokenKind::Punct(Punct::RParen | Punct::RBracket) => {
                    depth -= 1;
                    if depth < 0 {
                        break;
                    }
                }
                TokenKind::Punct(Punct::Semicolon | Punct::Pipe) if depth == 0 => break,
                TokenKind::Punct(Punct::Comma) if depth == 0 => {
                    commas += 1;
                    last_comma = true;
                    j += 1;
                    continue;
                }
                TokenKind::Word if depth == 0 && self.role(j) == TokenRole::Keyword => {
                    let up = t.upper();
                    let wildcard_except = up == "EXCEPT" && self.punct(j - 1, Punct::Star);
                    if SELECT_END.contains(&up.as_str()) && !wildcard_except {
                        break;
                    }
                }
                _ => {}
            }
            last_comma = false;
            j += 1;
        }
        if last_comma {
            commas
        } else {
            commas + 1
        }
    }

    fn body_indent(&self) -> usize {
        self.blocks.len()
    }

    fn start_statement(&mut self, i: usize) {
        let indent = self.body_indent();
        self.frames = vec![Frame::new(FrameKind::Statement, indent, indent)];
        self.statement_word = self.up(i);
        self.statement_start = false;
    }

    /// Scripting structure: block openers, branches and ends. Returns a separator when the token
    /// starts a line of the script's structure.
    fn block_sep(&mut self, i: usize) -> Option<Sep> {
        if self.frames.len() != 1 || self.frame().case_depth > 0 {
            return None;
        }
        let up = self.up(i);
        let at_start = self.statement_start || i == 0;
        let keyword = self.role(i) == TokenRole::Keyword;
        if at_start && keyword {
            if let Some(top) = self.blocks.last().copied() {
                let branch = match (top.kind, up.as_str()) {
                    (BlockKind::If, "ELSEIF") => Some(true),
                    (BlockKind::If, "ELSE") => Some(false),
                    (BlockKind::Case, "WHEN") => Some(true),
                    (BlockKind::Case, "ELSE") => Some(false),
                    (BlockKind::Repeat, "UNTIL") => Some(true),
                    (BlockKind::Begin, "EXCEPTION") => Some(true),
                    _ => None,
                };
                if let Some(header) = branch {
                    let indent = self.blocks.len() - 1;
                    self.frames = vec![Frame::new(FrameKind::Statement, indent, indent)];
                    self.statement_start = !header;
                    if let Some(b) = self.blocks.last_mut() {
                        b.header = header;
                    }
                    return Some(Sep::Newline(indent));
                }
                if up == "END" {
                    self.blocks.pop();
                    let indent = self.blocks.len();
                    self.frames = vec![Frame::new(FrameKind::Statement, indent, indent)];
                    self.statement_start = false;
                    self.statement_word = "END".to_string();
                    return Some(Sep::Newline(indent));
                }
            }
            let opens = match up.as_str() {
                "IF" if !self.punct(i + 1, Punct::LParen) => Some((BlockKind::If, true)),
                "WHILE" => Some((BlockKind::While, true)),
                "FOR" => Some((BlockKind::For, true)),
                "LOOP" => Some((BlockKind::Loop, false)),
                "REPEAT" => Some((BlockKind::Repeat, false)),
                "CASE" => Some((BlockKind::Case, true)),
                "BEGIN"
                    if !(self.is_kw(i + 1, "TRANSACTION")
                        || self.punct(i + 1, Punct::Semicolon)
                        || i + 1 >= self.tokens.len()) =>
                {
                    Some((BlockKind::Begin, false))
                }
                _ => None,
            };
            let indent = self.body_indent();
            self.start_statement(i);
            if let Some((kind, header)) = opens {
                self.blocks.push(Block { kind, header });
                self.statement_start = !header;
            }
            return Some(if i == 0 {
                Sep::None
            } else {
                Sep::Newline(indent)
            });
        }
        if at_start {
            let indent = self.body_indent();
            self.start_statement(i);
            // `label: BEGIN`
            return Some(if i == 0 {
                Sep::None
            } else {
                Sep::Newline(indent)
            });
        }
        // `label: LOOP` and a procedure's BEGIN open blocks mid-statement
        if keyword
            && self.punct(i.wrapping_sub(1), Punct::Colon)
            && ["BEGIN", "LOOP", "WHILE", "FOR", "REPEAT"].contains(&up.as_str())
        {
            let kind = match up.as_str() {
                "BEGIN" => BlockKind::Begin,
                "LOOP" => BlockKind::Loop,
                "WHILE" => BlockKind::While,
                "FOR" => BlockKind::For,
                _ => BlockKind::Repeat,
            };
            let header = matches!(kind, BlockKind::While | BlockKind::For);
            self.blocks.push(Block { kind, header });
            self.statement_start = !header;
            return Some(Sep::None);
        }
        if keyword && up == "BEGIN" && self.statement_word == "CREATE" {
            let indent = self.body_indent();
            self.blocks.push(Block {
                kind: BlockKind::Begin,
                header: false,
            });
            self.statement_start = true;
            return Some(Sep::Newline(indent));
        }
        if let Some(top) = self.blocks.last().copied() {
            if top.header && keyword {
                let ends = match top.kind {
                    BlockKind::If | BlockKind::Case => up == "THEN",
                    BlockKind::While | BlockKind::For => up == "DO",
                    BlockKind::Begin => up == "THEN",
                    BlockKind::Repeat => false,
                    BlockKind::Loop => false,
                };
                if ends {
                    if let Some(b) = self.blocks.last_mut() {
                        b.header = false;
                    }
                    self.statement_start = true;
                    return Some(Sep::Space);
                }
            }
        }
        None
    }

    /// The separator before token `i`, updating frame state.
    fn sep(&mut self, i: usize) -> Sep {
        if let Some(sep) = self.block_sep(i) {
            if !self.tokens[i].is_punct(Punct::LParen) {
                self.track(i);
                return sep;
            }
        }
        if i == 0 {
            self.track(i);
            return Sep::None;
        }
        let t = self.tokens[i].clone();
        let prev = self.tokens[i - 1].clone();
        let up = t.upper();
        let role = self.role(i);
        let prev_role = self.role(i - 1);
        let frame = self.frame().clone();

        // closing brackets
        if t.is_punct(Punct::RParen) {
            let closing = self
                .frames
                .pop()
                .unwrap_or_else(|| Frame::new(FrameKind::Paren, 0, 0));
            if self.frames.is_empty() {
                self.frames.push(Frame::new(FrameKind::Statement, 0, 0));
            }
            return if closing.kind == FrameKind::Query {
                Sep::Newline(closing.close_indent)
            } else {
                Sep::None
            };
        }
        if t.is_punct(Punct::RBracket) {
            if self.frame().kind == FrameKind::Bracket {
                self.frames.pop();
            }
            return Sep::None;
        }
        if frame.kind == FrameKind::Angle
            && (t.is_punct(Punct::Gt) || t.is_punct(Punct::ShiftRight))
        {
            self.angle_closed = Some(i);
            self.frames.pop();
            if t.is_punct(Punct::ShiftRight) && self.frame().kind == FrameKind::Angle {
                self.frames.pop();
            }
            return Sep::None;
        }
        if t.is_punct(Punct::Semicolon) {
            self.statement_start = true;
            return Sep::None;
        }
        if t.is_punct(Punct::Comma) {
            if frame.is_query()
                && frame.in_select
                && frame.select_multi
                && self.prefs_leading_commas()
            {
                return Sep::Newline(frame.indent + 1);
            }
            return Sep::None;
        }
        if t.is_punct(Punct::Dot) || prev.is_punct(Punct::Dot) {
            return Sep::None;
        }
        // `my-project.ds.t`, `t.2020_sales`: pieces of one name stay together
        if role == TokenRole::Identifier
            && prev_role == TokenRole::Identifier
            && prev.span.end == t.span.start
        {
            return Sep::Touch;
        }

        // after opening brackets
        if prev.is_punct(Punct::LParen) {
            if frame.kind == FrameKind::Query {
                self.track(i);
                return Sep::Newline(frame.indent);
            }
            self.track(i);
            return Sep::None;
        }
        if prev.is_punct(Punct::LBracket)
            || (prev.is_punct(Punct::Lt) && frame.kind == FrameKind::Angle)
        {
            self.track(i);
            return Sep::None;
        }
        if i >= 2 && self.is_unary(i - 1) {
            self.track(i);
            return Sep::None;
        }
        if i == 1 && self.is_unary(0) {
            return Sep::None;
        }

        // `ARRAY<INT64>[...]`, `STRUCT<a INT64>(...)`
        let after_type = self.angle_closed == Some(i - 1);
        // opening brackets
        if t.is_punct(Punct::LParen) {
            let query = self.tokens.get(i + 1).is_some_and(|n| {
                ["SELECT", "WITH", "FROM"].iter().any(|k| n.is_keyword(k))
                    && self.role(i + 1) == TokenRole::Keyword
            });
            let sep = if after_type
                || matches!(prev_role, TokenRole::Function | TokenRole::Type)
                || (prev_role == TokenRole::Keyword
                    && NO_SPACE_BEFORE_PAREN.contains(&prev.upper().as_str()))
            {
                Sep::None
            } else {
                Sep::Space
            };
            let line = self.line_indent;
            let kind = if query {
                FrameKind::Query
            } else {
                FrameKind::Paren
            };
            self.frames.push(Frame::new(kind, line + 1, line));
            return sep;
        }
        if t.is_punct(Punct::LBracket) {
            let subscript = matches!(prev.kind, TokenKind::Word | TokenKind::QuotedIdentifier(_))
                && !matches!(prev_role, TokenRole::Keyword)
                || prev.is_punct(Punct::RParen)
                || prev.is_punct(Punct::RBracket)
                || after_type
                || prev.is_keyword("ARRAY");
            self.frames.push(Frame::new(
                FrameKind::Bracket,
                self.line_indent,
                self.line_indent,
            ));
            return if subscript { Sep::None } else { Sep::Space };
        }
        if t.is_punct(Punct::Lt)
            && ((prev_role == TokenRole::Type
                && ["ARRAY", "STRUCT", "RANGE"].contains(&prev.upper().as_str()))
                || (prev.is_keyword("TABLE") && frame.kind != FrameKind::Statement)
                || frame.kind == FrameKind::Angle)
        {
            self.frames.push(Frame::new(
                FrameKind::Angle,
                self.line_indent,
                self.line_indent,
            ));
            return Sep::None;
        }
        if frame.kind == FrameKind::Angle && prev.is_punct(Punct::Comma) {
            return Sep::Space;
        }

        // pipe operators each start a line
        if t.is_punct(Punct::Pipe) && frame.is_query() {
            let indent = frame.indent;
            let f = self.frame_mut();
            f.in_pipe = true;
            f.in_select = false;
            return Sep::Newline(indent);
        }

        let sep = self.clause_sep(i, &prev, &up, role);
        self.track(i);
        // a comma in a multi-line select list ends the line
        if prev.is_punct(Punct::Comma) {
            let f = self.frame();
            if f.is_query() && f.in_select && f.select_multi && !self.prefs_leading_commas() {
                return Sep::Newline(f.indent + 1);
            }
            if f.is_query() && f.in_with && !f.in_select {
                return Sep::Newline(f.indent);
            }
        }
        sep
    }

    fn prefs_leading_commas(&self) -> bool {
        self.flags.commas && self.prefs.comma_position == CommaPosition::Leading
    }

    /// Clause keywords at query level start new lines.
    fn clause_sep(&mut self, i: usize, prev: &Token, up: &str, role: TokenRole) -> Sep {
        let frame = self.frame().clone();
        if !frame.is_query() || frame.case_depth > 0 || role != TokenRole::Keyword {
            return self.select_item_sep(i, prev);
        }
        let indent = frame.indent;
        let after_pipe = prev.is_punct(Punct::Pipe);
        if frame.in_pipe && !after_pipe {
            return Sep::Space;
        }
        let next_up = self.up(i + 1);
        let prev_up = prev.upper();
        let newline = match up {
            "SELECT" => !after_pipe,
            "FROM" => !after_pipe && prev_up != "DELETE" && prev_up != "DISTINCT",
            "WHERE" | "HAVING" | "QUALIFY" | "WINDOW" | "LIMIT" => !after_pipe,
            "GROUP" => next_up == "BY" && !after_pipe,
            "ORDER" => next_up == "BY" && !after_pipe,
            "UNION" | "INTERSECT" => {
                !["FULL", "LEFT", "INNER", "OUTER"].contains(&prev_up.as_str())
            }
            "EXCEPT" => {
                !prev.is_punct(Punct::Star)
                    && !["FULL", "LEFT", "INNER", "OUTER"].contains(&prev_up.as_str())
            }
            "FULL" | "LEFT" | "INNER"
                if ["UNION", "INTERSECT", "EXCEPT", "OUTER"].contains(&next_up.as_str()) =>
            {
                true
            }
            "WITH" => {
                !after_pipe
                    && !prev.is_punct(Punct::LParen)
                    && !["OFFSET", "CONNECTION", "PARTITION"].contains(&next_up.as_str())
                    && !self.punct(i + 1, Punct::LParen)
            }
            _ if JOIN_WORDS.contains(&up) && up != "OUTER" => {
                !JOIN_WORDS.contains(&prev_up.as_str()) && !after_pipe
            }
            "PARTITION" | "CLUSTER" => {
                self.statement_word == "CREATE"
                    && frame.kind == FrameKind::Statement
                    && next_up == "BY"
            }
            "OPTIONS" => self.statement_word == "CREATE" && frame.kind == FrameKind::Statement,
            "USING" | "WHEN" => {
                self.statement_word == "MERGE" && frame.kind == FrameKind::Statement
            }
            "ON" => self.statement_word == "MERGE" && frame.kind == FrameKind::Statement,
            "SET" => self.statement_word == "UPDATE" && frame.kind == FrameKind::Statement,
            "VALUES" => self.statement_word == "INSERT" && frame.kind == FrameKind::Statement,
            _ => false,
        };
        if newline && i > 0 {
            Sep::Newline(indent)
        } else {
            self.select_item_sep(i, prev)
        }
    }

    /// The first item of a multi-line select list starts its own line.
    fn select_item_sep(&mut self, i: usize, prev: &Token) -> Sep {
        let f = self.frame();
        if f.is_query() && f.in_select && f.select_multi {
            let modifier = |p: &Token| {
                ["SELECT", "DISTINCT", "ALL", "STRUCT", "VALUE"]
                    .iter()
                    .any(|k| p.is_keyword(k))
                    || (p.is_keyword("AS")
                        && self
                            .tokens
                            .get(i)
                            .is_some_and(|t| t.is_keyword("STRUCT") || t.is_keyword("VALUE")))
            };
            let starts_list = modifier(prev)
                && !self.tokens[i].is_keyword("DISTINCT")
                && !self.tokens[i].is_keyword("ALL")
                && !(self.tokens[i].is_keyword("AS")
                    && (self.up(i + 1) == "STRUCT" || self.up(i + 1) == "VALUE"))
                && !((prev.is_keyword("AS"))
                    && (self.tokens[i].is_keyword("STRUCT") || self.tokens[i].is_keyword("VALUE")));
            if starts_list && !prev.is_keyword("AS") {
                return Sep::Newline(f.indent + 1);
            }
            if starts_list && prev.is_keyword("AS") {
                return Sep::Space;
            }
            if (prev.is_keyword("STRUCT") || prev.is_keyword("VALUE"))
                && i >= 2
                && self.tokens[i - 2].is_keyword("AS")
            {
                return Sep::Newline(f.indent + 1);
            }
        }
        if self.role(i - 1) == TokenRole::Function && self.tokens[i].is_punct(Punct::LParen) {
            return Sep::None;
        }
        Sep::Space
    }

    /// Update frame state after deciding token `i`'s separator.
    fn track(&mut self, i: usize) {
        let t = &self.tokens[i];
        if !t.is_word() || self.role(i) != TokenRole::Keyword {
            return;
        }
        let up = t.upper();
        let prev_star = i > 0 && self.tokens[i - 1].is_punct(Punct::Star);
        let multi = if up == "SELECT" {
            self.select_items(i) > 1
        } else {
            false
        };
        let after_pipe = i > 0 && self.tokens[i - 1].is_punct(Punct::Pipe);
        let next_up = self.up(i + 1);
        let f = self.frame_mut();
        match up.as_str() {
            "CASE" => f.case_depth += 1,
            "END" if f.case_depth > 0 => f.case_depth -= 1,
            "BETWEEN" => f.between += 1,
            "SELECT" if !after_pipe => {
                f.in_select = true;
                f.select_multi = multi;
                f.in_with = false;
                f.in_pipe = false;
            }
            "SELECT" => {
                f.in_select = false;
            }
            "WITH" if next_up != "OFFSET" && next_up != "CONNECTION" => f.in_with = true,
            "EXCEPT" if prev_star => {}
            w if SELECT_END.contains(&w) => {
                f.in_select = false;
            }
            _ => {}
        }
    }

    fn emit_comment(&mut self, comment: &Comment, sep_indent: usize) {
        if comment.own_line {
            self.newline(sep_indent);
        } else if !self.out.is_empty() && !self.out.ends_with(['\n', ' ']) {
            self.out.push(' ');
        }
        self.out.push_str(&comment.text);
    }

    /// Whether the token at `i` is a binary operator (`AND`, `OR`, arithmetic, comparison, `||`, `|>`).
    fn is_binary_operator(&self, i: usize) -> bool {
        let t = &self.tokens[i];
        if t.is_keyword("AND") || t.is_keyword("OR") {
            return self.role(i) == TokenRole::Keyword;
        }
        let TokenKind::Punct(p) = &t.kind else {
            return false;
        };
        match p {
            Punct::Plus | Punct::Minus => !self.is_unary(i),
            Punct::Star => {
                // `a * b`, not `SELECT *`, `t.*` or `COUNT(*)`
                i > 0
                    && match &self.tokens[i - 1].kind {
                        TokenKind::Punct(q) => matches!(q, Punct::RParen | Punct::RBracket),
                        TokenKind::Word | TokenKind::QuotedIdentifier(_) => {
                            self.role(i - 1) != TokenRole::Keyword
                        }
                        _ => true,
                    }
            }
            Punct::Slash
            | Punct::Concat
            | Punct::Pipe
            | Punct::Eq
            | Punct::NotEq
            | Punct::LtGt
            | Punct::Lt
            | Punct::Gt
            | Punct::LtEq
            | Punct::GtEq => true,
            _ => false,
        }
    }

    /// Move comments so the layout can follow LT03 and LT10: a line comment after a binary operator goes before it
    /// (the operator then leads the next line), and a comment between `SELECT` and `DISTINCT`/`ALL` goes after
    /// the modifier. Comments keep their order; only their place relative to that one keyword changes.
    fn place_comments(&mut self) {
        let n = self.tokens.len();
        if self.flags.operators {
            for i in 0..n.saturating_sub(1) {
                if self.is_binary_operator(i) && self.gaps[i + 1].iter().any(|c| c.newline_after) {
                    let moved = std::mem::take(&mut self.gaps[i + 1]);
                    self.gaps[i].extend(moved);
                }
            }
        }
        if self.flags.select_modifiers {
            for i in 0..n.saturating_sub(2) {
                if self.is_kw(i, "SELECT")
                    && (self.is_kw(i + 1, "DISTINCT") || self.is_kw(i + 1, "ALL"))
                    && !self.gaps[i + 1].is_empty()
                {
                    let mut moved = std::mem::take(&mut self.gaps[i + 1]);
                    if let Some(first) = moved.first_mut() {
                        first.own_line = true;
                    }
                    moved.append(&mut self.gaps[i + 2]);
                    self.gaps[i + 2] = moved;
                }
            }
        }
    }

    fn run(mut self) -> String {
        self.place_comments();
        let n = self.tokens.len();
        let mut pending_newline = false;
        for i in 0..n {
            let mut sep = self.sep(i);
            let text = self.texts[i].clone();
            let gap = std::mem::take(&mut self.gaps[i]);
            if !gap.is_empty() {
                let attachable = (self.tokens[i].is_punct(Punct::Comma)
                    || self.tokens[i].is_punct(Punct::Semicolon))
                    && sep == Sep::None
                    && gap.iter().all(|c| !c.own_line);
                if attachable {
                    // keep `a, -- note` rather than putting the comma after the comment
                    self.push_sep(sep, &text);
                    self.out.push_str(&text);
                    for c in &gap {
                        self.emit_comment(c, self.line_indent);
                    }
                    pending_newline = gap.last().is_some_and(|c| c.newline_after);
                    continue;
                }
                let indent = match sep {
                    Sep::Newline(level) => level,
                    _ => self.line_indent + 1,
                };
                for c in &gap {
                    self.emit_comment(c, indent);
                }
                if gap.last().is_some_and(|c| c.newline_after) {
                    sep = match sep {
                        Sep::Newline(level) => Sep::Newline(level),
                        _ => Sep::Newline(indent),
                    };
                } else if sep == Sep::None {
                    sep = Sep::Space;
                }
            } else if pending_newline {
                sep = match sep {
                    Sep::Newline(level) => Sep::Newline(level),
                    _ => Sep::Newline(self.line_indent + 1),
                };
            }
            pending_newline = false;
            // a binary AND/OR in a condition is a place to break a long line
            let t = &self.tokens[i];
            if (t.is_keyword("AND") || t.is_keyword("OR")) && self.role(i) == TokenRole::Keyword {
                let between = t.is_keyword("AND") && self.frame().between > 0;
                if between {
                    self.frame_mut().between -= 1;
                } else if sep == Sep::Space {
                    let at = self.out.len();
                    self.breaks.push((at, self.line_indent + 1));
                }
            }
            self.push_sep(sep, &text);
            self.out.push_str(&text);
        }
        if let Some(trailing) = self.gaps.get(n).cloned() {
            for c in &trailing {
                let indent = self.line_indent;
                self.emit_comment(c, indent);
            }
        }
        self.wrap_long_lines();
        self.out
    }

    /// Break lines longer than the limit before their AND/OR.
    fn wrap_long_lines(&mut self) {
        if !self.flags.long_lines || self.breaks.is_empty() {
            return;
        }
        let max = self.prefs.max_line_length;
        let mut out = self.out.clone();
        // group break points by line
        let mut by_line: Vec<Vec<(usize, usize)>> = Vec::new();
        let mut start = 0;
        for line in self.out.split('\n') {
            let end = start + line.len();
            let points: Vec<(usize, usize)> = self
                .breaks
                .iter()
                .copied()
                .filter(|(at, _)| *at >= start && *at <= end)
                .collect();
            if line.chars().count() > max
                && !points.is_empty()
                && !line.trim_start().starts_with("--")
            {
                by_line.push(points);
            }
            start = end + 1;
        }
        for points in by_line.into_iter().rev() {
            for (at, indent) in points.into_iter().rev() {
                // `at` is just before the separator space of AND/OR
                let space_end = at + out[at..].len() - out[at..].trim_start_matches(' ').len();
                let replacement = format!("\n{}", self.indent_text(indent));
                out.replace_range(at..space_end, &replacement);
            }
        }
        self.out = out;
    }
}

/// Lay out one statement (`roles` are its significant tokens' roles; `all` its tokens with trivia).
/// Returns the text and, per significant token, whether its case may have changed.
fn layout_statement(
    all: &[Token],
    roles: &[TokenRole],
    prefs: &FormatPreferences,
    flags: Flags,
    created: &HashSet<String>,
) -> (String, Vec<bool>) {
    let (tokens, gaps) = comment_gaps(all);
    let case = recased(&tokens, roles, prefs, flags, created);
    let allowed: Vec<bool> = case.iter().map(Option::is_some).collect();
    let texts: Vec<String> = tokens
        .iter()
        .zip(case)
        .map(|(t, c)| c.unwrap_or_else(|| t.text.clone()))
        .collect();
    if !flags.relayout {
        // case changes only: every byte of whitespace and comment stays
        let mut out = String::new();
        let mut k = 0;
        for t in all {
            if t.is_trivia() {
                out.push_str(&t.text);
            } else {
                out.push_str(&texts[k]);
                k += 1;
            }
        }
        return (out, allowed);
    }
    let layout = Layout {
        prefs,
        flags,
        tokens: &tokens,
        roles,
        texts,
        gaps,
        out: String::new(),
        line_indent: 0,
        frames: vec![Frame::new(FrameKind::Statement, 0, 0)],
        blocks: Vec::new(),
        statement_start: true,
        statement_word: String::new(),
        breaks: Vec::new(),
        angle_closed: None,
    };
    (layout.run(), allowed)
}

/// One formatting pass over the whole text: the text, the statements kept as written, and per
/// significant input token whether formatting may have changed its case.
fn format_once(
    sql: &str,
    prefs: &FormatPreferences,
    flags: Flags,
) -> Result<(String, usize, Vec<bool>)> {
    let all = tokenize_with_trivia(sql)?;
    let significant_tokens: Vec<Token> = all.iter().filter(|t| !t.is_trivia()).cloned().collect();
    let created = created_functions(&significant_tokens);
    // statement spans and roles: from a parse of the whole text, else statement by statement
    let mut pieces: Vec<(usize, usize, Option<Vec<TokenRole>>)> = Vec::new();
    match parse_script(sql) {
        Ok(script) => {
            let mut k = 0;
            for (statement, span) in script.statements.iter().zip(&script.spans) {
                let start_k = script
                    .tokens
                    .iter()
                    .position(|t| t.span.start == span.start)
                    .unwrap_or(k);
                let end_k = script
                    .tokens
                    .iter()
                    .rposition(|t| t.span.end == span.end)
                    .map_or(start_k, |e| e + 1);
                k = end_k;
                let roles = (!matches!(statement, Statement::Raw(_)))
                    .then(|| script.roles[start_k..end_k].to_vec());
                pieces.push((span.start, span.end, roles));
            }
        }
        Err(error) => {
            let significant: Vec<&Token> = all.iter().filter(|t| !t.is_trivia()).collect();
            let mut start: Option<usize> = None;
            let mut end = 0;
            let mut spans = Vec::new();
            for t in significant.iter().map(Some).chain(std::iter::once(None)) {
                match t {
                    Some(t) if !t.is_punct(Punct::Semicolon) => {
                        start.get_or_insert(t.span.start);
                        end = t.span.end;
                    }
                    _ => {
                        if let Some(s) = start.take() {
                            spans.push((s, end));
                        }
                    }
                }
            }
            if spans.len() < 2 {
                return Err(error);
            }
            for (s, e) in spans {
                let roles = parse_script(&sql[s..e])
                    .ok()
                    .filter(|p| {
                        p.statements.len() == 1 && !matches!(p.statements[0], Statement::Raw(_))
                    })
                    .map(|p| p.roles);
                pieces.push((s, e, roles));
            }
        }
    }
    if pieces.is_empty() {
        return Ok((sql.to_string(), 0, Vec::new()));
    }
    let kept = pieces.iter().filter(|p| p.2.is_none()).count();
    if kept == pieces.len() {
        return Err(SqlError::Format("could not parse this SQL".to_string()));
    }
    let mut out = String::new();
    let mut allowed = Vec::new();
    let significant = |text: &str| -> usize {
        tokenize_with_trivia(text)
            .map(|t| t.iter().filter(|t| !t.is_trivia()).count())
            .unwrap_or(0)
    };
    let mut position = 0;
    for (index, (start, end, roles)) in pieces.iter().enumerate() {
        let gap = &sql[position..*start];
        allowed.extend(std::iter::repeat_n(false, significant(gap)));
        emit_gap(&mut out, gap, index == 0, false, flags);
        let statement_tokens: Vec<Token> = tokenize_with_trivia(&sql[*start..*end])?;
        match roles {
            Some(roles) => {
                let (text, recased) =
                    layout_statement(&statement_tokens, roles, prefs, flags, &created);
                out.push_str(&text);
                allowed.extend(recased);
            }
            None => {
                out.push_str(&sql[*start..*end]);
                allowed.extend(std::iter::repeat_n(false, significant(&sql[*start..*end])));
            }
        }
        position = *end;
    }
    emit_gap(&mut out, &sql[position..], false, true, flags);
    if flags.relayout {
        let ends_with_newline = sql.ends_with('\n');
        while out.ends_with(['\n', ' ', '\t', '\r']) {
            out.pop();
        }
        if ends_with_newline {
            out.push('\n');
        }
    }
    Ok((out, kept, allowed))
}

/// The text between statements: semicolons, comments and whitespace, laid out tidily.
fn emit_gap(out: &mut String, gap: &str, first: bool, last: bool, flags: Flags) {
    if !flags.relayout {
        out.push_str(gap);
        return;
    }
    let tokens = tokenize_with_trivia(gap).unwrap_or_default();
    let mut newlines_seen = 0usize;
    let mut blank = false;
    let mut line_comment_open = false;
    for t in &tokens {
        match &t.kind {
            TokenKind::Whitespace => {
                let count = t.text.matches('\n').count();
                newlines_seen += count;
                if count >= 2 {
                    blank = true;
                }
            }
            TokenKind::Punct(Punct::Semicolon) => {
                while out.ends_with([' ', '\t']) {
                    out.pop();
                }
                if line_comment_open {
                    out.push('\n');
                }
                out.push(';');
                line_comment_open = false;
                newlines_seen = 0;
                blank = false;
            }
            TokenKind::Comment(kind) => {
                let text = if *kind == CommentKind::Block {
                    t.text.clone()
                } else {
                    t.text.trim_end().to_string()
                };
                if out.is_empty() {
                } else if newlines_seen > 0 {
                    while out.ends_with([' ', '\t']) {
                        out.pop();
                    }
                    if blank && !first {
                        out.push('\n');
                    }
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                out.push_str(&text);
                line_comment_open = *kind != CommentKind::Block;
                newlines_seen = 0;
                blank = false;
            }
            _ => {}
        }
    }
    if last {
        return;
    }
    if out.is_empty() {
        return;
    }
    while out.ends_with([' ', '\t']) {
        out.pop();
    }
    if first && !line_comment_open && newlines_seen == 0 {
        out.push(' ');
        return;
    }
    out.push('\n');
    if blank && !first {
        out.push('\n');
    }
}

// ------------------------------------------------------------------------ complexity

const WEIGHTS: &[(&str, f64)] = &[
    ("joins", 2.0),
    ("ctes", 1.0),
    ("subqueries", 3.0),
    ("set_operations", 2.0),
    ("case_expressions", 1.0),
    ("window_functions", 2.0),
    ("predicates", 0.5),
    ("max_nesting", 2.0),
];

/// How complex a score is: `< 10` low, `< 25` moderate, `< 50` high, otherwise very high.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComplexityBand {
    Low,
    Moderate,
    High,
    VeryHigh,
}

impl ComplexityBand {
    pub fn from_score(score: f64) -> Self {
        if score < 10.0 {
            ComplexityBand::Low
        } else if score < 25.0 {
            ComplexityBand::Moderate
        } else if score < 50.0 {
            ComplexityBand::High
        } else {
            ComplexityBand::VeryHigh
        }
    }

    /// The reference's spelling (`"very high"`).
    pub fn label(self) -> &'static str {
        match self {
            ComplexityBand::Low => "low",
            ComplexityBand::Moderate => "moderate",
            ComplexityBand::High => "high",
            ComplexityBand::VeryHigh => "very high",
        }
    }
}

/// The counts a complexity score is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ComplexityMetrics {
    /// Explicit joins, plus each FROM item after the first (a comma join).
    pub joins: usize,
    pub ctes: usize,
    /// Parenthesized SELECTs that are not CTE bodies.
    pub subqueries: usize,
    pub set_operations: usize,
    /// CASE expressions, `IF(...)` included.
    pub case_expressions: usize,
    pub window_functions: usize,
    /// AND / OR operators.
    pub predicates: usize,
    /// SELECT nesting depth below the top level.
    pub max_nesting: usize,
    pub lines: usize,
}

impl ComplexityMetrics {
    fn get(&self, key: &str) -> f64 {
        (match key {
            "joins" => self.joins,
            "ctes" => self.ctes,
            "subqueries" => self.subqueries,
            "set_operations" => self.set_operations,
            "case_expressions" => self.case_expressions,
            "window_functions" => self.window_functions,
            "predicates" => self.predicates,
            "max_nesting" => self.max_nesting,
            _ => self.lines,
        }) as f64
    }
}

/// A structural complexity score with its breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Complexity {
    pub score: f64,
    pub band: ComplexityBand,
    pub metrics: ComplexityMetrics,
}

impl Complexity {
    /// `{"score", "band", "metrics"}` with the reference's band label.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "score": self.score,
            "band": self.band.label(),
            "metrics": serde_json::to_value(self.metrics).unwrap_or_default(),
        })
    }
}

#[derive(Default)]
struct Counter {
    m: ComplexityMetrics,
    max_depth: usize,
}

impl Counter {
    fn statement(&mut self, s: &Statement) {
        // the statement-level walk: queries are counted with their depth, other expressions plainly
        match s {
            Statement::Query(q) => self.query(q, 0),
            Statement::CreateTable(c) => {
                if let Some(q) = &c.query {
                    self.query(q, 0)
                }
            }
            Statement::CreateView(c) => self.query(&c.query, 0),
            Statement::CreateTableFunction(c) => self.query(&c.query, 0),
            Statement::Insert(i) => match &i.source {
                InsertSource::Query(q) => self.query(q, 0),
                InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| self.expr(e, 0)),
            },
            Statement::ExportData(e) => self.query(&e.query, 0),
            Statement::ForIn { query, body, .. } => {
                self.query(query, 0);
                body.iter().for_each(|s| self.statement(s));
            }
            Statement::BeginEnd {
                body, exception, ..
            } => body
                .iter()
                .chain(exception.iter().flatten())
                .for_each(|s| self.statement(s)),
            Statement::CreateProcedure(p) => p
                .body
                .iter()
                .chain(p.exception.iter().flatten())
                .for_each(|s| self.statement(s)),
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
                    self.expr(&b.condition, 0);
                    b.body.iter().for_each(|s| self.statement(s));
                }
                else_branch.iter().flatten().for_each(|s| self.statement(s));
            }
            Statement::Loop { body, .. }
            | Statement::While { body, .. }
            | Statement::Repeat { body, .. } => {
                if let Statement::While { condition, .. } = s {
                    self.expr(condition, 0);
                }
                body.iter().for_each(|s| self.statement(s));
            }
            Statement::Update(u) => {
                u.assignments.iter().for_each(|a| self.expr(&a.value, 0));
                u.from.iter().for_each(|t| self.table_with_joins(t, 0));
                if u.from.len() > 1 {
                    self.m.joins += u.from.len() - 1;
                }
                if let Some(e) = &u.selection {
                    self.expr(e, 0);
                }
            }
            Statement::Delete(d) => {
                if let Some(e) = &d.selection {
                    self.expr(e, 0);
                }
            }
            Statement::Merge(m) => {
                self.factor(&m.source, 0);
                self.expr(&m.on, 0);
                for c in &m.clauses {
                    if let Some(e) = &c.condition {
                        self.expr(e, 0);
                    }
                    match &c.action {
                        MergeAction::Update(a) => a.iter().for_each(|a| self.expr(&a.value, 0)),
                        MergeAction::Insert { values, .. } => {
                            values.iter().for_each(|e| self.expr(e, 0))
                        }
                        MergeAction::Delete => {}
                    }
                }
            }
            Statement::Set { value, .. } => self.expr(value, 0),
            Statement::Declare {
                default: Some(e), ..
            } => self.expr(e, 0),
            Statement::Assert { condition, .. } => self.expr(condition, 0),
            Statement::CreateFunction(f) => {
                if let FunctionBody::Expr(e) = &f.body {
                    self.expr(e, 0)
                }
            }
            _ => {}
        }
    }

    /// A parenthesized query: counted as a subquery when it is a plain SELECT (as the reference counts).
    fn nested_query(&mut self, q: &Query, depth: usize) {
        if q.with.is_none() && q.pipes.is_empty() && matches!(q.body, SetExpr::Select(_)) {
            self.m.subqueries += 1;
        }
        self.query(q, depth);
    }

    fn query(&mut self, q: &Query, depth: usize) {
        if let Some(with) = &q.with {
            self.m.ctes += with.ctes.len();
            for cte in &with.ctes {
                self.query(&cte.query, depth);
            }
        }
        self.set_expr(&q.body, depth);
        q.order_by.iter().for_each(|o| self.expr(&o.expr, depth));
        for pipe in &q.pipes {
            self.pipe(pipe, depth);
        }
    }

    fn set_expr(&mut self, body: &SetExpr, depth: usize) {
        match body {
            SetExpr::Select(s) => self.select(s, depth + 1),
            SetExpr::Query(q) => self.nested_query(q, depth),
            SetExpr::SetOperation { left, right, .. } => {
                self.m.set_operations += 1;
                self.set_expr(left, depth);
                self.set_expr(right, depth);
            }
            SetExpr::From(from) => {
                from.iter().for_each(|t| self.table_with_joins(t, depth));
                if from.len() > 1 {
                    self.m.joins += from.len() - 1;
                }
            }
        }
    }

    fn pipe(&mut self, pipe: &PipeOperator, depth: usize) {
        match pipe {
            PipeOperator::Where(e) => self.expr(e, depth),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => items.iter().for_each(|i| self.select_item(i, depth)),
            PipeOperator::Set(a) => a.iter().for_each(|a| self.expr(&a.value, depth)),
            PipeOperator::Aggregate {
                items, group_by, ..
            } => items
                .iter()
                .chain(group_by.iter())
                .for_each(|i| self.expr(&i.expr, depth)),
            PipeOperator::Join(j) => {
                self.m.joins += 1;
                self.factor(&j.relation, depth);
                if let JoinConstraint::On(e) = &j.constraint {
                    self.expr(e, depth);
                }
            }
            PipeOperator::OrderBy(items) => items.iter().for_each(|o| self.expr(&o.expr, depth)),
            PipeOperator::SetOperation { queries, .. } => {
                self.m.set_operations += queries.len();
                queries.iter().for_each(|q| self.nested_query(q, depth));
            }
            PipeOperator::Call { function, .. } => self.function(function, depth),
            PipeOperator::Assert { condition, .. } => self.expr(condition, depth),
            PipeOperator::MatchRecognize { spec, .. } => {
                spec.exprs().into_iter().for_each(|e| self.expr(e, depth))
            }
            PipeOperator::Align { spec, .. } => {
                spec.exprs().into_iter().for_each(|e| self.expr(e, depth))
            }
            _ => {}
        }
    }

    fn select(&mut self, s: &Select, depth: usize) {
        self.max_depth = self.max_depth.max(depth);
        s.projection.iter().for_each(|i| self.select_item(i, depth));
        s.from.iter().for_each(|t| self.table_with_joins(t, depth));
        if s.from.len() > 1 {
            self.m.joins += s.from.len() - 1;
        }
        for e in s
            .where_clause
            .iter()
            .chain(s.having.iter())
            .chain(s.qualify.iter())
        {
            self.expr(e, depth);
        }
        if let Some(GroupBy::Items(items)) = &s.group_by {
            for item in items {
                self.group_item(item, depth);
            }
        }
    }

    fn group_item(&mut self, item: &GroupByItem, depth: usize) {
        match item {
            GroupByItem::Expr(e) => self.expr(e, depth),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                es.iter().for_each(|e| self.expr(e, depth))
            }
            GroupByItem::GroupingSets(items) => {
                items.iter().for_each(|i| self.group_item(i, depth))
            }
            GroupByItem::Empty => {}
        }
    }

    fn select_item(&mut self, item: &SelectItem, depth: usize) {
        match item {
            SelectItem::Expr { expr, .. } => self.expr(expr, depth),
            SelectItem::Wildcard(o) => o.replace.iter().for_each(|r| self.expr(&r.expr, depth)),
            SelectItem::QualifiedWildcard { qualifier, options } => {
                self.expr(qualifier, depth);
                options
                    .replace
                    .iter()
                    .for_each(|r| self.expr(&r.expr, depth));
            }
        }
    }

    fn table_with_joins(&mut self, t: &TableWithJoins, depth: usize) {
        self.factor(&t.relation, depth);
        for j in &t.joins {
            self.m.joins += 1;
            self.factor(&j.relation, depth);
            if let JoinConstraint::On(e) = &j.constraint {
                self.expr(e, depth);
            }
        }
    }

    fn factor(&mut self, f: &TableFactor, depth: usize) {
        match f {
            TableFactor::Derived { subquery, .. } => self.nested_query(subquery, depth),
            TableFactor::Unnest { array, .. } => self.expr(array, depth),
            TableFactor::TableFunction { function, .. } => self.function(function, depth),
            TableFactor::NestedJoin { table, .. } => self.table_with_joins(table, depth),
            TableFactor::Pivot {
                table, aggregates, ..
            } => {
                self.factor(table, depth);
                aggregates.iter().for_each(|a| self.expr(&a.expr, depth));
            }
            TableFactor::Unpivot { table, .. } => self.factor(table, depth),
            TableFactor::MatchRecognize { table, spec, .. } => {
                self.factor(table, depth);
                spec.exprs().into_iter().for_each(|e| self.expr(e, depth));
            }
            TableFactor::Align { table, spec, .. } => {
                self.factor(table, depth);
                spec.exprs().into_iter().for_each(|e| self.expr(e, depth));
            }
            TableFactor::Table { system_time, .. } => {
                if let Some(e) = system_time {
                    self.expr(e, depth);
                }
            }
        }
    }

    fn function(&mut self, f: &Function, depth: usize) {
        if f.over.is_some() {
            self.m.window_functions += 1;
        }
        if f.name.0.len() == 1 && f.name.0[0].value.eq_ignore_ascii_case("IF") {
            self.m.case_expressions += 1;
        }
        for arg in &f.args {
            if let FunctionArg::Expr(e) = arg {
                self.expr(e, depth);
            }
        }
        if let Some(WindowType::Spec(spec)) = &f.over {
            spec.partition_by.iter().for_each(|e| self.expr(e, depth));
            spec.order_by.iter().for_each(|o| self.expr(&o.expr, depth));
        }
        f.order_by.iter().for_each(|o| self.expr(&o.expr, depth));
    }

    fn expr(&mut self, e: &Expr, depth: usize) {
        match e {
            Expr::BinaryOp { left, op, right } => {
                if matches!(op, BinaryOperator::And | BinaryOperator::Or) {
                    self.m.predicates += 1;
                }
                self.expr(left, depth);
                self.expr(right, depth);
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                self.m.case_expressions += 1;
                if let Some(o) = operand {
                    self.expr(o, depth);
                }
                for b in branches {
                    self.expr(&b.condition, depth);
                    self.expr(&b.result, depth);
                }
                if let Some(x) = else_result {
                    self.expr(x, depth);
                }
            }
            Expr::Function(f) => self.function(f, depth),
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
                self.nested_query(q, depth)
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr, depth);
                self.nested_query(subquery, depth);
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                self.expr(expr, depth);
                match patterns {
                    LikePatterns::Subquery(q) => self.nested_query(q, depth),
                    LikePatterns::Unnest(a) => self.expr(a, depth),
                    LikePatterns::List(l) => l.iter().for_each(|x| self.expr(x, depth)),
                }
            }
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. } => self.expr(expr, depth),
            Expr::NamedArg { value, .. } => self.expr(value, depth),
            Expr::IsDistinctFrom { left, right, .. } => {
                self.expr(left, depth);
                self.expr(right, depth);
            }
            Expr::InList { expr, list, .. } => {
                self.expr(expr, depth);
                list.iter().for_each(|x| self.expr(x, depth));
            }
            Expr::InUnnest { expr, array, .. } => {
                self.expr(expr, depth);
                self.expr(array, depth);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr, depth);
                self.expr(low, depth);
                self.expr(high, depth);
            }
            Expr::Like { expr, pattern, .. } => {
                self.expr(expr, depth);
                self.expr(pattern, depth);
            }
            Expr::Cast { expr, .. } | Expr::Extract { expr, .. } => self.expr(expr, depth),
            Expr::Struct { fields, .. } => fields.iter().for_each(|f| self.expr(&f.expr, depth)),
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => items.iter().for_each(|x| self.expr(x, depth)),
            Expr::Subscript { expr, index, .. } => {
                self.expr(expr, depth);
                self.expr(index, depth);
            }
            Expr::ScalarWith { bindings, body } => {
                bindings.iter().for_each(|(_, x)| self.expr(x, depth));
                self.expr(body, depth);
            }
            Expr::Lambda { body, .. } => self.expr(body, depth),
            Expr::Literal(Literal::Interval(i)) => self.expr(&i.value, depth),
            _ => {}
        }
    }
}

/// Score a query's structural complexity: a weighted sum of joins (comma joins included), CTEs,
/// subqueries, set operations, CASE expressions (`IF` included), window functions, AND/OR
/// predicates and maximum SELECT nesting. Bands: `< 10` low, `< 25` moderate, `< 50` high,
/// otherwise very high. For SQLX, score the SQL sections with interpolations masked.
/// Count SQL lines only, excluding whitespace between sections and all block bodies.
pub fn complexity(sql: &str) -> Result<Complexity> {
    let mut counter = Counter::default();
    let mut count = |text: &str| -> Result<usize> {
        let statements = parse_statements(text)
            .map_err(|_| SqlError::Format("could not parse this SQL".to_string()))?;
        for statement in &statements {
            counter.statement(statement);
        }
        Ok(statements.len())
    };
    let mut lines = 0;
    if looks_like_sqlx(sql) {
        for section in split_sqlx_sections(sql)? {
            if !section.is_block() && !section.text.trim().is_empty() {
                let masked = mask_sqlx(&section.text)?;
                if !generated_only(&masked) {
                    count(&masked.masked)?;
                    lines += section.text.trim().lines().count();
                }
            }
        }
    } else {
        if count(sql)? == 0 {
            return Err(SqlError::Format("could not parse this SQL".to_string()));
        }
        lines = sql.lines().count();
    }
    let mut metrics = counter.m;
    metrics.max_nesting = counter.max_depth.saturating_sub(1);
    metrics.lines = lines;
    let score = round_half_away(
        WEIGHTS
            .iter()
            .map(|(key, weight)| metrics.get(key) * weight)
            .sum(),
        1,
    );
    Ok(Complexity {
        score,
        band: ComplexityBand::from_score(score),
        metrics,
    })
}

/// The complexity of a pipeline of tables.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PipelineComplexity {
    /// `structural` plus one per table (lower is better).
    pub score: f64,
    /// The sum of every table query's complexity score.
    pub structural: f64,
    pub tables: usize,
}

/// [`complexity`] summed over a pipeline's queries, plus one per table so a pass-through table counts.
pub fn pipeline_complexity(tables: &IndexMap<String, String>) -> Result<PipelineComplexity> {
    let mut structural = 0.0;
    for sql in tables.values() {
        structural += complexity(sql)?.score;
    }
    let structural = round_half_away(structural, 1);
    Ok(PipelineComplexity {
        score: round_half_away(structural + tables.len() as f64, 1),
        structural,
        tables: tables.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(sql: &str) -> String {
        format_sql(sql, &FormatPreferences::default()).unwrap_or_else(|e| panic!("{sql:?}: {e}"))
    }

    #[test]
    fn preferences_validate() {
        assert_eq!(
            parse_preferences(&serde_json::Value::Null).unwrap(),
            FormatPreferences::default()
        );
        let p = parse_preferences(&serde_json::json!({"keyword_case": "lower", "tab_space_size": 4, "rules": ["LT01", "CP01", "LT01"]})).unwrap();
        assert_eq!(p.keyword_case, KeywordCase::Lower);
        assert_eq!(p.tab_space_size, 4);
        assert_eq!(p.rules, vec!["LT01", "CP01"]);
        for bad in [
            serde_json::json!([]),
            serde_json::json!({"nope": 1}),
            serde_json::json!({"rules": []}),
            serde_json::json!({"rules": ["bad rule!"]}),
            serde_json::json!({"max_line_length": 5}),
            serde_json::json!({"max_line_length": true}),
            serde_json::json!({"indent_unit": "spaces"}),
        ] {
            assert!(parse_preferences(&bad).is_err(), "{bad}");
        }
        let round = parse_preferences(&FormatPreferences::default().to_json()).unwrap();
        assert_eq!(round, FormatPreferences::default());
        let y = FormatPreferences::from_yaml("keyword_case: capitalise\ncomma_position: leading\n")
            .unwrap();
        assert_eq!(y.comma_position, CommaPosition::Leading);
        assert_eq!(format_rules().len(), RULES.len());
        let per_category = parse_preferences(
            &serde_json::json!({"keyword_case": "upper", "function_case": "lower", "type_case": "capitalise"}),
        )
        .unwrap();
        assert_eq!(per_category.function_case, Some(KeywordCase::Lower));
        assert_eq!(per_category.literal_case, None);
        assert_eq!(per_category.type_case, Some(KeywordCase::Capitalise));
        assert!(parse_preferences(&serde_json::json!({"literal_case": "mixed"})).is_err());
    }

    #[test]
    fn identifiers_rule_only_when_named() {
        let f = flags(&FormatPreferences::default());
        assert!(f.keywords && f.functions && f.relayout && !f.identifiers);
        let mut p = FormatPreferences::default();
        p.rules.push("CP02".into());
        assert!(flags(&p).identifiers);
        p.exclude_rules.push("capitalisation.identifiers".into());
        assert!(!flags(&p).identifiers);
    }

    #[test]
    fn formats_a_query() {
        let out = fmt("select a, b as c, count(*) from `p.d.t` t left join u on t.id = u.id where a > 1 and b is not null group by 1, 2 order by c desc limit 10");
        assert_eq!(
            out,
            "SELECT\n  a,\n  b AS c,\n  COUNT(*)\nFROM `p.d.t` t\nLEFT JOIN u ON t.id = u.id\nWHERE a > 1 AND b IS NOT NULL\nGROUP BY 1, 2\nORDER BY c DESC\nLIMIT 10"
        );
        assert_eq!(fmt(&out), out, "formatting is idempotent");
    }

    #[test]
    fn indents_subqueries_and_ctes() {
        let out = fmt("with a as (select 1 as x), b as (select x from a) select * from b where x in (select x from a)");
        assert_eq!(
            out,
            "WITH a AS (
  SELECT 1 AS x
),
b AS (
  SELECT x
  FROM a
)
SELECT *
FROM b
WHERE x IN (
  SELECT x
  FROM a
)"
        );
        assert_eq!(fmt(&out), out);
    }

    #[test]
    fn keeps_comments_and_user_function_case() {
        let sql = "-- header\nselect myFn(x), lower(y) -- trailing\n/* block */ from t # hash\n";
        let out = fmt(sql);
        assert!(out.starts_with("-- header\nSELECT"), "{out}");
        assert!(out.contains("myFn(x)"), "{out}");
        assert!(out.contains("LOWER(y)"), "{out}");
        assert!(out.contains("-- trailing"), "{out}");
        assert!(out.contains("/* block */"), "{out}");
        assert!(out.ends_with("# hash\n"), "{out:?}");
        assert_eq!(fmt(&out), out);
    }

    #[test]
    fn keyword_case_policies() {
        let mut p = FormatPreferences {
            keyword_case: KeywordCase::Lower,
            ..FormatPreferences::default()
        };
        assert_eq!(
            format_sql("SELECT NULL FROM T", &p).unwrap(),
            "select null\nfrom T"
        );
        p.keyword_case = KeywordCase::Capitalise;
        assert_eq!(
            format_sql("select x from t", &p).unwrap(),
            "Select x\nFrom t"
        );
        p.keyword_case = KeywordCase::Consistent;
        assert_eq!(
            format_sql("select x FROM t", &p).unwrap(),
            "select x\nfrom t"
        );
        let only_case = FormatPreferences {
            rules: vec!["capitalisation".into()],
            ..FormatPreferences::default()
        };
        assert_eq!(
            format_sql("select  x\n from t", &only_case).unwrap(),
            "SELECT  x\n FROM t"
        );
    }

    #[test]
    fn leading_commas() {
        let p = FormatPreferences {
            comma_position: CommaPosition::Leading,
            ..FormatPreferences::default()
        };
        assert_eq!(
            format_sql("select a, b from t", &p).unwrap(),
            "SELECT\n  a\n  , b\nFROM t"
        );
    }

    #[test]
    fn statements_and_unparseable_ones() {
        let (out, kept) = format_statements(
            "select 1;\n\ngrant x on y to z;select 2",
            &FormatPreferences::default(),
        )
        .unwrap();
        assert_eq!(kept, 1);
        assert_eq!(out, "SELECT 1;\n\ngrant x on y to z;\nSELECT 2");
        assert!(format_sql("select from where", &FormatPreferences::default()).is_err());
        let outcome = format_with_diagnostics("select from where", &FormatPreferences::default());
        assert_eq!(outcome.diagnostics[0].code, "parse_error");
        assert_eq!(outcome.sql, "select from where");
    }

    #[test]
    fn sqlx_formats_and_scores_the_query() {
        let sql = "config { type: \"table\" }\nselect * from ${ref(\"t\")}";
        let outcome = format_with_diagnostics(sql, &FormatPreferences::default());
        assert!(outcome.changed);
        assert!(outcome.diagnostics.is_empty());
        assert_eq!(
            outcome.sql,
            format!(
                "config {{ type: \"table\" }}\n{}",
                fmt("select * from t").replace("FROM t", "FROM ${ref(\"t\")}")
            )
        );
        assert_eq!(complexity(sql), complexity("select * from t"));
    }

    #[test]
    fn formats_scripts() {
        let out = fmt("declare x int64 default 0; if x > 0 then select 1; else begin select 2; end; end if; while x < 3 do set x = x + 1; end while;");
        assert_eq!(
            out,
            "DECLARE x INT64 DEFAULT 0;\nIF x > 0 THEN\n  SELECT 1;\nELSE\n  BEGIN\n    SELECT 2;\n  END;\nEND IF;\nWHILE x < 3 DO\n  SET x = x + 1;\nEND WHILE;"
        );
        assert_eq!(fmt(&out), out);
    }

    #[test]
    fn formats_dml_and_pipes() {
        let out = fmt("merge d.t t using s on t.id = s.id when matched then update set v = case when s.v > 0 then s.v else 0 end when not matched then insert (id) values (s.id)");
        assert_eq!(
            out,
            "MERGE d.t t\nUSING s\nON t.id = s.id\nWHEN MATCHED THEN UPDATE SET v = CASE WHEN s.v > 0 THEN s.v ELSE 0 END\nWHEN NOT MATCHED THEN INSERT (id) VALUES (s.id)"
        );
        let out = fmt("from t |> where x > 1 |> aggregate sum(x) as s group by k");
        assert_eq!(
            out,
            "FROM t\n|> WHERE x > 1\n|> AGGREGATE SUM(x) AS s GROUP BY k"
        );
    }

    #[test]
    fn wraps_long_conditions() {
        let sql = "select a from t where alpha_column_name = 1 and beta_column_name = 2 and gamma_column_name between 3 and 4";
        let out = fmt(sql);
        assert_eq!(
            out,
            "SELECT a\nFROM t\nWHERE alpha_column_name = 1\n  AND beta_column_name = 2\n  AND gamma_column_name BETWEEN 3 AND 4"
        );
    }

    #[test]
    fn never_joins_tokens() {
        let out = fmt("select - -1, a - -b, x / -y from t");
        assert!(out.contains("- -1"), "{out}");
        let out =
            fmt("select array<struct<a int64>>[], struct<int64>(1), arr[offset(0)], -x from t");
        assert!(out.contains("ARRAY<STRUCT<a INT64>>[]"), "{out}");
        assert!(out.contains("STRUCT<INT64>(1)"), "{out}");
        assert!(out.contains("arr[OFFSET(0)]"), "{out}");
        assert!(out.contains("-x"), "{out}");
    }

    #[test]
    fn complexity_scores() {
        let c = complexity("SELECT * FROM t").unwrap();
        assert_eq!(c.score, 0.0);
        assert_eq!(c.band, ComplexityBand::Low);
        let c = complexity(
            "WITH a AS (SELECT * FROM t) SELECT x, CASE WHEN y THEN 1 END, IF(z, 1, 2), ROW_NUMBER() OVER (ORDER BY x)
             FROM a JOIN b ON a.k = b.k, c WHERE x > 1 AND y < 2 OR z IN (SELECT z FROM d)
             UNION ALL SELECT 1, 2, 3, 4 FROM (SELECT 1)",
        )
        .unwrap();
        let m = c.metrics;
        assert_eq!(m.joins, 2);
        assert_eq!(m.ctes, 1);
        assert_eq!(m.subqueries, 2);
        assert_eq!(m.set_operations, 1);
        assert_eq!(m.case_expressions, 2);
        assert_eq!(m.window_functions, 1);
        assert_eq!(m.predicates, 2);
        assert_eq!(m.max_nesting, 1);
        assert_eq!(m.lines, 3);
        // 2*2 + 1 + 3*2 + 2 + 2 + 2 + 0.5*2 + 2*1
        assert_eq!(c.score, 20.0);
        assert_eq!(c.band, ComplexityBand::Moderate);
        assert_eq!(c.to_json()["band"], "moderate");
        assert_eq!(ComplexityBand::from_score(50.0).label(), "very high");
        assert!(complexity("SELECT FROM").is_err());
        let mut tables = IndexMap::new();
        tables.insert("a".to_string(), "SELECT * FROM x".to_string());
        tables.insert(
            "b".to_string(),
            "SELECT * FROM a JOIN c USING (k)".to_string(),
        );
        let p = pipeline_complexity(&tables).unwrap();
        assert_eq!(p.structural, 2.0);
        assert_eq!(p.score, 4.0);
        assert_eq!(p.tables, 2);
    }
}
