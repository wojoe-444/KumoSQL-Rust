//! Why the evaluator could not run a query, in words that hold none of its values and names.
//!
//! The evaluator's messages can quote a value of the rows, a literal or a column. A message is
//! repeated only when nothing in it comes from the query or the rows; else a general one is given.

use std::collections::BTreeSet;

use kumosql_eval::EvalFailure;

/// The run-time errors that say nothing about the values, by how their message starts.
const RUNTIME: [(&str, &str); 25] = [
    ("division by zero", "a division by zero"),
    ("int64", "an INT64 result is out of range"),
    ("double overflow", "a FLOAT64 result is out of range"),
    ("numeric overflow", "a NUMERIC result is out of range"),
    ("NUMERIC out of range", "a NUMERIC result is out of range"),
    ("BIGNUMERIC", "a BIGNUMERIC result is out of range"),
    ("Date out of range", "a DATE is out of range"),
    ("DATETIME out of range", "a DATETIME is out of range"),
    ("TIMESTAMP out of range", "a TIMESTAMP is out of range"),
    ("Timestamp out of range", "a TIMESTAMP is out of range"),
    ("Interval overflow", "an INTERVAL is out of range"),
    ("Array index", "an array position is out of bounds"),
    (
        "Scalar subquery produced more than one element",
        "a scalar subquery returns more than one row",
    ),
    ("Invalid date", "a text is not a DATE"),
    ("Invalid DATE", "a value is not a DATE"),
    ("Invalid datetime", "a text is not a DATETIME"),
    ("Invalid timestamp", "a text is not a TIMESTAMP"),
    ("Invalid time zone", "a text is not a time zone"),
    ("Invalid time ", "a text is not a TIME"),
    ("Bad int64 value", "a text is not an INT64"),
    ("Bad double value", "a text is not a FLOAT64"),
    ("Bad bool value", "a text is not a BOOL"),
    (
        "Failed to parse input string",
        "a text does not match its format",
    ),
    ("Invalid JSONPath", "a JSON path is not valid"),
    (
        "Cannot parse regular expression",
        "a regular expression is not valid",
    ),
];

/// Words of the evaluator's messages that a query can hold too, but that name no table, column or
/// value.
fn is_sql_word(word: &str) -> bool {
    const MORE: [&str; 12] = [
        "PIVOT",
        "UNPIVOT",
        "TABLESAMPLE",
        "INT64",
        "FLOAT64",
        "NUMERIC",
        "BIGNUMERIC",
        "STRING",
        "BYTES",
        "BOOL",
        "GEOGRAPHY",
        "JSON",
    ];
    kumosql_sql::token::is_reserved_keyword(word)
        || kumosql_sql::formatting::is_builtin_function(word)
        || MORE.contains(&word.to_ascii_uppercase().as_str())
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// The part of a message about the query that repeats nothing of the query.
fn general_part<'m>(message: &'m str, sql: &str) -> Option<&'m str> {
    let start = message.split(": ").next().unwrap_or(message).trim();
    let names: BTreeSet<String> = words(sql)
        .filter(|word| !is_sql_word(word))
        .map(str::to_lowercase)
        .collect();
    let quotes = start.contains(['\'', '"', '`', '\0']);
    let holds_a_name = words(start).any(|word| {
        names.contains(&word.to_lowercase()) || (word.starts_with(|c: char| c.is_ascii_digit()))
    });
    (!start.is_empty() && !quotes && !holds_a_name).then_some(start)
}

/// What a failure says, without anything of the query or the rows.
pub(crate) fn safe_reason(failure: &EvalFailure, sql: &str) -> String {
    let message = failure.message();
    match failure {
        EvalFailure::Unsupported(_) => match general_part(message, sql) {
            Some(part) => format!("the offline evaluator does not support this query: {part}"),
            None if message.starts_with("function ") => {
                "the query calls a function that the offline evaluator does not know".into()
            }
            None => "query uses a construct not supported by the offline evaluator".into(),
        },
        EvalFailure::AnalysisError(_) if message.starts_with("Table not found") => {
            "a table of the query has no rows: give it with --table or --tables".into()
        }
        EvalFailure::AnalysisError(_) => {
            let part = match message {
                m if m.starts_with("Unrecognized name")
                    || (m.starts_with("Name ") && m.contains(" not found")) =>
                {
                    Some("a column of the query is not in its tables")
                }
                m => general_part(m, sql),
            };
            match part {
                Some(part) => format!("BigQuery would reject this query: {part}"),
                None => "query analysis failed in the offline evaluator".into(),
            }
        }
        EvalFailure::RuntimeError(_) => RUNTIME
            .iter()
            .find(|(start, _)| message.starts_with(start))
            .map_or_else(
                || "query evaluation failed at runtime".into(),
                |(_, text)| format!("the query fails on these rows: {text}"),
            ),
    }
}

/// [`safe_reason`] of a failure that an executor turned into text. `None` for the text of another
/// engine.
pub(crate) fn safe_text(text: &str, sql: &str) -> Option<String> {
    let text = text.strip_prefix("the query failed: ")?;
    let (kind, message) = text.split_once(": ")?;
    let failure = match kind {
        "unsupported" => EvalFailure::Unsupported(message.into()),
        "analysis error" => EvalFailure::AnalysisError(message.into()),
        "runtime error" => EvalFailure::RuntimeError(message.into()),
        _ => return None,
    };
    Some(safe_reason(&failure, sql))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_repeats_no_name_and_no_value() {
        let sql = "SELECT secret_col, 98765 FROM `p.d.hidden` WHERE region = 'north'";
        let unsupported = |m: &str| safe_reason(&EvalFailure::Unsupported(m.into()), sql);
        assert!(
            unsupported("aggregate function HLL_COUNT").ends_with("aggregate function HLL_COUNT")
        );
        for text in [
            "function secret_col",
            "integer literal 98765 beyond INT64",
            "JSON path \"$.north\"",
            "GROUP BY name region matches several names",
        ] {
            let said = unsupported(text);
            assert!(
                !said.contains("secret_col") && !said.contains("98765"),
                "{said}"
            );
            assert!(
                !said.contains("north") && !said.contains("region"),
                "{said}"
            );
        }
        let analysis = |m: &str| safe_reason(&EvalFailure::AnalysisError(m.into()), sql);
        assert_eq!(
            analysis("Unrecognized name: secret_col"),
            "BigQuery would reject this query: a column of the query is not in its tables"
        );
        assert!(
            !analysis("Field name region does not exist in STRUCT<a INT64>").contains("region")
        );
        let runtime = |m: &str| safe_reason(&EvalFailure::RuntimeError(m.into()), sql);
        assert_eq!(
            runtime("Bad int64 value: north"),
            "the query fails on these rows: a text is not an INT64"
        );
        assert_eq!(runtime("north"), "query evaluation failed at runtime");
    }
}
