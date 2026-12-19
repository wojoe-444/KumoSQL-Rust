//! Script splitting and data-flow analysis.

use kumosql_sql::printer::query_to_sql_compact;
use kumosql_sql::scripts::*;

fn names(tables: &[kumosql_sql::TableName]) -> Vec<String> {
    let mut out: Vec<String> = tables.iter().map(|t| t.dotted()).collect();
    out.sort();
    out
}

fn write_of<'a>(analysis: &'a ScriptAnalysis, table: &str) -> &'a ScriptWrite {
    analysis
        .writes
        .iter()
        .find(|w| w.table.dotted() == table)
        .unwrap_or_else(|| panic!("no write of {table}: {:?}", analysis.writes))
}

#[test]
fn script_values_require_a_complete_literal() {
    for text in [
        "'é",
        "r\"🦀",
        "'''🙂",
        "'''λ中",
        "\"x",
        "'trailing\\'",
        "r'x\\'",
        "'x\n",
    ] {
        let tokens = lex(text);
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokKind::String);
        assert_eq!(string_value(&tokens[0].text), None);
    }
    assert_eq!(string_value("'a' 'b'"), None);
    assert_eq!(string_value("'λ'").as_deref(), Some("λ"));
    assert_eq!(string_value("'''🙂\n'''").as_deref(), Some("🙂\n"));
}

#[test]
fn truncated_headers_stop_at_eof() {
    for text in [
        "IF x",
        "IF x THEN SELECT 1; ELSEIF y",
        "WHILE (ready)",
        "FOR r IN (SELECT 1)",
        "CASE x WHEN y",
        "BEGIN SELECT 1; EXCEPTION WHEN ERROR",
        "CREATE PROCEDURE p() BEGIN EXCEPTION WHEN ERROR",
        "REPEAT SELECT 1; UNTIL x",
    ] {
        let tree = script_tree(text);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].end, text.len());
        let parts = split_script(text);
        assert_eq!(parts.len(), usize::from(text.contains("SELECT 1;")));
        if let Some(stmt) = parts.first() {
            assert_eq!(stmt.text, "SELECT 1");
        }
    }
}

#[test]
fn splits_without_breaking_strings_comments_or_blocks() {
    let text = "SELECT ';' AS a, \"x;y\", `p;q`, r'''a;b''' -- c;d\nFROM t; /* e;f */\n\
                BEGIN\n  SELECT CASE WHEN x THEN 1 END;\n  IF a THEN SELECT 2; ELSE SELECT 3; END IF;\nEND;\n\
                # comment; here\nSELECT 4";
    let parts = split_script(text);
    let texts: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts.len(), 5, "{texts:?}");
    assert!(texts[0].starts_with("SELECT ';'") && texts[0].ends_with("FROM t"));
    assert_eq!(texts[1], "SELECT CASE WHEN x THEN 1 END");
    assert_eq!(texts[2], "SELECT 2");
    assert_eq!(texts[3], "SELECT 3");
    assert_eq!(texts[4], "SELECT 4");
    assert_eq!(parts[0].line, 1);
    assert_eq!(parts[1].line, 4);
    assert!(!parts[1].conditional);
    assert!(parts[2].conditional && parts[3].conditional);
    assert_eq!(parts[4].line, 8);
}

#[test]
fn splits_loops_and_procedures() {
    let text = "CREATE PROCEDURE d.p(IN a INT64) BEGIN SELECT a; INSERT INTO t VALUES (a); END;\n\
                WHILE i < 3 DO SET i = i + 1; END WHILE;\n\
                lbl: LOOP LEAVE lbl; END LOOP lbl;\n\
                REPEAT SET i = i - 1; UNTIL i = 0 END REPEAT;\n\
                FOR r IN (SELECT x FROM t) DO SELECT r.x; END FOR;\n\
                CASE v WHEN 1 THEN SELECT 1; ELSE SELECT 2; END CASE;\n\
                SELECT IF(a, 1, 2)";
    let parts = split_script(text);
    let texts: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "SELECT a",
            "INSERT INTO t VALUES (a)",
            "SET i = i + 1",
            "LEAVE lbl",
            "SET i = i - 1",
            "SELECT r.x",
            "SELECT 1",
            "SELECT 2",
            "SELECT IF(a, 1, 2)"
        ]
    );
    assert_eq!(parts[0].in_procedure, "d.p");
    assert!(parts[2].conditional && parts[5].conditional);
    assert!(!parts[8].conditional);
    assert!(has_blocks(text));
    assert!(!has_blocks("SELECT 1; SELECT 2"));
    assert_eq!(
        split_statements("SELECT 1;;SELECT 2;"),
        vec!["SELECT 1", "SELECT 2"]
    );
}

#[test]
fn skeleton_and_column_words() {
    let skeleton = script_skeleton("DECLARE x INT64; IF x > 0 THEN SELECT a FROM t; END IF;");
    assert_eq!(
        skeleton,
        vec![
            "DECLARE",
            "X",
            "INT64",
            ";",
            "IF",
            "X",
            ">",
            "0",
            "THEN",
            "<statement>",
            ";",
            "END",
            "IF",
            ";"
        ]
    );
    assert!(column_words("SELECT * FROM t").is_none());
    let words = column_words("SELECT a, `t.b` FROM t").unwrap();
    assert!(words.contains("a") && words.contains("b"));
    assert!(is_rewriteable(
        "  -- note\nWITH x AS (SELECT 1) SELECT * FROM x"
    ));
    assert!(!is_rewriteable("SET x = 1"));
    assert_eq!(string_value("'a\\nb'").as_deref(), Some("a\nb"));
    assert_eq!(string_value("r'a\\nb'").as_deref(), Some("a\\nb"));
    assert_eq!(string_value("b'x'"), None);
}

#[test]
fn token_reads_for_unparseable_statements() {
    let (reads, writes) = token_reads(
        "WITH c AS (SELECT * FROM real_src) INSERT INTO d.out SELECT EXTRACT(DAY FROM ts) FROM c, d.other o JOIN d.third USING (k)",
    );
    assert_eq!(names(&reads), vec!["d.other", "d.third", "real_src"]);
    assert_eq!(names(&writes), vec!["d.out"]);
    let (reads, writes) = token_reads("CREATE OR REPLACE TABLE d.copy CLONE d.orig");
    assert_eq!(names(&reads), vec!["d.orig"]);
    assert_eq!(names(&writes), vec!["d.copy"]);
}

#[test]
fn follows_temporary_tables_to_real_sources() {
    let a = analyse_script(
        "CREATE TEMP TABLE staged AS SELECT id, v FROM `p.d.src` WHERE v > 0;\n\
         CREATE TEMP TABLE joined AS SELECT s.id, s.v, l.name FROM staged s JOIN `p.d.lookup` l USING (id);\n\
         CREATE OR REPLACE TABLE `p.d.out` AS SELECT id, name, SUM(v) AS total FROM joined GROUP BY id, name;",
    );
    assert_eq!(a.counts()[&Disposition::Kept], 3);
    let w = write_of(&a, "p.d.out");
    assert_eq!(names(&w.sources), vec!["p.d.lookup", "p.d.src"]);
    assert!(!w.conditional);
    assert_eq!(a.temp_names.len(), 2);
    assert!(
        a.statements.iter().all(|s| s.traced),
        "every statement feeds the output"
    );
    let spliced = a.final_query_with_temps().unwrap();
    let sql = query_to_sql_compact(&spliced);
    assert!(
        sql.starts_with("WITH staged AS (SELECT id, v FROM `p.d.src`"),
        "{sql}"
    );
    assert!(
        sql.contains("joined AS (SELECT s.id, s.v, l.name FROM staged AS s"),
        "{sql}"
    );
    assert_eq!(a.final_target().unwrap().dotted(), "p.d.out");
    let report = a.report().to_string();
    assert!(
        !report.contains("p.d.src") && !report.contains("SELECT"),
        "report must not echo SQL: {report}"
    );
    assert!(a.summary().starts_with("script of 3 statements: 3 kept"));
}

#[test]
fn versions_a_temporary_table_changed_by_insert() {
    let a = analyse_script(
        "CREATE TEMP TABLE t (id INT64, v STRING);\n\
         INSERT INTO t (id, v) SELECT id, v FROM d.a;\n\
         INSERT INTO t SELECT id, v FROM d.b;\n\
         SELECT * FROM t;",
    );
    let spliced = query_to_sql_compact(&a.final_query_with_temps().unwrap());
    assert!(spliced.contains("UNION ALL"), "{spliced}");
    assert!(
        spliced.contains("d.a") && spliced.contains("d.b"),
        "{spliced}"
    );
    assert!(a.opaque_temps.is_empty());
}

/// The columns of the last temporary table version the final query reads, and the spliced SQL.
fn last_temp(a: &ScriptAnalysis) -> (Option<Vec<String>>, String) {
    let spliced = a.final_query_with_temps().unwrap();
    let columns = spliced
        .with
        .as_ref()
        .and_then(|w| w.ctes.last())
        .and_then(|c| c.query.output_names());
    (columns, query_to_sql_compact(&spliced))
}

#[test]
fn alter_table_changes_the_columns_of_a_temporary_table() {
    let a = analyse_script(
        "CREATE TEMP TABLE t AS SELECT id, v, w FROM d.a;\n\
         ALTER TABLE t ADD COLUMN x STRING, DROP COLUMN w, RENAME COLUMN v TO v2;\n\
         ALTER TABLE t ADD COLUMN IF NOT EXISTS id INT64;\n\
         SELECT * FROM t;",
    );
    let (columns, sql) = last_temp(&a);
    assert_eq!(
        columns,
        Some(vec!["id".to_string(), "v2".to_string(), "x".to_string()]),
        "{sql}"
    );
    assert!(sql.contains("v AS v2") && !sql.contains("w AS"), "{sql}");
}

#[test]
fn alter_table_of_a_temporary_table_with_unknown_columns() {
    let a = analyse_script(
        "CREATE TEMP TABLE t AS SELECT * FROM d.a;\n\
         ALTER TABLE t ADD COLUMN x STRING, RENAME COLUMN v TO v2, RENAME COLUMN x TO x2, DROP COLUMN w;\n\
         ALTER TABLE t ADD COLUMN y INT64, DROP COLUMN y;\n\
         SELECT * FROM t;",
    );
    let (columns, sql) = last_temp(&a);
    assert_eq!(columns, None, "{sql}");
    assert!(a.opaque_temps.is_empty(), "{:?}", a.opaque_temps);
    assert!(
        sql.contains("EXCEPT (v, w)") && sql.contains("v AS v2") && sql.contains("AS x2"),
        "{sql}"
    );
    assert!(
        !sql.contains("EXCEPT (y)") && !sql.contains("AS y"),
        "{sql}"
    );
}

#[test]
fn variables_carry_their_sources() {
    let a = analyse_script(
        "DECLARE cutoff DATE DEFAULT (SELECT MAX(d) FROM d.watermark);\n\
         SET cutoff = DATE_SUB(cutoff, INTERVAL 1 DAY);\n\
         CREATE OR REPLACE TABLE d.out AS SELECT * FROM d.events WHERE day > cutoff;",
    );
    let w = write_of(&a, "d.out");
    assert_eq!(names(&w.sources), vec!["d.events", "d.watermark"]);
    assert!(a.variable_reads.contains_key("d.watermark"));
    assert_eq!(a.statements[0].disposition, Disposition::Ignored);
}

#[test]
fn merge_writes_target_from_source() {
    let a = analyse_script(
        "MERGE d.target t USING (SELECT * FROM d.updates WHERE ok) s ON t.id = s.id\n\
         WHEN MATCHED THEN UPDATE SET v = s.v\n\
         WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v)\n\
         WHEN NOT MATCHED BY SOURCE THEN DELETE",
    );
    let w = write_of(&a, "d.target");
    assert_eq!(names(&w.sources), vec!["d.updates"]);
    assert_eq!(w.kind, "merge");
    let q = query_to_sql_compact(a.final_query().unwrap());
    assert!(q.contains("UNION ALL"), "{q}");
    assert!(q.contains("s.v AS v"), "{q}");
    // the INSERT arm cannot see the target: its bare names read the source
    let only_deletes =
        analyse_script("MERGE d.t USING d.s ON d.t.k = d.s.k WHEN MATCHED THEN DELETE");
    assert!(only_deletes.statements[0].complete);
}

#[test]
fn merge_query_shapes() {
    let statement = kumosql_sql::parse_statement(
        "MERGE d.t AS t USING d.s AS s ON t.k = s.k WHEN NOT MATCHED THEN INSERT ROW WHEN MATCHED THEN UPDATE SET x = s.x",
    )
    .unwrap();
    let kumosql_sql::Statement::Merge(m) = statement else {
        panic!()
    };
    let q = query_to_sql_compact(&merge_query(&m).unwrap());
    assert!(q.contains("s.*"), "{q}");
    assert!(q.contains("UNION ALL BY NAME"), "{q}");
    let insert =
        kumosql_sql::parse_statement("INSERT INTO d.t (a, b) VALUES (1, 'x'), (2, 'y')").unwrap();
    let kumosql_sql::Statement::Insert(i) = insert else {
        panic!()
    };
    let q = query_to_sql_compact(&insert_values_query(&i).unwrap());
    assert_eq!(
        q,
        "SELECT 1 AS a, 'x' AS b UNION ALL SELECT 2 AS a, 'y' AS b"
    );
}

#[test]
fn branches_and_loops_are_possible_edges() {
    let a = analyse_script(
        "DECLARE n INT64 DEFAULT 0;\n\
         IF (SELECT COUNT(*) FROM d.flags) > 0 THEN\n\
           INSERT INTO d.out SELECT * FROM d.a;\n\
         ELSE\n\
           INSERT INTO d.out SELECT * FROM d.b;\n\
         END IF;\n\
         WHILE n < 3 DO\n\
           SET n = (SELECT MAX(x) FROM d.counter);\n\
         END WHILE;",
    );
    let outs: Vec<&ScriptWrite> = a
        .writes
        .iter()
        .filter(|w| w.table.dotted() == "d.out")
        .collect();
    assert_eq!(outs.len(), 2);
    assert!(outs.iter().all(|w| w.conditional));
    // the IF condition decides whether either runs: it feeds both writes
    assert!(outs
        .iter()
        .all(|w| w.sources.iter().any(|t| t.dotted() == "d.flags")));
    assert!(a.variable_reads.contains_key("d.counter"));
    assert!(a.statements.iter().any(|s| s.kind == "while"));
    assert_eq!(a.unknown().len(), 0);
}

#[test]
fn unknown_is_never_guessed() {
    let a = analyse_script(
        "EXECUTE IMMEDIATE CONCAT('SELECT * FROM ', tbl);\nCALL d.not_defined(1);\nFROBNICATE everything;",
    );
    let kinds: Vec<(&str, Disposition)> = a
        .statements
        .iter()
        .map(|s| (s.kind.as_str(), s.disposition))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("execute_immediate", Disposition::Unknown),
            ("call", Disposition::Unknown),
            ("other", Disposition::Unknown)
        ]
    );
    assert!(a.final_query().is_none());
}

#[test]
fn literal_execute_immediate_and_procedures_are_expanded() {
    let a = analyse_script(
        "CREATE OR REPLACE PROCEDURE d.load(IN src_day DATE, OUT n INT64)\n\
         BEGIN\n\
           INSERT INTO d.daily SELECT * FROM d.raw WHERE day = src_day;\n\
           SET n = (SELECT COUNT(*) FROM d.daily);\n\
         END;\n\
         DECLARE c INT64;\n\
         CALL d.load(CURRENT_DATE(), c);\n\
         EXECUTE IMMEDIATE 'INSERT INTO d.log SELECT * FROM d.audit WHERE n > ?' USING c;",
    );
    let daily = write_of(&a, "d.daily");
    assert_eq!(names(&daily.sources), vec!["d.raw"]);
    let log = write_of(&a, "d.log");
    assert!(names(&log.sources).contains(&"d.audit".to_string()));
    // the OUT argument carried d.daily into c, which the dynamic statement reads through USING
    assert!(
        names(&log.sources).contains(&"d.daily".to_string()),
        "{:?}",
        log.sources
    );
    assert!(a.statements.iter().any(|s| s.nested == "procedure"));
    assert!(a.statements.iter().any(|s| s.nested == "execute_immediate"));
    assert_eq!(a.procedure_reports.len(), 1);
}

#[test]
fn rollback_and_drop_temporary_tables() {
    let a = analyse_script(
        "CREATE TEMP TABLE t AS SELECT * FROM d.a;\n\
         BEGIN TRANSACTION;\n\
         INSERT INTO t SELECT * FROM d.b;\n\
         ROLLBACK TRANSACTION;\n\
         CREATE TABLE d.out AS SELECT * FROM t;",
    );
    let w = write_of(&a, "d.out");
    assert_eq!(
        names(&w.sources),
        vec!["d.a"],
        "the rolled-back insert does not feed d.out"
    );
    let a = analyse_script(
        "CREATE TEMP TABLE t AS SELECT 1 AS x; DROP TABLE t; CREATE TABLE d.o AS SELECT * FROM t;",
    );
    let w = write_of(&a, "d.o");
    assert_eq!(
        names(&w.sources),
        vec!["t"],
        "after DROP the name is no longer the temporary table"
    );
}

#[test]
fn default_dataset_qualifies_later_names() {
    let a = analyse_script("SET @@dataset_id = 'analytics';\nCREATE TABLE out AS SELECT * FROM src JOIN other.t USING (k);");
    let w = write_of(&a, "analytics.out");
    assert_eq!(names(&w.sources), vec!["analytics.src", "other.t"]);
    let a = analyse_script("IF x THEN SET @@dataset_id = 'a'; END IF;");
    assert!(a.unknown().iter().any(|s| s.kind == "set"));

    let a = analyse_script(
        "SET @@dataset_id = 'analytics'; CREATE TABLE out COPY src; DROP TABLE src;",
    );
    assert_eq!(
        names(&write_of(&a, "analytics.out").sources),
        ["analytics.src"]
    );
    assert_eq!(write_of(&a, "analytics.src").kind, "drop");
}

#[test]
fn table_functions_are_inlined() {
    let a = analyse_script(
        "CREATE TABLE FUNCTION d.recent(n INT64) AS SELECT * FROM d.events WHERE age < n;\n\
         CREATE TABLE d.out AS SELECT * FROM d.recent(7);",
    );
    let w = write_of(&a, "d.out");
    assert_eq!(names(&w.sources), vec!["d.events"]);
    let q = query_to_sql_compact(a.final_query().unwrap());
    assert!(q.contains("age < 7"), "{q}");
    let defs = collect_table_functions([
        "CREATE TABLE FUNCTION d.f(t TABLE<id INT64>) AS SELECT id FROM t",
    ]);
    assert!(defs.contains_key("d.f") && defs.contains_key("f"));
    assert!(defs["f"].params[0].1);
}

#[test]
fn ddl_and_definitions() {
    let a = analyse_script(
        "ALTER TABLE d.old RENAME TO new_name;\n\
         TRUNCATE TABLE d.t;\n\
         CREATE TEMP FUNCTION f(x INT64) AS ((SELECT MAX(v) FROM d.dim WHERE k = x));\n\
         SELECT f(1);\n\
         ALTER SCHEMA d SET OPTIONS (description = 'x');\n\
         ASSERT (SELECT COUNT(*) FROM d.t) > 0;\n\
         EXPORT DATA OPTIONS (uri = 'gs://b/*') AS SELECT * FROM d.export_src;",
    );
    let renamed = write_of(&a, "d.new_name");
    assert_eq!(names(&renamed.sources), vec!["d.old"]);
    assert!(a.definition_reads.contains_key("d.dim"));
    assert!(a.reads.contains_key("d.export_src"));
    let kinds: Vec<(&str, Disposition)> = a
        .statements
        .iter()
        .map(|s| (s.kind.as_str(), s.disposition))
        .collect();
    assert_eq!(kinds[2], ("create_function", Disposition::Kept));
    assert_eq!(kinds[4], ("alter", Disposition::Ignored));
    assert_eq!(kinds[5], ("assert", Disposition::Ignored));
    assert_eq!(kinds[6], ("export_data", Disposition::Kept));
}

#[test]
fn table_copy_is_the_output_of_a_validate_copy_drop_script() {
    let sql = "CREATE TEMPORARY FUNCTION CHECK_PK(x INT64) RETURNS INT64
                   AS (IF(x > 1, ERROR('duplicate key'), x));
               SELECT PK, CHECK_PK(COUNT(*)) FROM `p.d.TABLE_STAGING`
               GROUP BY 1 HAVING COUNT(*) > 1 LIMIT 1;
               CREATE OR REPLACE TABLE `p.d.TABLE_PROD` COPY `p.d.TABLE_STAGING`;
               DROP TABLE `p.d.TABLE_STAGING`;";
    let analysis = analyse_script(sql);
    assert!(analysis.unknown().is_empty(), "{}", analysis.report());
    assert_eq!(analysis.final_target().unwrap().dotted(), "p.d.TABLE_PROD");
    assert_eq!(analysis.statements[1].kind, "select");
    assert!(!analysis.statements[1].traced);
    assert_eq!(analysis.statements[2].kind, "copy");
    assert!(analysis.statements[2].traced);
    assert_eq!(analysis.statements[3].kind, "drop");
    assert_eq!(
        names(&analysis.final_statement().unwrap().referenced_tables()),
        ["p.d.TABLE_STAGING"]
    );
    assert_eq!(
        names(&analysis.final_query().unwrap().referenced_tables()),
        ["p.d.TABLE_STAGING"]
    );
    assert_eq!(
        names(&write_of(&analysis, "p.d.TABLE_PROD").sources),
        ["p.d.TABLE_STAGING"]
    );
    assert!(kumosql_sql::validate_readonly_query(sql).is_err());
}

#[test]
fn copy_keeps_its_temporary_source_after_cleanup() {
    let analysis = analyse_script(
        "SET @@dataset_id = 'd';
         CREATE TEMP TABLE staged AS SELECT id FROM src;
         CREATE TABLE prod COPY _SESSION.staged;
         DROP TABLE _SESSION.staged;",
    );
    let query = analysis.final_query_with_temps().unwrap();
    assert_eq!(names(&query.referenced_tables()), ["d.src"]);
    assert_eq!(names(&write_of(&analysis, "d.prod").sources), ["d.src"]);
    assert!(analysis.opaque_temps.is_empty());
    assert!(analyse_script("CREATE TABLE d.out LIKE d.src")
        .final_query()
        .is_none());
}

#[test]
fn degraded_statements_keep_their_edges() {
    let a = analyse_script("INSERT INTO d.out SELECT * FROM d.src WHERE @@@bad syntax;");
    let s = &a.statements[0];
    assert_eq!(s.disposition, Disposition::Unknown);
    assert!(s.degraded);
    assert!(
        !s.error.is_empty() && !s.error.contains("@@@"),
        "{}",
        s.error
    );
    let w = write_of(&a, "d.out");
    assert_eq!(w.kind, "opaque");
    assert_eq!(names(&w.sources), vec!["d.src"]);
}

#[test]
fn script_job_records_are_expanded() {
    use serde_json::json;
    let records = vec![
        json!({"job_id": "parent", "statement_type": "SCRIPT"}),
        json!({"job_id": "c1", "parent_job_id": "parent", "creation_time": "1",
               "referenced_tables": ["p.d.src"], "destination": "p._script123.tmp"}),
        json!({"job_id": "c2", "parent_job_id": "parent", "creation_time": "2",
               "referenced_tables": ["p._script123.tmp"], "destination": "p.d.out"}),
        json!({"job_id": "solo", "statement_type": "MERGE",
               "query": "MERGE d.t USING d.s ON t.k = s.k WHEN MATCHED THEN UPDATE SET v = s.v"}),
    ];
    let (rows, summary) = expand_script_jobs(&records);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["referenced_tables"], json!(["p.d.src"]));
    assert_eq!(rows[1]["destination"], "d.t");
    assert_eq!(rows[1]["referenced_tables"], json!(["d.s"]));
    assert_eq!(summary["parents_dropped"], 1);
    assert_eq!(summary["temporary_tables_followed"], 1);
}
