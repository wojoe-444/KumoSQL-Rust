//! Parse and format GoogleSQL with `kumosql` built for the `parser` and `formatter` profiles
//! (`default-features = false`). Only `kumosql::core` and `kumosql::sql` exist in this build.

use kumosql::sql::{format_sql, parse_statement, to_sql, tokenize, FormatPreferences};

/// Parse `sql`, print it back canonically, and format it with the default preferences.
fn canonical_and_formatted(sql: &str) -> Result<(String, String), kumosql::sql::SqlError> {
    let statement = parse_statement(sql)?;
    let formatted = format_sql(sql, &FormatPreferences::default())?;
    Ok((to_sql(&statement), formatted))
}

fn main() {
    let sql = "select a, count(*) as n from `p.d.t` where b > 1 group by a";
    let (canonical, formatted) = canonical_and_formatted(sql).expect("the example parses");
    let tokens = tokenize(sql).expect("the example tokenizes").len();
    println!("tokens: {tokens}");
    println!("canonical: {canonical}");
    println!("formatted:\n{formatted}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_formats() {
        let sql = "select a, count(*) as n from `p.d.t` where b > 1 group by a";
        let (canonical, formatted) = canonical_and_formatted(sql).unwrap();
        // The canonical text parses back to the same tree.
        assert_eq!(
            parse_statement(&canonical).unwrap(),
            parse_statement(sql).unwrap()
        );
        assert!(formatted.contains("GROUP BY"), "{formatted}");
    }

    #[test]
    fn syntax_errors_are_errors() {
        assert!(canonical_and_formatted("select from where").is_err());
    }
}
