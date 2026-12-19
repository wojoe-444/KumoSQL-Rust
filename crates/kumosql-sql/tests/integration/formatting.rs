//! Format every corpus statement: it must succeed, keep its meaning, and be a fixed point.

use kumosql_sql::ast::Statement;
use kumosql_sql::formatting::{
    complexity, format_sql, format_with_diagnostics, CommaPosition, FormatPreferences, IndentUnit,
    KeywordCase,
};
use kumosql_sql::parser::parse_statements;
use kumosql_sql::printer::to_sql_compact;

use super::common;
use common::{PIPES, QUERIES, STATEMENTS};

fn same_meaning(a: &str, b: &str) {
    let left = parse_statements(a).unwrap();
    let right =
        parse_statements(b).unwrap_or_else(|e| panic!("formatted SQL does not parse: {e}\n{b}"));
    assert_eq!(left.len(), right.len());
    for (x, y) in left.iter().zip(&right) {
        assert_eq!(
            to_sql_compact(x).to_uppercase(),
            to_sql_compact(y).to_uppercase(),
            "\n{a}\n---\n{b}"
        );
    }
}

fn check_all(prefs: &FormatPreferences) {
    for sql in QUERIES.iter().chain(PIPES).chain(STATEMENTS) {
        let outcome = format_with_diagnostics(sql, prefs);
        let raw_only = parse_statements(sql)
            .unwrap()
            .iter()
            .all(|s| matches!(s, Statement::Raw(_)));
        if raw_only {
            // statements the parser keeps as text (GRANT, CREATE MODEL) are left exactly as written
            assert_eq!(outcome.sql, *sql);
            assert_eq!(outcome.diagnostics[0].code, "parse_error");
            continue;
        }
        assert!(
            outcome
                .diagnostics
                .iter()
                .all(|d| d.code == "statements_not_formatted"),
            "{sql:?}: {:?}",
            outcome.diagnostics
        );
        let formatted = outcome.sql;
        same_meaning(sql, &formatted);
        let again = format_sql(&formatted, prefs).unwrap();
        assert_eq!(again, formatted, "not idempotent for {sql:?}");
    }
}

#[test]
fn formats_the_corpus_with_defaults() {
    check_all(&FormatPreferences::default());
}

#[test]
fn formats_the_corpus_with_other_preferences() {
    check_all(&FormatPreferences {
        keyword_case: KeywordCase::Lower,
        comma_position: CommaPosition::Leading,
        indent_unit: IndentUnit::Tab,
        max_line_length: 40,
        ..FormatPreferences::default()
    });
    check_all(&FormatPreferences {
        rules: vec!["capitalisation".into()],
        keyword_case: KeywordCase::Capitalise,
        ..FormatPreferences::default()
    });
}

#[test]
fn keeps_every_comment() {
    let sql = "/* lead */\n-- one\nSELECT a, -- after a\n  b /* inline */ FROM t # hash\nWHERE x = 1; -- after statement\n\n-- before second\nSELECT 2;\n";
    let formatted = format_sql(sql, &FormatPreferences::default()).unwrap();
    for comment in [
        "/* lead */",
        "-- one",
        "-- after a",
        "/* inline */",
        "# hash",
        "-- after statement",
        "-- before second",
    ] {
        assert!(formatted.contains(comment), "lost {comment}:\n{formatted}");
    }
    assert!(formatted.ends_with("SELECT 2;\n"), "{formatted:?}");
    assert_eq!(
        format_sql(&formatted, &FormatPreferences::default()).unwrap(),
        formatted
    );
}

#[test]
fn keeps_quoted_names_and_strings_exactly() {
    let sql = "select `My-Proj.DS.Tbl`.`Col`, 'MiXeD', r'\\d+', myUdf(x), `p.d.Fn`(y), safe.divide(a, b) from `My-Proj.DS.Tbl`";
    let formatted = format_sql(sql, &FormatPreferences::default()).unwrap();
    for exact in [
        "`My-Proj.DS.Tbl`.`Col`",
        "'MiXeD'",
        "r'\\d+'",
        "myUdf(x)",
        "`p.d.Fn`(y)",
        "safe.divide(a, b)",
    ] {
        assert!(formatted.contains(exact), "changed {exact}:\n{formatted}");
    }
}

#[test]
fn created_functions_keep_their_case() {
    let sql = "create temp function lower(x string) as (x); select lower('A')";
    let formatted = format_sql(sql, &FormatPreferences::default()).unwrap();
    assert!(formatted.contains("SELECT lower('A')"), "{formatted}");
}

#[test]
fn complexity_of_the_corpus() {
    for sql in QUERIES.iter().chain(PIPES) {
        let c = complexity(sql).unwrap_or_else(|e| panic!("{sql:?}: {e}"));
        assert!(c.score >= 0.0);
    }
    let deep = complexity("SELECT * FROM (SELECT * FROM (SELECT * FROM (SELECT 1)))").unwrap();
    assert_eq!(deep.metrics.max_nesting, 3);
    assert_eq!(deep.metrics.subqueries, 3);
    assert_eq!(deep.score, 15.0);
}

#[test]
fn sqlx_formats_only_sql_between_blocks() {
    let header = concat!(
        "config { type: 'incremental', tags: [ 'a' ] }\r\n",
        "  js { const label = `${1 + 2}`; /* } */ }\r\n",
        "pre_operations { select 1 from ${self()} }\r\n\r\n",
    );
    let footer = concat!(
        "\r\npost_operations { select  2 }\r\n",
        "input \"raw\" { select  3 as id }\r\n",
    );
    let sql = format!("{header}select a,b from ${{ref('raw')}} where a>1{footer}");
    let outcome = format_with_diagnostics(&sql, &FormatPreferences::default());
    assert!(
        outcome.changed && outcome.diagnostics.is_empty(),
        "{outcome:?}"
    );
    assert!(outcome.sql.starts_with(header));
    assert!(outcome.sql.ends_with(footer));
    assert!(outcome.sql.contains("SELECT"));
    assert!(outcome.sql.contains("${ref('raw')}"));
    assert_eq!(
        format_sql(&outcome.sql, &FormatPreferences::default()).unwrap(),
        outcome.sql
    );
}

#[test]
fn sqlx_restores_expressions_verbatim_and_is_a_fixed_point() {
    let cases = [
        "select * from ${ref('raw')} ${when(incremental(), `WHERE n > (SELECT MAX(n) FROM ${self()})`)}",
        "select a,b from ${self()} where a>1 ${when(flag, 'AND b > 2')}",
        "select a from ${ref('raw')} where ${when(flag, 'a > 1 AND')} a<10",
        "select ${x},${x},'__sqlx_token_000__', '${label}' from `${ref('src')}`",
        "select   ${items.map(x => ({k: `${x + `${suffix}`}` /* } */})).length} as n",
        "select ${value // }\n + 2} as n from ${ref('src')}",
        "select ${opts.where || /[}]/.test(tag)} as n from ${ref('where')}",
        "select ${`first\njs { inside template }\nlast`} as n from ${self()}",
        "select x, -- ${comment}\n y /* ${ignored} */ from ${ref('src')}; select ${value} as z;",
        "select a,b from ${ref('src')}\njs { const x = 1; }\nselect c,d from ${self()}",
    ];
    for prefs in [
        FormatPreferences::default(),
        FormatPreferences {
            keyword_case: KeywordCase::Lower,
            comma_position: CommaPosition::Leading,
            max_line_length: 40,
            ..Default::default()
        },
    ] {
        for sql in cases {
            let first = format_with_diagnostics(sql, &prefs);
            assert!(first.changed && first.diagnostics.is_empty(), "{first:?}");
            assert_eq!(format_sql(&first.sql, &prefs).unwrap(), first.sql);
            let expressions = |text: &str| {
                kumosql_sql::mask_sqlx(text)
                    .unwrap()
                    .restorations
                    .into_iter()
                    .map(|r| r.original)
                    .collect::<Vec<_>>()
            };
            assert_eq!(expressions(sql), expressions(&first.sql));
            assert_eq!(sql.matches('`').count(), first.sql.matches('`').count());
            assert!(complexity(sql).is_ok(), "{sql}");
        }
    }
}

#[test]
fn sqlx_complexity_combines_queries_and_ignores_block_bodies() {
    let sql = "config {}\nselect a from ${ref('a')} join ${ref('b')} using (id)\n\
               post_operations { select a from x join y using (id) }\n\
               select * from (select ${value} as a)";
    let score = complexity(sql).unwrap();
    assert_eq!(score.metrics.lines, 2);
    assert_eq!(score.metrics.joins, 1);
    assert_eq!(score.metrics.subqueries, 1);
    assert_eq!(score.metrics.max_nesting, 1);
    assert_eq!(score.score, 7.0);
    for source in [
        "config { type: 'declaration' }\njs { const n = 2; }\n",
        "config {}\n-- generated\n${buildQuery({ limit: 3 })};",
    ] {
        assert_eq!(complexity(source).unwrap().score, 0.0);
        assert_eq!(
            format_sql(source, &FormatPreferences::default()).unwrap(),
            source
        );
    }
}

#[test]
fn malformed_sqlx_keeps_the_entire_source() {
    for sql in [
        "config { type: 'view'\nselect 1",
        "select 1\njs {}\nselect ${ref('a')",
    ] {
        let outcome = format_with_diagnostics(sql, &FormatPreferences::default());
        assert_eq!(outcome.sql, sql);
        assert!(!outcome.changed);
        assert_eq!(outcome.diagnostics[0].code, "sqlx_parse_error");
        assert!(complexity(sql).is_err());
    }
}
