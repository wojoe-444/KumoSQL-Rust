//! `EXECUTE IMMEDIATE` in scheduled-job scripts and inline SQL: text known before the script runs
//! (a literal, or script variables built from literals) feeds the same analysis as written SQL;
//! anything else stays an unread statement. Nothing is run.

use kumosql_pipeline::job_sql::{script_steps, with_jobs, JobScript, JobSet};
use kumosql_pipeline::*;

fn job(text: &str) -> JobScript {
    let mut job = JobScript::new("nightly", text);
    job.project = "p".into();
    job.dataset = "d".into();
    job
}

#[test]
fn a_job_step_runs_the_text_its_variables_build() {
    let text = "DECLARE src STRING DEFAULT 'raw_orders';\n\
                DECLARE sql STRING;\n\
                SET sql = FORMAT('CREATE OR REPLACE TABLE %s AS SELECT order_id, amount FROM %s WHERE amount > %d', 'orders_clean', src, 0);\n\
                EXECUTE IMMEDIATE sql;\n\
                INSERT INTO totals SELECT SUM(amount) AS revenue FROM orders_clean;";
    let (steps, problems) = script_steps(&job(text));
    assert!(problems.is_empty(), "{problems:?}");
    let found: Vec<(u32, usize, String)> = steps
        .iter()
        .map(|s| (s.step, s.statement, s.destination.join(".")))
        .collect();
    assert_eq!(
        found,
        [
            (1, 4, "p.d.orders_clean".to_string()),
            (2, 5, "p.d.totals".to_string())
        ]
    );
    // the step's own SQL is the statement the text builds, names qualified, lines kept
    let clean = &steps[0].sql;
    assert_eq!(clean.lines().count(), text.lines().count());
    assert_eq!(
        clean.lines().nth(3).unwrap().trim(),
        "CREATE OR REPLACE TABLE p.d.orders_clean AS SELECT order_id, amount FROM p.d.raw_orders WHERE amount > 0;"
    );
    let analysis = kumosql_sql::analyse_script(clean);
    assert_eq!(
        analysis.final_target().unwrap().dotted(),
        "p.d.orders_clean"
    );
    assert!(analysis.unknown().is_empty());
    // the next step reads the table by name, not the dynamic statement
    assert!(!steps[1].sql.contains("EXECUTE"), "{}", steps[1].sql);
}

#[test]
fn a_literal_execute_immediate_is_a_job_step_too() {
    let (steps, problems) = script_steps(&job(
        "EXECUTE IMMEDIATE 'INSERT INTO out ' || 'SELECT a FROM src';",
    ));
    assert!(problems.is_empty(), "{problems:?}");
    let [step] = steps.as_slice() else {
        panic!("{steps:?}");
    };
    assert_eq!(step.destination, ["p", "d", "out"]);
    let analysis = kumosql_sql::analyse_script(&step.sql);
    let reads = analysis.final_query().unwrap().referenced_tables();
    assert_eq!(reads[0].dotted(), "p.d.src");
}

#[test]
fn text_known_only_at_run_time_stays_an_unread_statement() {
    let text = "DECLARE sql STRING;\n\
                SET sql = (SELECT statement FROM config LIMIT 1);\n\
                EXECUTE IMMEDIATE sql;\n\
                INSERT INTO out SELECT a FROM src;";
    let (steps, problems) = script_steps(&job(text));
    assert!(problems.is_empty(), "{problems:?}");
    let [step] = steps.as_slice() else {
        panic!("{steps:?}");
    };
    assert_eq!(step.destination, ["p", "d", "out"]);
    // kept so the step's analysis shows what it cannot read
    assert!(step.sql.contains("EXECUTE IMMEDIATE sql"), "{}", step.sql);
    let analysis = kumosql_sql::analyse_script(&step.sql);
    let unknown: Vec<&str> = analysis.unknown().iter().map(|s| s.kind.as_str()).collect();
    assert_eq!(unknown, ["execute_immediate"]);

    // USING binds values the text needs: it is read with each value in place of its parameter
    let (steps, _) = script_steps(&job(
        "DECLARE sql STRING DEFAULT 'INSERT INTO out SELECT a FROM src WHERE k = @k';\n\
         EXECUTE IMMEDIATE sql USING 1 AS k;",
    ));
    let [step] = steps.as_slice() else {
        panic!("{steps:?}");
    };
    assert_eq!(step.destination, ["p", "d", "out"]);
    assert!(step.sql.contains("WHERE k = (1)"), "{}", step.sql);
    // a parameter with no value: not replaced by the bare text, so no step
    let (steps, _) = script_steps(&job(
        "DECLARE sql STRING DEFAULT 'INSERT INTO out SELECT a FROM src WHERE k = @k';\n\
         EXECUTE IMMEDIATE sql USING 1 AS j;",
    ));
    assert!(steps.is_empty(), "{steps:?}");
}

#[test]
fn lineage_reaches_through_a_dynamic_job_step() {
    let jobs = JobSet {
        source: "inline".into(),
        scripts: vec![job(
            "DECLARE target STRING DEFAULT 'orders_clean';\n\
             EXECUTE IMMEDIATE CONCAT('CREATE OR REPLACE TABLE ', target, ' AS SELECT order_id, amount FROM raw_orders');",
        )],
        ..JobSet::default()
    };
    let project = Pipeline::from_sql([(
        "p.mart.revenue",
        "SELECT SUM(amount) AS revenue FROM p.d.orders_clean",
    )]);
    let joined = with_jobs(&project, &[jobs]);
    let model = &joined.models["p.d.orders_clean"];
    assert_eq!(
        (model.job_id.as_deref(), model.job_step),
        (Some("nightly"), Some(1))
    );
    let trace = joined.trace_column(&ColumnRef::new("p.mart.revenue", "revenue"));
    let sources: Vec<String> = trace.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(sources, ["p.d.raw_orders.amount"]);
    assert!(trace.complete(), "{:?}", trace.unknown);
}

/// A history parent whose dynamic text is known keeps its own text; one built at run time is
/// read from the statements its child jobs ran.
#[test]
fn a_history_script_with_known_dynamic_text_keeps_its_own_text() {
    let dir = tempfile::tempdir().unwrap();
    let rows = [
        r#"{"job_id": "s_1", "creation_time": "2026-11-20T07:00:00Z", "project_id": "p", "statement_type": "SCRIPT", "query": "DECLARE t STRING DEFAULT 'p.d.src';\nEXECUTE IMMEDIATE CONCAT('CREATE OR REPLACE TABLE p.d.out AS SELECT a FROM ', t);"}"#,
        r#"{"job_id": "s_1_1", "parent_job_id": "s_1", "creation_time": "2026-11-20T07:00:01Z", "project_id": "p", "statement_type": "CREATE_TABLE_AS_SELECT", "query": "CREATE OR REPLACE TABLE p.d.out AS SELECT a FROM p.d.src", "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "out"}}"#,
        r#"{"job_id": "s_2", "creation_time": "2026-11-20T08:00:00Z", "project_id": "p", "statement_type": "SCRIPT", "query": "DECLARE t STRING DEFAULT (SELECT name FROM p.d.config);\nEXECUTE IMMEDIATE CONCAT('CREATE OR REPLACE TABLE p.d.other AS SELECT a FROM ', t);"}"#,
        r#"{"job_id": "s_2_1", "parent_job_id": "s_2", "creation_time": "2026-11-20T08:00:01Z", "project_id": "p", "statement_type": "CREATE_TABLE_AS_SELECT", "query": "CREATE OR REPLACE TABLE p.d.other AS SELECT a FROM p.d.src2", "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "other"}}"#,
    ];
    let path = dir.path().join("history.jsonl");
    std::fs::write(&path, rows.join("\n")).unwrap();
    let set = kumosql_pipeline::job_sql::load_job_sql(&path).unwrap();
    assert_eq!(
        set.summary["scripts_from_child_jobs"], 1,
        "{:?}",
        set.summary
    );
    let own = set
        .scripts
        .iter()
        .find(|s| s.text.contains("p.d.out"))
        .expect("script s_1");
    assert!(
        own.text.contains("EXECUTE IMMEDIATE CONCAT"),
        "{}",
        own.text
    );
    let from_children = set
        .scripts
        .iter()
        .find(|s| s.text.contains("p.d.other"))
        .expect("script s_2");
    assert!(
        !from_children.text.contains("EXECUTE"),
        "{}",
        from_children.text
    );

    let joined = with_jobs(
        &Pipeline::from_sql([("p.mart.x", "SELECT 1 AS one")]),
        &[set],
    );
    for (table, source) in [("p.d.out", "p.d.src"), ("p.d.other", "p.d.src2")] {
        let record = &joined.explain_lineage()[&ColumnRef::new(table, "a")];
        assert!(
            record.sources.contains(&ColumnRef::new(source, "a")),
            "{table}: {record:?}"
        );
    }
}

#[test]
fn a_dynamic_select_is_not_taken_as_the_scheduled_querys_output() {
    let mut script = job("DECLARE q STRING DEFAULT 'SELECT a FROM src';\nEXECUTE IMMEDIATE q;");
    script.destination = "out".into();
    let (steps, problems) = script_steps(&script);
    assert!(steps.is_empty(), "{steps:?}");
    assert_eq!(problems.len(), 1, "{problems:?}");
}

#[test]
fn a_dynamic_step_keeps_the_scalar_functions_its_text_calls() {
    let (steps, problems) = script_steps(&job(
        "CREATE TEMP FUNCTION net(x INT64) AS (x - 1);\n\
         DECLARE q STRING DEFAULT 'CREATE OR REPLACE TABLE out AS SELECT net(amount) AS amount FROM src';\n\
         EXECUTE IMMEDIATE q;",
    ));
    assert!(problems.is_empty(), "{problems:?}");
    let [step] = steps.as_slice() else {
        panic!("{steps:?}");
    };
    assert!(
        step.sql.contains("CREATE TEMP FUNCTION net"),
        "{}",
        step.sql
    );
    assert!(step.sql.contains("net(amount)"), "{}", step.sql);
}

#[test]
fn dynamic_sql_inside_a_called_procedure_is_read_in_its_body() {
    let (steps, problems) = script_steps(&job("CREATE OR REPLACE PROCEDURE d.refresh()\n\
         BEGIN\n\
           DECLARE q STRING DEFAULT 'CREATE OR REPLACE TABLE p.d.out AS SELECT a FROM p.d.src';\n\
           EXECUTE IMMEDIATE q;\n\
         END;\n\
         CALL d.refresh();"));
    assert!(problems.is_empty(), "{problems:?}");
    let found: Vec<String> = steps.iter().map(|s| s.destination.join(".")).collect();
    assert_eq!(found, ["p.d.out"], "{steps:?}");
    let analysis = kumosql_sql::analyse_script(&steps[0].sql);
    assert!(analysis.all_reads().iter().any(|t| t.dotted() == "p.d.src"));
}

#[test]
fn a_literal_call_argument_builds_dynamic_sql_in_an_inlined_body() {
    let (steps, problems) = script_steps(&job("CREATE OR REPLACE PROCEDURE d.load(src STRING)\n\
         BEGIN\n\
           EXECUTE IMMEDIATE CONCAT('CREATE OR REPLACE TABLE p.d.out AS SELECT a FROM ', src);\n\
         END;\n\
         CALL d.load('p.d.src');"));
    assert!(problems.is_empty(), "{problems:?}");
    let found: Vec<String> = steps.iter().map(|s| s.destination.join(".")).collect();
    assert_eq!(found, ["p.d.out"], "{steps:?}");
}
