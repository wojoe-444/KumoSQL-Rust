//! Plain-language versions of the reason codes the analysis uses, and small text helpers.

use std::sync::OnceLock;

use regex::Regex;

/// The reason codes of table profiles, lineage and impact, with what they mean for an agent.
pub const REASONS: &[(&str, &str)] = &[
    ("nested_field", "reads a field of a computed value or through a path that is not a plain list of field names"),
    ("unnest_element", "reads an element of an array that the query unnests, which is not a column of any table"),
    ("ambiguous_column", "the column name could come from more than one table"),
    ("source_without_grain", "reads a table that is not defined in the project, so which columns identify a row is unknown"),
    ("unexpanded_star", "SELECT * over a table whose columns are not known"),
    ("unknown_column", "the column is not among the columns the project knows for that table"),
    ("not_written", "a column the table's CREATE TABLE declares that no statement in the project writes"),
    ("unparsed_model", "the model's SQL could not be read"),
    ("unparsed", "the model's SQL could not be read"),
    ("cycle", "the model sits in a dependency cycle"),
    ("incomplete_lineage", "some column meanings are unknown, so tables cannot be compared"),
    ("grain_unknown", "which columns identify a row is unknown"),
    ("grain_not_in_output", "the columns that identify a row are not in the table's output"),
    ("analysis_gaps", "some models could not be fully analysed, so the list is a lower bound"),
    ("template_columns", "a template expression may read columns that are not known"),
    ("unresolved_template", "a template expression could not be resolved"),
    ("outside_scope", "outside the requested scope"),
    ("opaque_filter", "a filter could not be put in comparable form"),
    ("non_deterministic_filter", "a filter depends on the time it runs"),
    ("input_not_comparable", "a table it reads has a row scope that cannot be compared"),
    ("grouping_sets", "GROUPING SETS or ROLLUP rows have no single grain"),
    ("set_returning_select", "the query returns more than one row per input row"),
    ("unsupported_source", "reads a source of a kind that is not analysed"),
    ("parse_error", "the SQL could not be parsed"),
    ("no_query", "the model has no query"),
    ("unparsed_operation", "an operation statement could not be read"),
    ("insert_target_columns", "an INSERT without a column list"),
    ("insert_column_count_mismatch", "an INSERT without a column list selects a different number of columns than the table has"),
    ("source_table_missing", "the table it reads does not exist in the supplied warehouse schema snapshot"),
    ("qualify_error", "column names could not be resolved"),
    ("opaque_view", "a view whose definition is not loaded, so the tables and columns it reads are not seen"),
    ("unresolved_column", "the column could not be matched to one table the query reads"),
    ("lineage_skipped", "column tracing was cut short by its time limit"),
];

/// A reason code with its plain-language meaning when there is one.
pub fn explain(code: &str) -> String {
    let text = if code.trim().is_empty() {
        "unknown"
    } else {
        code
    };
    let head = text.split(':').next().unwrap_or(text).trim();
    match REASONS.iter().find(|(c, _)| *c == head) {
        Some((c, meaning)) => format!("{c}: {meaning}"),
        None => text.to_string(),
    }
}

/// A column meaning without the project part of its table names, to keep answers small.
pub fn short_meaning(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"col:([^\s(),|]+)").expect("regex"));
    re.replace_all(text, |caps: &regex::Captures| {
        let parts: Vec<&str> = caps[1].split('.').collect();
        let kept = if parts.len() >= 4 {
            &parts[1..]
        } else {
            &parts[..]
        };
        format!("col:{}", kept.join("."))
    })
    .into_owned()
}

/// The last `n` dot-separated parts of a key.
pub fn tail(key: &str, n: usize) -> String {
    let parts: Vec<&str> = key.split('.').collect();
    let start = parts.len().saturating_sub(n);
    parts[start..].join(".")
}

/// The bare table name of a key.
pub fn bare(key: &str) -> String {
    tail(key, 1)
}

/// A path written with `/` on every platform.
pub fn posix(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_known_codes_and_keeps_others() {
        assert!(explain("ambiguous_column").starts_with("ambiguous_column: the column name"));
        assert!(explain("nested_field: payload.x").starts_with("nested_field: reads"));
        assert_eq!(explain("something else"), "something else");
    }

    #[test]
    fn short_meanings_drop_the_project() {
        assert_eq!(
            short_meaning("agg:SUM(col:p.d.t.amount)"),
            "agg:SUM(col:d.t.amount)"
        );
        assert_eq!(short_meaning("col:d.t.x"), "col:d.t.x");
        assert_eq!(tail("p.d.t", 2), "d.t");
        assert_eq!(posix("definitions\\a.sqlx"), "definitions/a.sqlx");
    }
}
