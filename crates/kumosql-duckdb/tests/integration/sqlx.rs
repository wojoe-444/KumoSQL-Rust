use kumosql_duckdb::{translate, translate_sql, SqlxBindings};
use kumosql_sql::{parse_statement, sqlx::RefTarget};

fn bindings() -> SqlxBindings {
    let mut bindings = SqlxBindings {
        self_table: Some("main.previous".into()),
        ..Default::default()
    };
    for schema in [None, Some("raw".to_string())] {
        bindings.relations.insert(
            RefTarget {
                schema,
                name: "events".into(),
                ..Default::default()
            },
            "db.main.local_events".into(),
        );
    }
    bindings
}

#[test]
fn direct_static_sqlx_matches_the_strict_ast_translation() {
    let body = "SELECT COUNTIF(x > 1) AS n FROM t;";
    let expected = translate(&parse_statement(body).unwrap()).unwrap();
    let sqlx = format!(
        "\u{feff}-- ${{unused}}\r\nconfig {{ type: 'view', tags: ['}}'] }}\r\n\
         /* ${{unused}} */\njs {{ throw Error('never run'); }}\n{body} -- ${{broken"
    );
    assert_eq!(translate_sql(&sqlx).unwrap(), expected);
    assert_eq!(translate_sql(body).unwrap(), expected);
    assert_eq!(
        translate_sql("SELECT __sqlx_count, __sqlx_token_count FROM t").unwrap(),
        "SELECT \"__sqlx_count\", \"__sqlx_token_count\" FROM \"t\""
    );
    assert_eq!(
        translate_sql("config {}\nSELECT '''a\njs { x }\nb'''").unwrap(),
        "SELECT E'a\\njs { x }\\nb'"
    );
    let generated = "config {}\nSELECT GREATEST(x, y) FROM t";
    assert!(translate_sql(generated).is_err());
    assert!(SqlxBindings::default()
        .translate_generated(generated)
        .is_ok());
}

#[test]
fn explicit_bindings_are_quoted_only_in_whole_table_positions() {
    let sqlx = r#"config { type: "incremental", name: "wrong_table" }
js { const ignored = "not evaluated"; }
WITH e AS (SELECT id FROM ${ref("events")})
SELECT e.id FROM e JOIN ${resolve('raw', 'events')} AS r ON e.id = r.id
WHERE e.id NOT IN (SELECT id FROM ${self()})"#;
    assert!(translate_sql(sqlx).is_err());
    let actual = bindings().translate(sqlx).unwrap();
    let expected = translate_sql(
        "WITH e AS (SELECT id FROM db.main.local_events)
         SELECT e.id FROM e JOIN db.main.local_events AS r ON e.id = r.id
         WHERE e.id NOT IN (SELECT id FROM main.previous)",
    )
    .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(bindings().translate_generated(sqlx).unwrap(), expected);
}

#[test]
fn unresolved_or_non_relation_interpolations_never_turn_into_answers() {
    let bindings = bindings();
    for sqlx in [
        r#"config { type: "incremental" }
js { const flag = true; }
SELECT * FROM ${ref("events")}
${when(incremental(), `WHERE id > (SELECT MAX(id) FROM ${self()})`)}"#,
        "SELECT * FROM ${ref('other', 'events')}",
        "SELECT * FROM ${ref('events') + private_value}",
        "SELECT * FROM ${ref('events', private_value)}",
        "SELECT * FROM ${ref(`${private_value}`)}",
        "SELECT * FROM ${self(private_value)}",
        "SELECT * FROM ${private_value}",
        "SELECT * FROM ${ref('events')",
        "SELECT * FROM `${ref('events')}`",
        "SELECT * FROM prefix${ref('events')}",
        "SELECT * FROM ${ref('events')}.suffix",
        "SELECT ${ref('events')} FROM t",
        "SELECT 1 AS ${self()}",
        "SELECT '${ref(\"events\")}'",
        "SELECT '${private_value}'",
        "SELECT 1 # ${private_value}",
        "SELECT * FROM __sqlx_token_000__",
        "SELECT '__SQLX_0123456789abcdef__'",
    ] {
        for err in [bindings.translate(sqlx), bindings.translate_generated(sqlx)] {
            let error = err.expect_err(sqlx);
            assert!(!error.contains("private_value"), "{error}");
        }
    }
}

#[test]
fn refuse_ambiguous_blocks_and_unsafe_or_oversized_bodies() {
    for sqlx in [
        "config { type: 'operations' }\nSELECT 1",
        "config { type: private_value }\nSELECT 1",
        "config {}\nconfig {}\nSELECT 1",
        "js { private_value\nSELECT 1",
        "config {}\npre_operations { DELETE FROM t }\nSELECT 1",
        "SELECT 1\npost_operations { DELETE FROM t }",
        "input 'x' { SELECT 1 }\nSELECT 2",
        "config {}",
        "config {}\nDELETE FROM t",
        "config {}\nSELECT 1; SELECT 2",
        "config {}\nSELECT 1\njs {}\nUNION ALL SELECT 2",
        "config {}\nSELECT 1;\n.shell private_value",
        "config {}\nSELECT * FROM read_csv('private_value')",
        "config {}\nSELECT private_value()",
    ] {
        assert!(!translate_sql(sqlx)
            .expect_err(sqlx)
            .contains("private_value"));
    }
    // A large config/js header does not fail when the extracted SQL body fits the limit.
    let large_header = format!(
        "config {{ type: \"view\", description: \"{}\" }}\nSELECT 1",
        "d".repeat(25_000)
    );
    assert_eq!(translate_sql(&large_header).unwrap(), "SELECT 1");
    // An oversized extracted SQL body is still rejected.
    let large_body = format!(
        "config {{ type: \"view\" }}\nSELECT {}",
        " ".repeat(20_000) + "1"
    );
    assert!(translate_sql(&large_body).is_err());
    // A known standard BigQuery built-in error is forwarded, while custom UDFs are redacted.
    let builtin_err =
        translate_sql("config { type: \"view\" }\nSELECT FORMAT_DATE('%Y', d) FROM t").unwrap_err();
    assert!(builtin_err.contains("FORMAT_DATE"), "{builtin_err}");
    let custom_err =
        translate_sql("config { type: \"view\" }\nSELECT private_udf_marker(x) FROM t")
            .unwrap_err();
    assert!(!custom_err.contains("private_udf_marker"), "{custom_err}");
    assert!(custom_err.contains("unsupported function"), "{custom_err}");
}

#[test]
fn bound_queries_reject_blocks_after_the_body_starts() {
    let bindings = bindings();
    for block in [
        "post_operations { DELETE FROM t }",
        "js { const private_value = 1; }",
        "config { type: 'table' }",
        "input 'x' { SELECT 1 }",
    ] {
        let sql = format!("js {{}}\r\nSELECT id FROM ${{ref('events')}}\r\n{block}");
        for result in [bindings.translate(&sql), bindings.translate_generated(&sql)] {
            assert!(!result.expect_err(block).contains("private_value"));
        }
    }
}

#[test]
fn bindings_cannot_supply_sql_or_be_captured_by_a_cte() {
    let mut bindings = bindings();
    let sqlx = "WITH t AS (SELECT 1) SELECT * FROM ${self()}";
    for bad in [
        "t",
        "a..t",
        "a.b.c.t",
        "a.t; COPY x",
        "a.\n.shell",
        "a.read_csv('x')",
    ] {
        bindings.self_table = Some(bad.into());
        assert!(bindings.translate(sqlx).is_err(), "{bad}");
    }
    bindings.self_table = Some(format!("main.{}", "t".repeat(20_000)));
    assert!(bindings.translate(sqlx).is_err());
}
