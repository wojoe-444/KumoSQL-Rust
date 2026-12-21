use kumosql_pipeline::to_sqlx::convert;
use kumosql_sql::parse_sqlx_config;

#[test]
fn expression_from_is_not_a_relation() {
    let input = "CREATE TABLE ds.dt AS SELECT 1; CREATE VIEW ds.v AS SELECT EXTRACT(YEAR FROM ds.dt) AS yr, x IS DISTINCT FROM ds.dt AS diff FROM raw.ds AS ds";
    let result = convert(input).unwrap();
    assert!(!result.files[1].contents.contains("${ref("));
}

#[test]
fn large_workbook_keeps_every_model_and_write_in_order() {
    let mut workbook = String::new();
    for index in 0..1000 {
        workbook.push_str(&format!("CREATE OR REPLACE TABLE `p.d.t{index}` AS SELECT ';' AS s, {index} AS id;\nINSERT INTO `p.d.t{index}` VALUES (';', {index});\n"));
    }
    let result = convert(&workbook).unwrap();
    assert_eq!(result.files.len(), 2000);
    for (index, pair) in result.files.as_chunks::<2>().0.iter().enumerate() {
        assert!(pair[0].contents.starts_with("config {\n  type: \"table\""));
        assert!(pair[0].contents.contains(&format!("name: \"t{index}\"")));
        assert!(pair[1]
            .contents
            .contains(&format!("INSERT INTO `p.d.t{index}`")));
        assert!(pair[1].contents.contains("dependencyTargets:"));
    }
    workbook.push_str("CREATE TABLE p.d.t0 AS SELECT 0");
    assert!(convert(&workbook).is_err());
}

#[test]
fn partial_and_unicode_inputs_never_panic_or_emit_unconfigured_files() {
    for example in [
        "CREATE TABLE `ds.caf\u{e9}` OPTIONS(labels=[('key','val')]) AS SELECT ';'",
        "CREATE VIEW d.v AS SELECT * FROM `a.b` JOIN d.c USING (k)",
        "{\"cells\":[{\"query\":\"SELECT 1\"}]}",
    ] {
        for (end, _) in example.char_indices() {
            if let Ok(result) = convert(&example[..end]) {
                assert!(result
                    .files
                    .iter()
                    .all(|file| file.contents.starts_with("config {")));
            }
        }
    }
}

#[test]
fn ctas_has_a_complete_config_and_only_the_query_in_the_body() {
    let result = convert("CREATE TABLE `my-p.d.sales` PARTITION BY dt CLUSTER BY id OPTIONS(description='sales') AS SELECT CURRENT_DATE() dt, 1 id;").unwrap();
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.warnings.len(), 1);
    assert_eq!(
        result.files[0].contents,
        r#"config {
  type: "table",
  name: "sales",
  schema: "d",
  database: "my-p",
  description: "sales",
  bigquery: { partitionBy: "dt", clusterBy: ["id"] }
}

SELECT CURRENT_DATE() dt, 1 id
"#
    );
}

#[test]
fn workbook_keeps_order_and_resolves_only_local_relations() {
    let input = r#"{"cells":["CREATE OR REPLACE TABLE ds.a AS SELECT 1 id; CREATE VIEW ds.b AS SELECT 'ds.a;' s, id FROM `ds.a`", "INSERT INTO ds.a SELECT 2; UPDATE ds.a SET id=3 WHERE TRUE; MERGE ds.a USING ds.b ON FALSE WHEN NOT MATCHED THEN INSERT (id) VALUES (4); CALL ds.refresh();"]}"#;
    let result = convert(input).unwrap();
    assert_eq!(result, convert(input).unwrap());
    assert_eq!(result.files.len(), 6);
    assert!(result.files[1]
        .contents
        .contains(r#"SELECT 'ds.a;' s, id FROM ${ref("ds", "a")}"#));
    for (index, file) in result.files.iter().enumerate() {
        let (config, body) = file.contents.split_once("\n\n").unwrap();
        assert!(config.starts_with("config {"));
        let parsed = parse_sqlx_config(config).unwrap();
        assert_eq!(parsed.dependencies.len(), usize::from(index != 0));
        assert!(body.starts_with(["SELECT", "SELECT", "INSERT", "UPDATE", "MERGE", "CALL"][index]));
    }
}

#[test]
fn shared_state_and_self_reads_are_not_rebuilt_as_models() {
    for input in [
        "BEGIN TRANSACTION; UPDATE d.a SET id=1 WHERE TRUE; COMMIT TRANSACTION;",
        "CREATE TEMP TABLE a AS SELECT 1; SELECT * FROM a;",
        "CREATE OR REPLACE TABLE d.a AS SELECT * FROM d.a;",
    ] {
        let result = convert(input).unwrap();
        assert_eq!(result.files.len(), 1);
        assert!(result.files[0].contents.contains("type: \"operations\""));
        assert!(result.files[0]
            .contents
            .contains(input.trim_end_matches(';')));
        assert!(!result.warnings.is_empty());
    }
    let workbook = r#"{"cells":["DECLARE counter INT64 DEFAULT 3", "CREATE TABLE d.t AS SELECT counter AS n"]}"#;
    assert_eq!(convert(workbook).unwrap().files.len(), 1);
}

#[test]
fn errors_are_atomic_and_do_not_echo_sql() {
    for input in [
        "CREATE TABLE d.t AS SELECT 'secret'; CREATE TABLE d.t AS SELECT 2",
        "SELECT '${secret}'",
        "SELECT 1; js { secret }",
        "SELECT 'secret",
        "-- secret",
    ] {
        assert!(!convert(input).unwrap_err().contains("secret"));
    }
}

#[test]
fn truncate_job_becomes_a_table_but_append_is_not_guessed() {
    let input = r#"{"configuration":{"query":{"query":"SELECT 1 AS n","destinationTable":{"projectId":"proj","datasetId":"ds","tableId":"out"},"writeDisposition":"WRITE_TRUNCATE"}}}"#;
    let result = convert(input).unwrap();
    assert!(result.files[0].contents.contains("type: \"table\""));
    assert!(result.files[0].contents.contains("name: \"out\""));
    assert!(convert(&input.replace("WRITE_TRUNCATE", "WRITE_APPEND")).is_err());
}

#[test]
fn dash_banner_comments_are_not_separators() {
    for banner in [
        "-- ---------------",
        "--------------------",
        "-- text ---",
        "  -- ----  ",
        "/* --- */",
        "----",
    ] {
        let input = format!("{banner}\nCREATE TABLE ds.t AS SELECT 1 AS id");
        let result = convert(&input).unwrap_or_else(|err| panic!("{banner:?}: {err}"));
        assert_eq!(result.files.len(), 1);
    }
    // The banner ending a statement line is a comment too.
    assert!(convert("CREATE TABLE ds.t AS SELECT 1 AS id -- ---").is_ok());
    assert!(convert("INSERT INTO ds.t VALUES (1) ---").is_ok());
}

#[test]
fn a_bare_separator_line_is_still_rejected() {
    for input in [
        "CREATE TABLE ds.t AS SELECT 1;\n---\nCREATE TABLE ds.u AS SELECT 2",
        "---\nSELECT 1",
        "SELECT 1;\n   ---   \nSELECT 2",
    ] {
        let err = convert(input).unwrap_err();
        assert!(err.contains("reserved SQLX syntax"), "{input:?}: {err}");
    }
}

#[test]
fn dashes_inside_strings_and_block_comments_are_accepted() {
    for input in [
        "CREATE TABLE ds.t AS SELECT '---' AS marker",
        "CREATE TABLE ds.t AS SELECT \"\"\"x\n---\"\"\" AS marker",
        "/*\n---\n*/\nCREATE TABLE ds.t AS SELECT 1 AS id",
    ] {
        assert!(convert(input).is_ok(), "{input:?}");
    }
}

#[test]
fn leading_comments_follow_the_config_block_and_stay_in_order() {
    let result = convert(
        "-- Header line one\n-- ------------\n/* block */\nCREATE OR REPLACE TABLE ds.t AS SELECT 1 AS id; -- trailing note\n\n-- second header\nCREATE VIEW ds.v AS SELECT id FROM ds.t",
    )
    .unwrap();
    assert_eq!(result.files.len(), 2);
    assert_eq!(
        result.files[0].contents,
        "config {\n  type: \"table\",\n  name: \"t\",\n  schema: \"ds\"\n}\n\n-- Header line one\n-- ------------\n/* block */\nSELECT 1 AS id\n"
    );
    assert!(result.files[1]
        .contents
        .contains("}\n\n-- trailing note\n\n-- second header\nSELECT id FROM"));
    for file in &result.files {
        assert!(file.contents.starts_with("config {"));
    }
    // Comment preservation is deterministic.
    let again = convert(
        "-- Header line one\n-- ------------\n/* block */\nCREATE OR REPLACE TABLE ds.t AS SELECT 1 AS id; -- trailing note\n\n-- second header\nCREATE VIEW ds.v AS SELECT id FROM ds.t",
    )
    .unwrap();
    assert_eq!(result, again);
}

#[test]
fn statements_without_header_comments_are_unchanged() {
    let result = convert("CREATE TABLE ds.t AS SELECT 1 AS id").unwrap();
    assert!(result.files[0].contents.contains("}\n\nSELECT 1 AS id\n"));
}

#[test]
fn interpolation_marks_in_comments_do_not_block_conversion_or_reach_dataform() {
    let input = "-- header ${name}\nCREATE TABLE ds.a AS SELECT 1 AS id; # total is ${total}\nCREATE VIEW ds.b AS SELECT id /* was ${old} */ FROM ds.a -- see ${docs}\nWHERE id > 0\n";
    let result = convert(input).unwrap();
    let all: String = result.files.iter().map(|f| f.contents.as_str()).collect();
    // The only interpolation left is the one the converter wrote.
    assert_eq!(all.matches("${").count(), 1, "{all}");
    assert!(all.contains("${ref(\"ds\", \"a\")}"), "{all}");
    for kept in [
        "-- header $ {name}",
        "# total is $ {total}",
        "/* was $ {old} */",
        "-- see $ {docs}",
    ] {
        assert!(all.contains(kept), "{kept}: {all}");
    }
    assert!(
        result.warnings.iter().any(|w| w.contains("$ {")),
        "{:?}",
        result.warnings
    );
    // nothing to rewrite, nothing to report
    assert!(convert("SELECT 1 -- ${x").unwrap().files[0]
        .contents
        .contains("-- $ {x"));
    assert!(convert("SELECT 1 -- x").unwrap().warnings.is_empty());
}

#[test]
fn interpolation_marks_outside_comments_are_still_refused() {
    for input in [
        "SELECT '-- ${x}' AS s",
        "SELECT '# ${x}' AS s",
        "SELECT \"/* ${x} */\" AS s",
        "SELECT `-- ${x}` FROM t",
        "SELECT '''\n-- ${x}\n''' AS s",
        "SELECT ${x} -- ${y}",
    ] {
        let error = convert(input).unwrap_err();
        assert!(error.contains("reserved SQLX syntax"), "{input}: {error}");
    }
}
