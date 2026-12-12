//! Public text checks on complete Dataform files, without a project or compilation.

use kumosql_checks::{dataform_assertion, violation_sql, CheckOptions};
use kumosql_facts::Fact;
use kumosql_mcp::parsecheck::{check_sql, ParseCheck};

const MODEL: &str = r#"-- Header with an inert ${ref("ignored")}
config { type: "incremental", description: "λ" }
js { const flag = true; }
pre_operations { DELETE FROM ${self()} WHERE FALSE; }
SELECT a.id FROM ${ref("d", "events")} AS a
JOIN ${self()} AS b ON a.id = b.id
${when(flag, "WHERE a.id > 0")}
post_operations { SELECT 1; }"#;

#[test]
fn accepts_main_query_with_opaque_blocks_and_interpolations() {
    for text in [
        MODEL,
        &format!("\u{feff}{}", MODEL.replace('\n', "\r\n")),
        "SELECT * FROM ${self()}",
    ] {
        assert_eq!(check_sql(text), ParseCheck::default());
    }
}

#[test]
fn generated_checks_are_direct_inputs_in_both_formats() {
    let fact = Fact::unique("events").columns(["id"]).build().unwrap();
    let options = CheckOptions::new();
    let plain = violation_sql(&fact, &options).unwrap();
    let assertion = dataform_assertion(&fact, &options).unwrap();
    assert_eq!(check_sql(&plain.standalone()), ParseCheck::default());
    assert_eq!(check_sql(&assertion.source), ParseCheck::default());
}

#[test]
fn diagnostics_use_the_original_file_and_omit_interpolation_contents() {
    let sqlx = "config { type: 'table' }\r\njs { const secret = 3; }\r\nSELECT 'é', ${ref(\n  'private_name')} AS x, )";
    let reason = check_sql(sqlx).unchecked.unwrap();
    assert!(reason.contains("line 4, column 26"), "{reason}");
    assert!(
        !reason.contains("__sqlx") && !reason.contains("private_name"),
        "{reason}"
    );

    let sqlx = "config {}\nSELECT * FROM ${self()} ${when(x, 'WHERE ok')} AND (";
    let reason = check_sql(sqlx).unchecked.unwrap();
    let column = sqlx.lines().last().unwrap().chars().count() + 1;
    assert!(
        reason.contains(&format!("line 2, column {column}")),
        "{reason}"
    );

    let sqlx = "config {}\nSELECT 'λ', ${x} AS a, 'unclosed";
    let reason = check_sql(sqlx).unchecked.unwrap();
    assert!(reason.contains("line 2, column 24"), "{reason}");
}

#[test]
fn comparison_findings_do_not_print_masked_or_embedded_code() {
    let text = "config {}\nSELECT * FROM ${self()}\nWHERE ${private_flag} > 10 IS TRUE";
    let report = check_sql(text);
    let message = report
        .misreads
        .first()
        .or(report.unchecked.as_ref())
        .unwrap();
    assert!(message.contains("line 3, column "), "{message}");
    assert!(
        !message.contains("__sqlx") && !message.contains("private_flag"),
        "{message}"
    );
}

#[test]
fn interpolation_without_a_config_block_uses_source_locations() {
    let report = check_sql("SELECT 1\nWHERE ${private_flag} > 10 IS TRUE");
    let message = &report.misreads[0];
    assert!(message.contains("line 2, column 7 "), "{message}");
    assert!(!message.contains("__sqlx") && !message.contains("private_flag"));
}

#[test]
fn malformed_templates_and_multiple_statements_stay_unchecked() {
    for (sqlx, location) in [
        ("-- model\nconfig { type: 'table'", "line 2, column 8"),
        ("config {}\nSELECT ${unfinished", "line 2, column 8"),
        ("config {name:'é'} SELECT ${oops", "line 1, column 26"),
    ] {
        let reason = check_sql(sqlx).unchecked.unwrap();
        assert!(reason.contains(location), "{reason}");
    }
    assert!(check_sql("config {}\nSELECT 1; SELECT 2")
        .unchecked
        .is_some());
    assert!(check_sql("config {}\njs {}").unchecked.is_some());
}

#[test]
fn plain_sql_literals_and_comments_are_unchanged() {
    for sql in [
        "SELECT '${unfinished' AS text /*\nconfig {\n*/",
        "SELECT '${literal}' AS text, `col_${name}` FROM t -- ${ignored}",
    ] {
        assert_eq!(check_sql(sql), ParseCheck::default());
    }
}
