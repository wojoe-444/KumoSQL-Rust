//! `EXECUTE IMMEDIATE` of SQL text that script variables build from constants: read locally,
//! without running anything, and left unknown whenever the text depends on run time.

use kumosql_sql::scripts::*;

fn names(tables: &[kumosql_sql::TableName]) -> Vec<String> {
    let mut out: Vec<String> = tables.iter().map(|t| t.dotted()).collect();
    out.sort();
    out
}

fn written(analysis: &ScriptAnalysis) -> Vec<(String, Vec<String>)> {
    analysis
        .writes
        .iter()
        .map(|w| (w.table.dotted(), names(&w.sources)))
        .collect()
}

fn executes(analysis: &ScriptAnalysis) -> Vec<(Disposition, String)> {
    analysis
        .statements
        .iter()
        .filter(|s| s.kind == "execute_immediate")
        .map(|s| (s.disposition, s.reason.clone()))
        .collect()
}

const BUILT: &str = "text built from constant script values, read as a script";

#[test]
fn a_declared_default_feeds_execute_immediate() {
    let text = "DECLARE q STRING DEFAULT 'INSERT INTO d.out SELECT a FROM d.src';\n\
                EXECUTE IMMEDIATE q;";
    let a = analyse_script(text);
    assert_eq!(
        written(&a),
        [("d.out".to_string(), vec!["d.src".to_string()])]
    );
    assert_eq!(executes(&a), [(Disposition::Kept, BUILT.to_string())]);
    assert!(a.unknown().is_empty());
    let [dynamic] = a.dynamic_sql.as_slice() else {
        panic!("{:?}", a.dynamic_sql);
    };
    assert_eq!(dynamic.sql, "INSERT INTO d.out SELECT a FROM d.src");
    assert!(dynamic.from_variables);
    assert!(text[dynamic.start..dynamic.end].starts_with("EXECUTE IMMEDIATE q"));
    assert_eq!(a.statements[dynamic.statement].kind, "execute_immediate");
}

#[test]
fn set_concat_format_and_replace_build_the_text() {
    let a = analyse_script(
        "DECLARE src STRING DEFAULT 'd.src';\n\
         DECLARE dest, sql STRING;\n\
         DECLARE n INT64 DEFAULT 7;\n\
         SET dest = 'd.' || 'out';\n\
         SET sql = FORMAT('CREATE OR REPLACE TABLE %s AS SELECT a FROM %s WHERE k > %d AND p = \"100%%\"', dest, src, n);\n\
         EXECUTE IMMEDIATE sql;\n\
         EXECUTE IMMEDIATE CONCAT('INSERT INTO d.log SELECT a FROM ', `src`);\n\
         EXECUTE IMMEDIATE REPLACE('INSERT INTO d.copy SELECT a FROM {src}', '{src}', src) || ' WHERE TRUE';",
    );
    assert_eq!(
        written(&a),
        [
            ("d.out".to_string(), vec!["d.src".to_string()]),
            ("d.log".to_string(), vec!["d.src".to_string()]),
            ("d.copy".to_string(), vec!["d.src".to_string()]),
        ]
    );
    assert!(a.unknown().is_empty(), "{:?}", a.unknown());
    assert_eq!(
        a.dynamic_sql[0].sql,
        "CREATE OR REPLACE TABLE d.out AS SELECT a FROM d.src WHERE k > 7 AND p = \"100%\""
    );
}

#[test]
fn literal_text_is_still_read_as_literal() {
    let a = analyse_script("EXECUTE IMMEDIATE 'INSERT INTO d.out ' || \"SELECT a FROM d.src\";");
    assert_eq!(
        executes(&a),
        [(
            Disposition::Kept,
            "literal text, read as a script".to_string()
        )]
    );
    assert!(!a.dynamic_sql[0].from_variables);
}

#[test]
fn values_known_only_at_run_time_stay_unknown() {
    for text in [
        // NULL until set
        "DECLARE q STRING;\nEXECUTE IMMEDIATE q;",
        "DECLARE q STRING DEFAULT NULL;\nEXECUTE IMMEDIATE q;",
        // read from a table
        "DECLARE q STRING DEFAULT (SELECT s FROM d.cfg LIMIT 1);\nEXECUTE IMMEDIATE q;",
        "DECLARE q STRING;\nSET q = (SELECT s FROM d.cfg LIMIT 1);\nEXECUTE IMMEDIATE q;",
        // a query parameter, a system variable, the clock, a function not read
        "EXECUTE IMMEDIATE @sql;",
        "EXECUTE IMMEDIATE CONCAT('SELECT * FROM ', @@dataset_id, '.t');",
        "DECLARE t STRING DEFAULT 'd.a';\nEXECUTE IMMEDIATE CONCAT('SELECT * FROM ', t, '_', CAST(CURRENT_DATE() AS STRING));",
        "DECLARE t STRING DEFAULT 'd.a';\nEXECUTE IMMEDIATE LOWER(CONCAT('SELECT * FROM ', t));",
        // FORMAT directives and argument counts that are not read
        "DECLARE t STRING DEFAULT 'd.a';\nEXECUTE IMMEDIATE FORMAT('SELECT * FROM %t', t);",
        "DECLARE t STRING DEFAULT 'd.a';\nEXECUTE IMMEDIATE FORMAT('SELECT * FROM %10s', t);",
        "DECLARE t STRING DEFAULT 'd.a';\nEXECUTE IMMEDIATE FORMAT('SELECT * FROM %s', t, t);",
        "EXECUTE IMMEDIATE FORMAT('SELECT * FROM %s.%s', 'd');",
        "EXECUTE IMMEDIATE FORMAT('SELECT * FROM d.t WHERE x = %d', 'one');",
        // types the declaration does not allow, or that CONCAT would not take
        "DECLARE d DATE DEFAULT '2024-01-01';\nEXECUTE IMMEDIATE CONCAT('SELECT * FROM d.t WHERE day = ', d);",
        "DECLARE n INT64 DEFAULT 1;\nEXECUTE IMMEDIATE CONCAT('SELECT * FROM d.t LIMIT ', n);",
        "DECLARE q STRING DEFAULT 5;\nEXECUTE IMMEDIATE q;",
        "DECLARE q INT64;\nSET q = 'SELECT * FROM d.t';\nEXECUTE IMMEDIATE q;",
        // a variable the script never declares, a field, a tuple assignment
        "EXECUTE IMMEDIATE undeclared;",
        "DECLARE s STRUCT<q STRING>;\nSET s.q = 'SELECT * FROM d.t';\nEXECUTE IMMEDIATE s.q;",
        "DECLARE a, b STRING;\nSET (a, b) = ('SELECT * FROM d.t', 'x');\nEXECUTE IMMEDIATE a;",
        // filled by dynamic SQL
        "DECLARE q STRING;\nEXECUTE IMMEDIATE 'SELECT s FROM d.cfg' INTO q;\nEXECUTE IMMEDIATE q;",
    ] {
        let a = analyse_script(text);
        let last = executes(&a).pop().unwrap_or_else(|| panic!("{text}"));
        assert_eq!(last.0, Disposition::Unknown, "{text}: {last:?}");
        assert!(
            !a.writes.iter().any(|w| w.table.name == "t" || w.table.name == "a"),
            "{text}"
        );
        assert!(
            !a.dynamic_sql
                .iter()
                .any(|d| d.statement == a.statements.len() - 1),
            "{text}"
        );
    }
}

#[test]
fn a_branch_that_may_not_run_leaves_the_value_unknown() {
    let set_in_if = "DECLARE q STRING DEFAULT 'INSERT INTO d.a SELECT 1 AS x';\n\
                     IF (SELECT COUNT(*) FROM d.flag) > 0 THEN\n\
                       SET q = 'INSERT INTO d.b SELECT 1 AS x';\n\
                     END IF;\n\
                     EXECUTE IMMEDIATE q;";
    let a = analyse_script(set_in_if);
    assert_eq!(executes(&a).pop().unwrap().0, Disposition::Unknown);
    assert!(a.writes.is_empty(), "{:?}", a.writes);

    // every path agrees
    let a = analyse_script(
        "DECLARE q STRING;\n\
         IF (SELECT COUNT(*) FROM d.flag) > 0 THEN\n\
           SET q = 'INSERT INTO d.b SELECT 1 AS x';\n\
         ELSE\n\
           SET q = CONCAT('INSERT INTO d.b ', 'SELECT 1 AS x');\n\
         END IF;\n\
         EXECUTE IMMEDIATE q;",
    );
    assert_eq!(executes(&a), [(Disposition::Kept, BUILT.to_string())]);
    assert_eq!(written(&a), [("d.b".to_string(), vec![])]);

    // paths that disagree
    let a = analyse_script(
        "DECLARE q STRING;\n\
         CASE (SELECT MAX(k) FROM d.flag)\n\
           WHEN 1 THEN SET q = 'INSERT INTO d.a SELECT 1 AS x';\n\
           ELSE SET q = 'INSERT INTO d.b SELECT 1 AS x';\n\
         END CASE;\n\
         EXECUTE IMMEDIATE q;",
    );
    assert_eq!(executes(&a).pop().unwrap().0, Disposition::Unknown);

    // inside the branch that set it, the value is known; the write is conditional
    let a = analyse_script(
        "DECLARE q STRING;\n\
         IF (SELECT COUNT(*) FROM d.flag) > 0 THEN\n\
           SET q = 'INSERT INTO d.b SELECT x FROM d.src';\n\
           EXECUTE IMMEDIATE q;\n\
         END IF;",
    );
    // the condition guards the write, as for any statement inside the IF
    assert_eq!(
        written(&a),
        [(
            "d.b".to_string(),
            vec!["d.flag".to_string(), "d.src".to_string()]
        )]
    );
    assert!(a.writes[0].conditional);
}

#[test]
fn loops_and_exception_handlers_do_not_guess() {
    // the second pass runs the other text
    let a = analyse_script(
        "DECLARE q STRING DEFAULT 'INSERT INTO d.a SELECT 1 AS x';\n\
         DECLARE i INT64 DEFAULT 0;\n\
         WHILE i < 2 DO\n\
           EXECUTE IMMEDIATE q;\n\
           SET q = 'INSERT INTO d.b SELECT 1 AS x';\n\
           SET i = i + 1;\n\
         END WHILE;\n\
         EXECUTE IMMEDIATE q;",
    );
    assert!(executes(&a).iter().all(|(d, _)| *d == Disposition::Unknown));
    assert!(a.writes.is_empty(), "{:?}", a.writes);

    // a loop that leaves the value alone, and a block declared inside a loop
    let a = analyse_script(
        "DECLARE q STRING DEFAULT 'INSERT INTO d.a SELECT x FROM d.src';\n\
         DECLARE i INT64 DEFAULT 0;\n\
         LOOP\n\
           SET i = i + 1;\n\
           IF i > 2 THEN LEAVE; END IF;\n\
           EXECUTE IMMEDIATE q;\n\
           BEGIN\n\
             DECLARE r STRING;\n\
             SET r = 'INSERT INTO d.b SELECT x FROM d.src';\n\
             EXECUTE IMMEDIATE r;\n\
           END;\n\
         END LOOP;\n\
         EXECUTE IMMEDIATE q;",
    );
    assert!(a.unknown().is_empty(), "{:?}", a.unknown());
    let mut tables: Vec<String> = a.writes.iter().map(|w| w.table.dotted()).collect();
    tables.dedup();
    assert_eq!(tables, ["d.a", "d.b", "d.a"]);

    // the handler may start before the SET ran; after the block either path may have run
    let a = analyse_script(
        "DECLARE q STRING DEFAULT 'INSERT INTO d.a SELECT 1 AS x';\n\
         BEGIN\n\
           SET q = 'INSERT INTO d.b SELECT 1 AS x';\n\
           EXECUTE IMMEDIATE q;\n\
         EXCEPTION WHEN ERROR THEN\n\
           EXECUTE IMMEDIATE q;\n\
         END;\n\
         EXECUTE IMMEDIATE q;",
    );
    let found: Vec<Disposition> = executes(&a).into_iter().map(|(d, _)| d).collect();
    assert_eq!(
        found,
        [
            Disposition::Kept,
            Disposition::Unknown,
            Disposition::Unknown
        ]
    );
    assert_eq!(written(&a), [("d.b".to_string(), vec![])]);

    // a value the protected block does not touch stays known everywhere
    let a = analyse_script(
        "DECLARE q STRING DEFAULT 'INSERT INTO d.a SELECT 1 AS x';\n\
         BEGIN\n\
           EXECUTE IMMEDIATE q;\n\
         EXCEPTION WHEN ERROR THEN\n\
           SELECT @@error.message;\n\
         END;\n\
         EXECUTE IMMEDIATE q;",
    );
    assert!(executes(&a).iter().all(|(d, _)| *d == Disposition::Kept));
}

#[test]
fn a_procedure_body_does_not_see_the_callers_values() {
    let a = analyse_script(
        "CREATE OR REPLACE PROCEDURE d.run_it()\n\
         BEGIN\n\
           EXECUTE IMMEDIATE q;\n\
           BEGIN\n\
             DECLARE own STRING DEFAULT 'INSERT INTO d.mine SELECT 1 AS x';\n\
             EXECUTE IMMEDIATE own;\n\
           END;\n\
         END;\n\
         DECLARE q STRING DEFAULT 'INSERT INTO d.theirs SELECT 1 AS x';\n\
         CALL d.run_it();\n\
         EXECUTE IMMEDIATE q;",
    );
    let found: Vec<(Disposition, String)> = a
        .statements
        .iter()
        .filter(|s| s.kind == "execute_immediate")
        .map(|s| (s.disposition, s.nested.clone()))
        .collect();
    assert_eq!(
        found,
        [
            (Disposition::Unknown, "procedure".to_string()),
            (Disposition::Kept, "procedure".to_string()),
            (Disposition::Kept, String::new()),
        ]
    );
    let mut tables: Vec<String> = a.writes.iter().map(|w| w.table.dotted()).collect();
    tables.sort();
    assert_eq!(tables, ["d.mine", "d.theirs"]);
    // only the script's own statement is recorded with its text
    assert_eq!(a.dynamic_sql.len(), 1);
}

#[test]
fn growth_is_bounded() {
    let mut text = String::from("DECLARE s STRING DEFAULT 'SELECT 1 AS x -- ");
    text.push_str(&"y".repeat(1000));
    text.push_str("';\n");
    for _ in 0..40 {
        text.push_str("SET s = s || s;\n");
    }
    text.push_str("SET s = FORMAT('%s%s', s, s);\nEXECUTE IMMEDIATE s;");
    let started = std::time::Instant::now();
    let a = analyse_script(&text);
    assert!(started.elapsed().as_secs() < 20);
    assert_eq!(executes(&a).pop().unwrap().0, Disposition::Unknown);
    assert!(a.dynamic_sql.is_empty());
    const { assert!(MAX_DYNAMIC_SQL_BYTES >= 100_000) };

    let a = analyse_script(&format!(
        "DECLARE s STRING DEFAULT '{}';\nEXECUTE IMMEDIATE REPLACE(s, 'a', s);",
        "a".repeat(2000)
    ));
    assert_eq!(executes(&a).pop().unwrap().0, Disposition::Unknown);
}

#[test]
fn reports_never_carry_the_values() {
    let a = analyse_script(
        "DECLARE token STRING DEFAULT 's3cr3t-value';\n\
         DECLARE q STRING DEFAULT FORMAT(\"INSERT INTO d.out SELECT '%s' AS k, a FROM d.src\", token);\n\
         EXECUTE IMMEDIATE q;\n\
         EXECUTE IMMEDIATE CONCAT('SELECT ', @@session_id);",
    );
    assert_eq!(
        written(&a),
        [("d.out".to_string(), vec!["d.src".to_string()])]
    );
    let report = a.report().to_string();
    let summary = a.summary();
    for shown in [&report, &summary] {
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(!shown.contains("INSERT INTO"), "{shown}");
    }
    for s in &a.statements {
        assert!(!s.reason.contains("s3cr3t") && !s.error.contains("s3cr3t"));
    }
}

#[test]
fn using_values_still_bind_the_texts_parameters() {
    let a = analyse_script(
        "DECLARE q STRING DEFAULT 'INSERT INTO d.out SELECT a FROM d.src WHERE k = @k';\n\
         DECLARE k INT64 DEFAULT (SELECT MAX(k) FROM d.keys);\n\
         EXECUTE IMMEDIATE q USING k AS k;",
    );
    assert_eq!(executes(&a)[0].0, Disposition::Kept);
    let out = a
        .writes
        .iter()
        .find(|w| w.table.dotted() == "d.out")
        .unwrap();
    assert_eq!(names(&out.sources), ["d.keys", "d.src"]);
}

#[test]
fn using_values_are_written_in_place_of_their_parameters() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        bind_parameters(
            "SELECT a FROM d.t WHERE k > ? AND j = ? AND s = '?' -- ?\n",
            &args(&["since", "1 + 2"])
        )
        .as_deref(),
        Some("SELECT a FROM d.t WHERE k > (since) AND j = (1 + 2) AND s = '?' -- ?\n")
    );
    assert_eq!(
        bind_parameters(
            "SELECT @a, @B, @@dataset_id, '@a' FROM d.t",
            &args(&["x AS a", "(SELECT 1) AS b"])
        )
        .as_deref(),
        Some("SELECT (x), ((SELECT 1)), @@dataset_id, '@a' FROM d.t")
    );
    // values that do not fit the parameters
    assert_eq!(bind_parameters("SELECT ?, ?", &args(&["1"])), None);
    assert_eq!(bind_parameters("SELECT ?", &args(&["1", "2"])), None);
    assert_eq!(bind_parameters("SELECT @a", &args(&["1 AS b"])), None);
    assert_eq!(
        bind_parameters("SELECT ?, @a", &args(&["1", "2 AS a"])),
        None
    );

    let a = analyse_script(
        "DECLARE n INT64 DEFAULT 3;\n\
         EXECUTE IMMEDIATE 'INSERT INTO d.out SELECT a FROM d.src WHERE k = ?' USING n;\n\
         EXECUTE IMMEDIATE 'SELECT COUNT(*) FROM d.src WHERE k = ?' INTO n USING n;",
    );
    assert_eq!(
        a.dynamic_sql[0].bound_sql.as_deref(),
        Some("INSERT INTO d.out SELECT a FROM d.src WHERE k = (n)")
    );
    assert!(a.dynamic_sql[0].binds);
    // INTO: the text is not the whole of what it does
    assert_eq!(a.dynamic_sql[1].bound_sql, None);
}

#[test]
fn a_for_loop_body_reads_the_loop_query_for_its_row_variable() {
    let a = analyse_script(
        "FOR r IN (SELECT oid, total FROM d.src) DO\n\
           INSERT INTO d.out (id, amount) VALUES (r.oid, r.total);\n\
         END FOR;",
    );
    let query = a.final_query().expect("the INSERT is read");
    assert_eq!(names(&query.referenced_tables()), ["d.src"]);
    let printed = kumosql_sql::query_to_sql(query);
    assert!(printed.contains("AS r"), "{printed}");
    // a table of the body's own by the row variable's name is that table
    let a = analyse_script(
        "FOR r IN (SELECT oid FROM d.src) DO\n\
           INSERT INTO d.out (id) SELECT r.id FROM d.other AS r;\n\
         END FOR;",
    );
    let query = a.final_query().expect("the INSERT is read");
    assert_eq!(names(&query.referenced_tables()), ["d.other"]);
}
