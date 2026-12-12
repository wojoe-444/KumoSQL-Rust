//! Why a case is or is not in the BigQuery subset, stated explicitly.
//!
//! Every case gets all the [`Flag`]s that apply and exactly one primary [`Reason`], the first that
//! applies in the order of the `Reason` variants. Scorers choose their own eligibility from the flags
//! (the archived scorers each had their own); the primary reason gives the inventory one
//! denominator-preserving count per case, so no case disappears without a reason.
//!
//! The BigQuery feature list is the archived expected-results scorer's ([`BIGQUERY_FEATURES`]); the
//! narrower list the archived conformance scorer claimed is [`CONFORMANCE_CLAIMED_FEATURES`].

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::case::{Case, ExpectedState, FixtureFile, PrepareStatement, StatementKind};
use crate::types::FixtureType;
use crate::value::{Expected, Order, Value};

/// GoogleSQL language features BigQuery has, from the archived expected-results scorer
/// (`BIGQUERY_FEATURES` in `tools/googlesql_results_eval.py`). Unsure features were left out.
pub const BIGQUERY_FEATURES: &[&str] = &[
    "ANALYTIC_FUNCTIONS",
    "NUMERIC_TYPE",
    "BIGNUMERIC_TYPE",
    "CIVIL_TIME",
    "JSON_TYPE",
    "INTERVAL_TYPE",
    "RANGE_TYPE",
    "GEOGRAPHY",
    "GROUP_BY_ROLLUP",
    "GROUPING_SETS",
    "GROUPING_BUILTIN",
    "GROUP_BY_STRUCT",
    "GROUP_BY_ALL",
    "QUALIFY",
    "PIVOT",
    "UNPIVOT",
    "TABLESAMPLE",
    "WITH_RECURSIVE",
    "WITH_ON_SUBQUERY",
    "SAFE_FUNCTION_CALL",
    "NULL_HANDLING_MODIFIER_IN_AGGREGATE",
    "NULL_HANDLING_MODIFIER_IN_ANALYTIC",
    "ORDER_BY_IN_AGGREGATE",
    "LIMIT_IN_AGGREGATE",
    "HAVING_IN_AGGREGATE",
    "NULLS_FIRST_LAST_IN_ORDER_BY",
    "IS_DISTINCT",
    "LIKE_ANY_SOME_ALL",
    "LIKE_ANY_SOME_ALL_ARRAY",
    "COLLATION_SUPPORT",
    "ANNOTATION_FRAMEWORK",
    "ORDER_BY_COLLATE",
    "FORMAT_IN_CAST",
    "PARAMETERIZED_TYPES",
    "CORRESPONDING",
    "CORRESPONDING_FULL",
    "BY_NAME",
    "PIPES",
    "TABLE_VALUED_FUNCTIONS",
    "TEMPLATE_FUNCTIONS",
    "CREATE_TABLE_FUNCTION",
    "NAMED_ARGUMENTS",
    "ENCRYPTION",
    "JSON_VALUE_EXTRACTION_FUNCTIONS",
    "JSON_LAX_VALUE_EXTRACTION_FUNCTIONS",
    "JSON_ARRAY_FUNCTIONS",
    "JSON_CONSTRUCTOR_FUNCTIONS",
    "JSON_MUTATOR_FUNCTIONS",
    "JSON_KEYS_FUNCTION",
    "JSON_QUERY_LAX",
    "JSON_ARRAY_VALUE_EXTRACTION_FUNCTIONS",
    "TIME_BUCKET_FUNCTIONS",
    "SELECT_STAR_EXCEPT_REPLACE",
    "DATE_TIME_CONSTRUCTORS",
    "WEEK_WITH_WEEKDAY",
    "ROUND_WITH_ROUNDING_MODE",
];

/// The features the archived conformance scorer claimed (`CLAIMED_FEATURES` in
/// `tools/googlesql_conformance.py`), fixed before its evaluator had any function.
pub const CONFORMANCE_CLAIMED_FEATURES: &[&str] = &[
    "ANALYTIC_FUNCTIONS",
    "NUMERIC_TYPE",
    "BIGNUMERIC_TYPE",
    "CIVIL_TIME",
    "INTERVAL_TYPE",
    "HAVING_IN_AGGREGATE",
    "SAFE_FUNCTION_CALL",
    "ORDER_BY_IN_AGGREGATE",
    "LIMIT_IN_AGGREGATE",
    "NULL_HANDLING_MODIFIER_IN_AGGREGATE",
    "NULL_HANDLING_MODIFIER_IN_ANALYTIC",
    "NULLS_FIRST_LAST_IN_ORDER_BY",
    "WITH_RECURSIVE",
    "WITH_ON_SUBQUERY",
    "GROUP_BY_STRUCT",
    "GROUP_BY_ARRAY",
    "GROUPING_SETS",
    "GROUP_BY_ROLLUP",
    "GROUPING_BUILTIN",
    "GROUP_BY_ALL",
    "MULTI_GROUPING_SETS",
    "QUALIFY",
    "PIVOT",
    "UNPIVOT",
    "BY_NAME",
    "CORRESPONDING",
    "CORRESPONDING_FULL",
    "LIKE_ANY_SOME_ALL",
    "LIKE_ANY_SOME_ALL_ARRAY",
    "ENFORCE_CONDITIONAL_EVALUATION",
    "IS_DISTINCT",
];

/// Type words in SQL text that name a type BigQuery lacks, when not followed by `(` (a function).
const NON_BIGQUERY_TYPE_WORDS: &[&str] = &[
    "INT32", "UINT32", "UINT64", "FLOAT32", "FLOAT", "DOUBLE", "PROTO", "ENUM", "MAP", "UUID",
];

/// One observation about a case. A case may have several.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "flag", rename_all = "snake_case")]
pub enum Flag {
    /// The block has outputs but no SQL (the input part holds only options).
    EmptyQuery,
    /// The block has SQL but no output part.
    MissingExpected,
    UnreadableExpected {
        error: String,
    },
    /// More than one output part; only the first is the result.
    ExtraOutputs {
        count: usize,
    },
    NotAQuery {
        statement: StatementKind,
    },
    #[serde(rename = "non_bigquery_feature")]
    NonBigQueryFeature {
        features: Vec<String>,
    },
    /// The expected result holds only with a BigQuery feature turned off.
    #[serde(rename = "forbidden_bigquery_feature")]
    ForbiddenBigQueryFeature {
        features: Vec<String>,
    },
    /// `load_proto_*` / `load_enum_names` options, or PROTO or ENUM in the result type.
    ProtoOrEnum,
    #[serde(rename = "non_bigquery_result_type")]
    NonBigQueryResultType {
        types: Vec<String>,
    },
    /// A type word BigQuery lacks in the SQL or parameters (a word scan outside string literals).
    #[serde(rename = "non_bigquery_type_in_sql")]
    NonBigQueryTypeInSql {
        words: Vec<String>,
    },
    /// The SQL names a prepared table with a column of a type BigQuery lacks.
    #[serde(rename = "reads_non_bigquery_table")]
    ReadsNonBigQueryTable {
        tables: Vec<String>,
    },
    /// The SQL names a prepared table whose printed rows could not be read.
    ReadsUnreadableTable {
        tables: Vec<String>,
    },
    /// The SQL names a function or graph a preparation block creates.
    UsesPreparedObject {
        names: Vec<String>,
    },
    QueryParameters,
    /// The file or case sets `default_time_zone` (otherwise the driver uses America/Los_Angeles).
    TimeZone {
        zone: String,
    },
    Nondeterministic,
    /// A script result, or a top-level value that is not an array of rows (DML).
    NotRows,
    /// Values kept as raw text (JSON, PROTO, RANGE, ...).
    RawValues {
        types: Vec<String>,
    },
    /// TIME, DATETIME, TIMESTAMP or INTERVAL values with digits below microseconds.
    SubMicrosecond,
    /// An array of two or more elements printed without `known order:` or `unknown order:`.
    UnmarkedOrder,
    ExpectedError {
        code: Option<String>,
    },
    Unnamed,
    DuplicateName,
    /// An option keyword not in lower case (the driver ignores case; some archived tools did not).
    OptionSpelling {
        written: Vec<String>,
    },
}

/// The primary reason, in precedence order: the first that applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Malformed,
    UnreadableExpected,
    NotAQuery,
    #[serde(rename = "non_bigquery_feature")]
    NonBigQueryFeature,
    #[serde(rename = "forbidden_bigquery_feature")]
    ForbiddenBigQueryFeature,
    ProtoOrEnum,
    #[serde(rename = "non_bigquery_type")]
    NonBigQueryType,
    QueryParameters,
    Nondeterministic,
    NotRows,
    UnsupportedEncoding,
    /// In the BigQuery subset; the expected result is an error.
    EligibleError,
    /// In the BigQuery subset; the expected result is rows.
    EligibleRows,
}

impl Reason {
    pub const ALL: [Reason; 13] = [
        Reason::Malformed,
        Reason::UnreadableExpected,
        Reason::NotAQuery,
        Reason::NonBigQueryFeature,
        Reason::ForbiddenBigQueryFeature,
        Reason::ProtoOrEnum,
        Reason::NonBigQueryType,
        Reason::QueryParameters,
        Reason::Nondeterministic,
        Reason::NotRows,
        Reason::UnsupportedEncoding,
        Reason::EligibleError,
        Reason::EligibleRows,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Malformed => "malformed",
            Reason::UnreadableExpected => "unreadable_expected",
            Reason::NotAQuery => "not_a_query",
            Reason::NonBigQueryFeature => "non_bigquery_feature",
            Reason::ForbiddenBigQueryFeature => "forbidden_bigquery_feature",
            Reason::ProtoOrEnum => "proto_or_enum",
            Reason::NonBigQueryType => "non_bigquery_type",
            Reason::QueryParameters => "query_parameters",
            Reason::Nondeterministic => "nondeterministic",
            Reason::NotRows => "not_rows",
            Reason::UnsupportedEncoding => "unsupported_encoding",
            Reason::EligibleError => "eligible_error",
            Reason::EligibleRows => "eligible_rows",
        }
    }

    pub fn is_eligible(self) -> bool {
        matches!(self, Reason::EligibleError | Reason::EligibleRows)
    }
}

/// A case's flags and primary reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Classification {
    pub flags: Vec<Flag>,
    pub reason: Reason,
}

impl Classification {
    pub fn has(&self, pred: impl Fn(&Flag) -> bool) -> bool {
        self.flags.iter().any(pred)
    }
}

/// Per-file facts the classification needs.
struct FileFacts {
    /// Lower-cased table name to (non-BigQuery type names, readable).
    tables: BTreeMap<String, (Vec<String>, bool)>,
    /// Lower-cased names of prepared functions and graphs.
    objects: BTreeSet<String>,
    name_counts: BTreeMap<String, usize>,
}

impl FileFacts {
    fn new(file: &FixtureFile) -> FileFacts {
        let mut tables = BTreeMap::new();
        for table in file.tables() {
            let entry = match &table.contents {
                Ok(rows) => {
                    let mut names: Vec<String> = rows
                        .columns
                        .iter()
                        .flat_map(|c| c.resolved_type.non_bigquery_names())
                        .collect();
                    names.sort();
                    names.dedup();
                    (names, true)
                }
                Err(_) => (Vec::new(), false),
            };
            tables.insert(table.name.to_ascii_lowercase(), entry);
        }
        let objects = file
            .prepare
            .iter()
            .filter_map(|p| match &p.statement {
                PrepareStatement::Function { name, .. }
                | PrepareStatement::PropertyGraph { name } => Some(name.to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        let mut name_counts = BTreeMap::new();
        for case in &file.cases {
            if let Some(name) = &case.name {
                *name_counts.entry(name.clone()).or_insert(0) += 1;
            }
        }
        FileFacts {
            tables,
            objects,
            name_counts,
        }
    }
}

/// Classifies every case of a file, in order.
pub fn classify_file(file: &FixtureFile) -> Vec<Classification> {
    let facts = FileFacts::new(file);
    file.cases
        .iter()
        .map(|case| classify_with(case, &facts))
        .collect()
}

fn classify_with(case: &Case, facts: &FileFacts) -> Classification {
    let mut flags = Vec::new();
    if case.statement == StatementKind::Empty {
        flags.push(Flag::EmptyQuery);
    }
    match &case.expected {
        ExpectedState::Missing => flags.push(Flag::MissingExpected),
        ExpectedState::Unreadable { error } => flags.push(Flag::UnreadableExpected {
            error: error.0.clone(),
        }),
        ExpectedState::Parsed { .. } => {}
    }
    if !case.extra_outputs.is_empty() {
        flags.push(Flag::ExtraOutputs {
            count: case.extra_outputs.len(),
        });
    }
    if !matches!(case.statement, StatementKind::Query | StatementKind::Empty) {
        flags.push(Flag::NotAQuery {
            statement: case.statement.clone(),
        });
    }
    let required = case.required_features();
    let outside: Vec<String> = required
        .iter()
        .filter(|f| !BIGQUERY_FEATURES.contains(&f.as_str()))
        .cloned()
        .collect();
    if !outside.is_empty() {
        flags.push(Flag::NonBigQueryFeature { features: outside });
    }
    let forbidden: Vec<String> = case
        .forbidden_features()
        .into_iter()
        .filter(|f| BIGQUERY_FEATURES.contains(&f.as_str()))
        .collect();
    if !forbidden.is_empty() {
        flags.push(Flag::ForbiddenBigQueryFeature {
            features: forbidden,
        });
    }
    let proto_option = ["load_proto_files", "load_proto_names", "load_enum_names"]
        .iter()
        .any(|k| case.option(k).is_some_and(|v| !v.is_empty()));
    let result_type = match case.expected.parsed() {
        Some(Expected::Value { ty, .. }) => Some(resolved_result_type(case, ty)),
        _ => None,
    };
    let result_non_bq = result_type
        .as_ref()
        .map(FixtureType::non_bigquery_names)
        .unwrap_or_default();
    if proto_option || result_non_bq.iter().any(|n| n == "PROTO" || n == "ENUM") {
        flags.push(Flag::ProtoOrEnum);
    }
    if !result_non_bq.is_empty() {
        flags.push(Flag::NonBigQueryResultType {
            types: result_non_bq.clone(),
        });
    }
    let mut words = non_bigquery_type_words(&case.sql);
    if let Some(params) = case.parameters() {
        words.extend(non_bigquery_type_words(params));
    }
    words.sort();
    words.dedup();
    if !words.is_empty() {
        flags.push(Flag::NonBigQueryTypeInSql {
            words: words.clone(),
        });
    }
    let mut non_bq_tables = Vec::new();
    let mut unreadable_tables = Vec::new();
    let mut objects = Vec::new();
    for name in &case.prepared_references {
        if let Some((types, readable)) = facts.tables.get(name) {
            if !readable {
                unreadable_tables.push(name.clone());
            } else if !types.is_empty() {
                non_bq_tables.push(name.clone());
            }
        }
        if facts.objects.contains(name) {
            objects.push(name.clone());
        }
    }
    if !non_bq_tables.is_empty() {
        flags.push(Flag::ReadsNonBigQueryTable {
            tables: non_bq_tables.clone(),
        });
    }
    if !unreadable_tables.is_empty() {
        flags.push(Flag::ReadsUnreadableTable {
            tables: unreadable_tables,
        });
    }
    if !objects.is_empty() {
        flags.push(Flag::UsesPreparedObject { names: objects });
    }
    if case.parameters().is_some() {
        flags.push(Flag::QueryParameters);
    }
    if let Some(zone) = case.time_zone() {
        flags.push(Flag::TimeZone {
            zone: zone.to_string(),
        });
    }
    if case.nondeterministic() {
        flags.push(Flag::Nondeterministic);
    }
    let mut raw_types = BTreeSet::new();
    let mut sub_micro = false;
    let mut unmarked = false;
    match case.expected.parsed() {
        Some(Expected::Script { .. }) => flags.push(Flag::NotRows),
        Some(Expected::Value { ty, value, .. }) => {
            if !matches!(ty, FixtureType::Array(_)) {
                flags.push(Flag::NotRows);
            }
            value.walk(&mut |v| match v {
                Value::Raw { type_name, .. } => {
                    raw_types.insert(type_name.clone());
                }
                Value::Array(a) if a.order == Order::Unmarked && a.elements.len() > 1 => {
                    unmarked = true
                }
                _ => {}
            });
            sub_micro = value.has_sub_microsecond();
        }
        Some(Expected::Error { code, .. }) => {
            flags.push(Flag::ExpectedError { code: code.clone() })
        }
        None => {}
    }
    if !raw_types.is_empty() {
        flags.push(Flag::RawValues {
            types: raw_types.into_iter().collect(),
        });
    }
    if sub_micro {
        flags.push(Flag::SubMicrosecond);
    }
    if unmarked {
        flags.push(Flag::UnmarkedOrder);
    }
    match &case.name {
        None => flags.push(Flag::Unnamed),
        Some(name) if facts.name_counts.get(name).copied().unwrap_or(0) > 1 => {
            flags.push(Flag::DuplicateName)
        }
        _ => {}
    }
    let written: Vec<String> = case
        .raw_options
        .iter()
        .filter(|o| o.key_as_written != o.key)
        .map(|o| o.key_as_written.clone())
        .collect();
    if !written.is_empty() {
        flags.push(Flag::OptionSpelling { written });
    }

    let has = |pred: &dyn Fn(&Flag) -> bool| flags.iter().any(pred);
    let reason = if has(&|f| matches!(f, Flag::EmptyQuery | Flag::MissingExpected)) {
        Reason::Malformed
    } else if has(&|f| matches!(f, Flag::UnreadableExpected { .. })) {
        Reason::UnreadableExpected
    } else if has(&|f| matches!(f, Flag::NotAQuery { .. })) {
        Reason::NotAQuery
    } else if has(&|f| matches!(f, Flag::NonBigQueryFeature { .. })) {
        Reason::NonBigQueryFeature
    } else if has(&|f| matches!(f, Flag::ForbiddenBigQueryFeature { .. })) {
        Reason::ForbiddenBigQueryFeature
    } else if has(&|f| matches!(f, Flag::ProtoOrEnum)) {
        Reason::ProtoOrEnum
    } else if has(&|f| {
        matches!(
            f,
            Flag::NonBigQueryResultType { .. } | Flag::NonBigQueryTypeInSql { .. }
        )
    }) {
        Reason::NonBigQueryType
    } else if has(&|f| matches!(f, Flag::QueryParameters)) {
        Reason::QueryParameters
    } else if has(&|f| matches!(f, Flag::Nondeterministic)) {
        Reason::Nondeterministic
    } else if has(&|f| matches!(f, Flag::NotRows)) {
        Reason::NotRows
    } else if has(&|f| matches!(f, Flag::RawValues { .. } | Flag::SubMicrosecond)) {
        Reason::UnsupportedEncoding
    } else if has(&|f| matches!(f, Flag::ExpectedError { .. })) {
        Reason::EligibleError
    } else {
        Reason::EligibleRows
    };
    Classification { flags, reason }
}

/// The result type with `ARRAY<>` columns resolved from the values.
fn resolved_result_type(case: &Case, ty: &FixtureType) -> FixtureType {
    match case.expected_rows() {
        Some(rows) if !rows.value_table => FixtureType::Array(Some(Box::new(FixtureType::Struct(
            rows.columns
                .iter()
                .map(|c| crate::types::Field {
                    name: c.name.clone(),
                    ty: c.resolved_type.clone(),
                })
                .collect(),
        )))),
        Some(rows) => FixtureType::Array(Some(Box::new(rows.columns[0].resolved_type.clone()))),
        None => ty.clone(),
    }
}

/// Upper-cased type words BigQuery lacks, outside string literals and comments, not followed by `(`.
pub fn non_bigquery_type_words(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            let triple = bytes[i..].starts_with(&[b; 3]);
            if triple {
                let close = [b; 3];
                i += 3;
                while i < bytes.len() && !bytes[i..].starts_with(&close) {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 3;
            } else {
                i += 1;
                while i < bytes.len() && bytes[i] != b {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            continue;
        }
        if b == b'#' || (b == b'-' && bytes.get(i + 1) == Some(&b'-')) {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let preceded_by_dot = start > 0 && bytes[start - 1] == b'.';
            let word = sql[start..i].to_ascii_uppercase();
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let call = bytes.get(j) == Some(&b'(');
            if !preceded_by_dot && !call && NON_BIGQUERY_TYPE_WORDS.contains(&word.as_str()) {
                found.insert(word);
            }
            continue;
        }
        i += 1;
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_words_skip_literals_comments_and_calls() {
        assert_eq!(
            non_bigquery_type_words("SELECT CAST(x AS INT32), 'double', FLOAT(j), t.float -- uint64\n, CAST(y AS double)"),
            vec!["DOUBLE".to_string(), "INT32".to_string()]
        );
        assert!(non_bigquery_type_words("SELECT float_val, CAST(1 AS FLOAT64)").is_empty());
    }

    #[test]
    fn feature_lists_are_sorted_out() {
        for f in CONFORMANCE_CLAIMED_FEATURES {
            // The conformance list is narrower except for three features the expected-results list
            // leaves out as unsure; this records that difference.
            let in_bq = BIGQUERY_FEATURES.contains(f);
            assert!(
                in_bq
                    || [
                        "GROUP_BY_ARRAY",
                        "MULTI_GROUPING_SETS",
                        "ENFORCE_CONDITIONAL_EVALUATION"
                    ]
                    .contains(f)
            );
        }
    }
}
