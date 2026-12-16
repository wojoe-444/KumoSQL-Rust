//! BigQuery scripts and stored procedures read through the job-SQL and inline pipeline APIs:
//! several `CREATE TABLE ... AS` in one script, `BEGIN ... END` blocks, temporary tables shared
//! between statements, `CALL`s inlined from procedure bodies (in the script, in another loaded
//! job, or supplied by the caller), and the statements around a `CALL` that cannot be inlined.

use std::collections::BTreeSet;

use kumosql_pipeline::job_sql::{
    parse_manifest_str, script_call_gaps, script_steps, script_steps_with, with_jobs,
    with_jobs_and_procedures, JobScript, JobSet,
};
use kumosql_pipeline::*;

fn sources(p: &Pipeline, table: &str, column: &str) -> BTreeSet<String> {
    p.trace_column(&ColumnRef::new(table, column))
        .sources
        .iter()
        .map(|c| format!("{}.{}", c.table, c.column))
        .collect()
}

fn set(sources: &[&str]) -> BTreeSet<String> {
    sources.iter().map(|s| s.to_string()).collect()
}

fn job(id: &str, text: &str) -> JobScript {
    let mut script = JobScript::new(id, text);
    script.project = "p".into();
    script.dataset = "d".into();
    script
}

fn jobs(scripts: Vec<JobScript>) -> JobSet {
    JobSet {
        source: "jobs".into(),
        scripts,
        ..JobSet::default()
    }
}

fn codes(p: &Pipeline, code: &str) -> Vec<String> {
    p.diagnostics
        .iter()
        .filter(|d| d.code == code)
        .map(|d| d.message.clone())
        .collect()
}

const SHARED_TEMP: &str = "\
CREATE TEMP TABLE staged AS SELECT id, amount FROM raw.orders WHERE amount > 0;
CREATE OR REPLACE TABLE d.a AS SELECT id, amount FROM staged;
CREATE OR REPLACE TABLE d.b AS SELECT id, amount * 2 AS doubled FROM staged;
CREATE OR REPLACE TABLE d.c AS SELECT a.id, b.doubled FROM d.a AS a JOIN d.b AS b USING (id);
";

const PROCEDURE: &str = "\
CREATE OR REPLACE PROCEDURE d.load(day DATE, max_rows INT64)
BEGIN
  CREATE TEMP TABLE picked AS SELECT id, amount FROM raw.orders WHERE dt = day;
  CREATE OR REPLACE TABLE d.daily AS SELECT id, amount FROM picked LIMIT 10;
END;
CREATE TEMP TABLE before_call AS SELECT 1 AS x;
CALL d.load(DATE '2024-01-01', 10);
CREATE OR REPLACE TABLE d.report AS SELECT id, amount FROM d.daily;
";

// ------------------------------------------------------------------ Pipeline::from_sql

#[test]
fn every_create_table_as_of_a_script_keeps_the_temporary_tables_it_reads() {
    let p = Pipeline::from_sql(SHARED_TEMP);
    assert_eq!(
        p.models.keys().cloned().collect::<Vec<_>>(),
        ["d.a", "d.b", "d.c"]
    );
    // the second statement that reads the temporary table keeps its definition too
    assert!(p.models["d.b"].sql.contains("CREATE TEMP TABLE staged"));
    assert_eq!(sources(&p, "d.b", "doubled"), set(&["raw.orders.amount"]));
    assert_eq!(sources(&p, "d.c", "doubled"), set(&["raw.orders.amount"]));
    assert!(!p.models["d.c"].sql.contains("staged"), "not read by d.c");
    assert!(
        codes(&p, "external_tables")
            .iter()
            .all(|m| !m.contains("staged")),
        "{:?}",
        p.diagnostics
    );
}

#[test]
fn begin_end_blocks_and_declarations_reach_every_later_model() {
    let p = Pipeline::from_sql(
        "DECLARE cutoff DATE DEFAULT '2024-01-01';
BEGIN
  CREATE TEMP TABLE recent AS SELECT id, dt FROM raw.events WHERE dt >= cutoff;
  BEGIN
    CREATE OR REPLACE TABLE d.first AS SELECT id FROM recent;
  END;
END;
CREATE OR REPLACE TABLE d.second AS SELECT id, dt FROM recent WHERE dt > cutoff;
",
    );
    assert_eq!(
        p.models.keys().cloned().collect::<Vec<_>>(),
        ["d.first", "d.second"]
    );
    for key in ["d.first", "d.second"] {
        let sql = &p.models[key].sql;
        assert!(sql.starts_with("DECLARE cutoff"), "{key}: {sql}");
        assert!(sql.contains("CREATE TEMP TABLE recent"), "{key}: {sql}");
    }
    assert_eq!(sources(&p, "d.second", "dt"), set(&["raw.events.dt"]));
}

#[test]
fn rows_inserted_into_a_temporary_table_are_part_of_it() {
    let p = Pipeline::from_sql(
        "CREATE TEMP TABLE t AS SELECT id FROM raw.a;
INSERT INTO t SELECT id FROM raw.b;
CREATE OR REPLACE TABLE d.out AS SELECT id FROM t;
",
    );
    assert_eq!(sources(&p, "d.out", "id"), set(&["raw.a.id", "raw.b.id"]));
    // the INSERT itself stays an unnamed query, as before
    assert!(p.models.contains_key("query"));
}

#[test]
fn a_call_of_a_procedure_the_script_defines_becomes_its_tables() {
    let p = Pipeline::from_sql(PROCEDURE);
    assert_eq!(
        p.models.keys().cloned().collect::<Vec<_>>(),
        ["d.daily", "d.report"],
        "the CALL is read as the body, not left as an unnamed query"
    );
    let daily = &p.models["d.daily"].sql;
    assert!(
        daily.contains("DECLARE day DATE DEFAULT DATE '2024-01-01'"),
        "{daily}"
    );
    assert!(daily.contains("CREATE TEMP TABLE picked"), "{daily}");
    assert!(p.upstream()["d.report"].contains("d.daily"));
    assert_eq!(
        sources(&p, "d.report", "amount"),
        set(&["raw.orders.amount"])
    );
}

#[test]
fn caller_supplied_procedures_are_inlined() {
    let procedures = ProcedureSet::from_sql([
        "CREATE OR REPLACE PROCEDURE `ops.refresh`(day DATE)
BEGIN
  CALL ops.stage(day);
  CREATE OR REPLACE TABLE marts.orders AS SELECT id, amount FROM stg.orders;
END",
        "CREATE PROCEDURE ops.stage(day DATE)
BEGIN
  CREATE OR REPLACE TABLE stg.orders AS SELECT id, amount FROM raw.orders WHERE dt = day;
END",
    ]);
    assert_eq!(procedures.len(), 2);
    let script =
        "CALL ops.refresh(CURRENT_DATE());\nCREATE VIEW marts.v AS SELECT id FROM marts.orders;";
    // without the definitions the CALL is a gap, and the view is still read
    let without = Pipeline::from_sql(script);
    assert!(without.models.contains_key("query"));
    assert!(without.models.contains_key("marts.v"));
    let p = Pipeline::from_sql_with_procedures(script, None, &procedures);
    assert_eq!(
        p.models.keys().cloned().collect::<Vec<_>>(),
        ["marts.orders", "marts.v", "stg.orders"]
    );
    assert!(p.upstream()["marts.orders"].contains("stg.orders"));
    assert_eq!(sources(&p, "marts.v", "id"), set(&["raw.orders.id"]));
}

#[test]
fn statements_around_a_call_that_is_not_inlined_stay_models() {
    let p = Pipeline::from_sql(
        "CREATE PROCEDURE d.load(day DATE) BEGIN CREATE OR REPLACE TABLE d.x AS SELECT 1 AS id; END;
CREATE OR REPLACE TABLE d.a AS SELECT id FROM raw.orders;
CALL d.load((SELECT MAX(dt) FROM raw.orders));
CALL d.unknown('x');
EXECUTE IMMEDIATE 'SELECT 1';
CREATE OR REPLACE TABLE d.c AS SELECT id FROM d.a;
",
    );
    assert!(p.models.contains_key("d.a"));
    assert!(p.models.contains_key("d.c"));
    assert!(p.upstream()["d.c"].contains("d.a"));
    // the two CALLs and EXECUTE IMMEDIATE stay visible as unnamed queries
    let unnamed: Vec<&String> = p.models.keys().filter(|k| k.starts_with("query")).collect();
    assert_eq!(unnamed.len(), 3, "{:?}", p.models.keys());
}

#[test]
fn recursive_procedures_are_not_inlined_forever() {
    let p = Pipeline::from_sql(
        "CREATE PROCEDURE d.loop() BEGIN CALL d.loop(); CREATE OR REPLACE TABLE d.t AS SELECT 1 AS x; END;
CALL d.loop();",
    );
    assert!(p.models.contains_key("d.t"));
}

// ------------------------------------------------------------------ job SQL

#[test]
fn a_job_call_is_a_step_for_each_table_its_procedure_writes() {
    let script = job("nightly", PROCEDURE);
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty(), "{problems:?}");
    let shown: Vec<(u32, usize, String)> = steps
        .iter()
        .map(|s| (s.step, s.statement, s.destination.join(".")))
        .collect();
    // statements: 1-2 the procedure body, 3 the temp table, 4 the CALL, 5 the report; the
    // temporary table the body builds is a step too, after the tables the script writes
    assert_eq!(
        shown,
        [
            (1, 4, "p.d.daily".to_string()),
            (2, 5, "p.d.report".to_string()),
            (3, 4, "p._script_nightly.call4__picked".to_string())
        ]
    );
    let daily = &steps[0].sql;
    assert_eq!(
        daily.lines().count(),
        script.text.lines().count(),
        "{daily}"
    );
    let call_line = daily.lines().nth(6).expect("the CALL's line");
    assert!(
        call_line.starts_with("BEGIN DECLARE day DATE DEFAULT DATE '2024-01-01';"),
        "{call_line}"
    );
    assert!(
        call_line.contains("CREATE OR REPLACE TABLE p.d.daily"),
        "{call_line}"
    );
    assert!(
        call_line.contains("FROM p._script_nightly.call4__picked"),
        "{call_line}"
    );
    assert!(
        steps[2].sql.contains("FROM p.raw.orders"),
        "{}",
        steps[2].sql
    );
    assert!(!daily.contains("PROCEDURE"), "inlined: {daily}");
    assert!(!daily.contains("before_call"), "not read: {daily}");
    let report = &steps[1].sql;
    assert!(
        !report.contains("PROCEDURE") && !report.contains("CALL"),
        "{report}"
    );

    let p = with_jobs(&Pipeline::default(), &[jobs(vec![script])]);
    assert!(p.upstream()["p.d.report"].contains("p.d.daily"));
    assert_eq!(
        sources(&p, "p.d.report", "amount"),
        set(&["p.raw.orders.amount"])
    );
    let trace = p.trace_column(&ColumnRef::new("p.d.report", "amount"));
    let steps: Vec<(String, Option<u32>)> = trace
        .hops
        .iter()
        .map(|h| (h.model.clone(), h.step))
        .collect();
    assert_eq!(
        steps,
        [
            ("p.d.report".to_string(), Some(2)),
            ("p.d.daily".to_string(), Some(1)),
            ("p._script_nightly.call4__picked".to_string(), Some(3))
        ]
    );
    assert!(codes(&p, "job_call_not_inlined").is_empty());
}

#[test]
fn a_procedure_body_reads_the_temporary_tables_of_its_caller() {
    let script = job(
        "j",
        "CREATE PROCEDURE d.keep() BEGIN CREATE OR REPLACE TABLE d.kept AS SELECT id FROM staged; END;
CREATE TEMP TABLE staged AS SELECT id FROM raw.orders;
CREATE TEMP TABLE unused AS SELECT 1 AS x;
CALL d.keep();
",
    );
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty(), "{problems:?}");
    // the caller's temporary table is a step of its own, which the body reads by its key
    assert_eq!(steps.len(), 2);
    let sql = &steps[0].sql;
    assert!(!sql.contains("CREATE TEMP TABLE staged"), "{sql}");
    assert!(!sql.contains("unused"), "{sql}");
    assert!(sql.contains("FROM p._script_j.staged"), "{sql}");
    assert_eq!(steps[1].destination, ["p", "_script_j", "staged"]);
    assert_eq!(steps[1].lifecycle, TableLifecycle::Temporary);
    let p = with_jobs(&Pipeline::default(), &[jobs(vec![script])]);
    assert_eq!(sources(&p, "p.d.kept", "id"), set(&["p.raw.orders.id"]));
    let trace = p.trace_column(&ColumnRef::new("p.d.kept", "id"));
    assert_eq!(trace.hops[1].model, "p._script_j.staged");
}

#[test]
fn procedures_supplied_or_defined_by_another_job_are_inlined() {
    let caller = job(
        "caller",
        "CALL ops.stage('2024-01-01');\nCREATE OR REPLACE TABLE d.report AS SELECT id FROM d.staged;\n",
    );
    let definition = "CREATE OR REPLACE PROCEDURE ops.stage(day STRING)\nBEGIN\n  CREATE OR REPLACE TABLE d.staged AS SELECT id FROM raw.orders WHERE dt = day;\nEND;\n";
    // alone, the CALL is reported and the report step still loads
    let alone = with_jobs(&Pipeline::default(), &[jobs(vec![caller.clone()])]);
    assert!(alone.models.contains_key("p.d.report"));
    assert!(!alone.models.contains_key("p.d.staged"));
    let gaps = codes(&alone, "job_call_not_inlined");
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(
        gaps[0].starts_with("statement 1: ops.stage is not defined"),
        "{gaps:?}"
    );
    assert!(is_asset_failure("job_call_not_inlined"));

    // supplied by the caller
    let procedures = ProcedureSet::from_sql([definition]);
    let (steps, _) = script_steps_with(&caller, &procedures);
    assert_eq!(steps[0].destination, ["p", "d", "staged"]);
    assert!(script_call_gaps(&caller, &procedures).is_empty());
    let supplied = with_jobs_and_procedures(
        &Pipeline::default(),
        &[jobs(vec![caller.clone()])],
        &procedures,
    );
    assert!(supplied.upstream()["p.d.report"].contains("p.d.staged"));
    assert!(codes(&supplied, "job_call_not_inlined").is_empty());

    // defined by another loaded job (which itself writes nothing)
    let mut definer = job("definitions", definition);
    definer.steps = None;
    let both = with_jobs(
        &Pipeline::default(),
        &[jobs(vec![caller]), jobs(vec![definer])],
    );
    assert!(both.upstream()["p.d.report"].contains("p.d.staged"));
    assert_eq!(
        sources(&both, "p.d.report", "id"),
        set(&["p.raw.orders.id"])
    );
}

#[test]
fn calls_that_cannot_be_inlined_are_gaps_and_the_rest_still_loads() {
    let script = job(
        "j",
        "CREATE PROCEDURE d.load(day DATE) BEGIN CREATE OR REPLACE TABLE d.x AS SELECT 1 AS id; END;
CREATE OR REPLACE TABLE d.a AS SELECT id FROM raw.orders;
CALL d.load((SELECT MAX(dt) FROM raw.orders));
CALL d.load();
EXECUTE IMMEDIATE 'CREATE TABLE d.hidden AS SELECT 1 AS id';
CREATE OR REPLACE TABLE d.c AS SELECT id FROM d.a;
",
    );
    let gaps = script_call_gaps(&script, &ProcedureSet::new());
    assert_eq!(gaps.len(), 2, "{gaps:?}");
    assert!(gaps[0].starts_with("statement 3: argument 1"), "{gaps:?}");
    assert!(
        gaps[1].contains("takes 1 argument(s) and the call gives 0"),
        "{gaps:?}"
    );
    let p = with_jobs(&Pipeline::default(), &[jobs(vec![script])]);
    assert!(p.models.contains_key("p.d.a"));
    assert!(p.models.contains_key("p.d.c"));
    assert!(!p.models.contains_key("p.d.x"));
    assert!(p.upstream()["p.d.c"].contains("p.d.a"));
    assert_eq!(codes(&p, "job_call_not_inlined").len(), 2);
    // the CALLs kept as written keep the definition they need in the later step
    assert!(p.models["p.d.c"].sql.contains("PROCEDURE d.load"));
}

#[test]
fn nested_and_recursive_calls() {
    let script = job(
        "j",
        "CREATE PROCEDURE d.inner(n INT64) BEGIN CREATE OR REPLACE TABLE d.deep AS SELECT n AS v, id FROM raw.t; END;
CREATE PROCEDURE d.outer() BEGIN CALL d.inner(1); CALL d.outer(); END;
CALL d.outer();
",
    );
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].destination, ["p", "d", "deep"]);
    assert_eq!(steps[0].statement, 4);
    assert!(
        steps[0].sql.contains("DECLARE n INT64 DEFAULT 1;"),
        "{}",
        steps[0].sql
    );
    let gaps = script_call_gaps(&script, &ProcedureSet::new());
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(
        gaps[0].starts_with("statement 4, in d.outer: statement ") && gaps[0].contains("recursive"),
        "{gaps:?}"
    );
}

#[test]
fn manifest_steps_may_name_a_table_a_call_writes() {
    let manifest = r#"
defaults: {project: p, dataset: d}
jobs:
  - job_id: caller
    script: |
      CALL d.stage('2024-01-01');
      CREATE OR REPLACE TABLE d.report AS SELECT id FROM d.staged;
    steps:
      - {step: 1, destination: d.staged}
      - {step: 2, statement: 2}
  - job_id: definitions
    script: |
      CREATE OR REPLACE PROCEDURE d.stage(day STRING)
      BEGIN
        CREATE OR REPLACE TABLE d.staged AS SELECT id FROM raw.orders WHERE dt = day;
      END;
      CREATE OR REPLACE TABLE d.other AS SELECT 1 AS id;
"#;
    let set = parse_manifest_str(manifest, "jobs.yaml").expect("valid manifest");
    let p = with_jobs(&Pipeline::default(), &[set]);
    assert_eq!(p.models["p.d.staged"].job_id.as_deref(), Some("caller"));
    assert_eq!(p.models["p.d.staged"].job_step, Some(1));
    assert!(p.upstream()["p.d.report"].contains("p.d.staged"));
    assert_eq!(sources(&p, "p.d.report", "id"), set_of("p.raw.orders.id"));
}

fn set_of(one: &str) -> BTreeSet<String> {
    set(&[one])
}

#[test]
fn scripts_without_procedures_read_as_before() {
    let script = job(
        "j",
        "CREATE TEMP TABLE s AS SELECT id FROM raw.o;\nCREATE OR REPLACE TABLE d.t AS SELECT id FROM s;\n",
    );
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty());
    assert_eq!(
        steps[0].sql,
        "                                           ;\nCREATE OR REPLACE TABLE p.d.t AS SELECT id FROM p._script_j.s;\n"
    );
    // the temporary table is a step of its own, read by its script-local key
    assert_eq!(steps[1].destination, ["p", "_script_j", "s"]);
    assert_eq!(
        steps[1].sql,
        "CREATE TEMP TABLE s AS SELECT id FROM p.raw.o;\n                                               ;\n\n;SELECT * FROM s"
    );
    assert_eq!(
        script_steps_with(&script, &ProcedureSet::new()),
        (steps, problems)
    );
}

#[test]
fn a_supplied_procedure_can_use_the_calling_scripts_scalar_function() {
    let definitions = ProcedureSet::from_sql([
        "CREATE PROCEDURE ops.load() BEGIN CREATE TABLE d.cleaned AS SELECT normalize_name(name) AS name FROM raw.names; END;",
    ]);
    let sql = "CREATE TEMP FUNCTION normalize_name(x STRING) AS (UPPER(TRIM(x))); CALL ops.load();";
    let inline = Pipeline::from_sql_with_procedures(sql, None, &definitions);
    let loaded = with_jobs_and_procedures(
        &Pipeline::default(),
        &[jobs(vec![job("clean", sql)])],
        &definitions,
    );
    for (pipeline, key) in [(&inline, "d.cleaned"), (&loaded, "p.d.cleaned")] {
        let expansion = pipeline.modeled_functions(key).unwrap();
        assert_eq!(expansion.modeled.get("normalize_name"), Some(&1));
    }
}
