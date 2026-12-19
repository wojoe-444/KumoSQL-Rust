//! Column lineage through multi-statement, multi-table BigQuery scripts read from job history:
//! a table the script writes, reads and drops (temporary or real) is traced through, never an
//! end, whatever the script's control flow, its job-history destination or its child jobs.

use kumosql_pipeline::job_sql::{parse_job_history_str, with_jobs, with_jobs_and_procedures};
use kumosql_pipeline::procedures::ProcedureSet;
use kumosql_pipeline::*;
use serde_json::{json, Value};

const DAY: &str = "2026-11-01T06:00:00Z";

fn dest(table: &str) -> Value {
    let p: Vec<&str> = table.split('.').collect();
    json!({"project_id": p[0], "dataset_id": p[1], "table_id": p[2]})
}

/// One job-history row.
fn row(id: &str, kind: &str, destination: Option<&str>, query: &str, time: &str) -> Value {
    json!({
        "job_id": id,
        "creation_time": time,
        "project_id": "proj",
        "statement_type": kind,
        "destination_table": destination.map(dest),
        "query": query,
    })
}

/// A child job of a script parent.
fn child(parent: &str, n: usize, kind: &str, destination: Option<&str>, query: &str) -> Value {
    let mut r = row(
        &format!("{parent}_{n}"),
        kind,
        destination,
        query,
        &format!("2026-11-01T06:00:{n:02}Z"),
    );
    r["parent_job_id"] = json!(parent);
    r
}

fn script(text: &str) -> Vec<Value> {
    vec![row("job1", "SCRIPT", None, text, DAY)]
}

fn pipeline(rows: Vec<Value>) -> Pipeline {
    let set = parse_job_history_str(&Value::Array(rows).to_string(), "history.json").unwrap();
    with_jobs(&Pipeline::default(), &[set])
}

fn options() -> TraceOptions {
    TraceOptions::new().with_roots(RootSet::from_patterns(["proj.raw.*"]))
}

/// The trace of `table.column` is complete and ends exactly at `expected` (raw columns).
#[track_caller]
fn assert_traces(p: &Pipeline, table: &str, column: &str, expected: &[&str]) {
    let trace = p.trace_column_with(&ColumnRef::new(table, column), &options());
    let sources: Vec<String> = trace.sources.iter().map(|s| s.to_string()).collect();
    let mut want: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
    want.sort();
    let ends: Vec<String> = trace
        .ends
        .iter()
        .map(|(c, e)| format!("{c}={e:?}"))
        .collect();
    let hops: Vec<String> = trace.hops.iter().map(|h| h.column.to_string()).collect();
    assert!(
        trace.complete() && sources == want,
        "{table}.{column}: complete={} sources={sources:?} want={want:?}\n ends={ends:?}\n unknown={:?}\n hops={hops:?}\n models={:?}",
        trace.complete(),
        trace.unknown,
        p.models.keys().collect::<Vec<_>>()
    );
}

/// Also through a downstream reader of the table (not a job: a model of the project).
#[track_caller]
fn assert_reader_traces(rows: Vec<Value>, table: &str, column: &str, expected: &[&str]) {
    let set = parse_job_history_str(&Value::Array(rows).to_string(), "history.json").unwrap();
    let base = Pipeline::from_sql([(
        "proj.mart.out",
        format!("SELECT {column} FROM `{table}`").as_str(),
    )]);
    let p = with_jobs(&base, &[set]);
    assert_traces(&p, "proj.mart.out", column, expected);
}

const SRC_TOTAL: &str = "proj.raw.src.total";
const SRC_OID: &str = "proj.raw.src.oid";
const CUST_NAME: &str = "proj.raw.cust.name";

// ------------------------------------------------------------------ control flow

#[test]
fn begin_end_block_with_temp_and_drop() {
    let text = "DECLARE d DATE DEFAULT CURRENT_DATE();
BEGIN
  CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
  CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
END;
DROP TABLE IF EXISTS a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_reader_traces(script(text), "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn transaction_delete_then_insert() {
    let text = "BEGIN TRANSACTION;
DELETE FROM `proj.s.t` WHERE id IN (SELECT oid FROM `proj.raw.src`);
INSERT INTO `proj.s.t` (id, amount) SELECT oid, total FROM `proj.raw.src`;
COMMIT TRANSACTION;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn if_branches_write_the_same_table() {
    let text = "DECLARE full_load BOOL DEFAULT FALSE;
IF full_load THEN
  CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
ELSEIF EXTRACT(DAY FROM CURRENT_DATE()) = 1 THEN
  INSERT INTO `proj.s.t` (id, amount) SELECT oid, total * 2 FROM `proj.raw.src`;
ELSE
  INSERT INTO `proj.s.t` (id, amount) SELECT oid, rate FROM `proj.raw.fx`;
END IF;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

#[test]
fn if_branches_write_different_tables_from_one_temp() {
    let text = "CREATE TEMP TABLE staged AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
IF (SELECT COUNT(*) FROM staged) > 0 THEN
  CREATE OR REPLACE TABLE `proj.s.a` AS SELECT id, amount FROM staged;
ELSE
  CREATE OR REPLACE TABLE `proj.s.b` AS SELECT id, amount * 2 AS amount FROM staged;
END IF;
DROP TABLE staged;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.a", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.b", "amount", &[SRC_TOTAL]);
}

#[test]
fn while_loop_fills_a_temp_with_column_list() {
    let text = "DECLARE i INT64 DEFAULT 0;
CREATE TEMP TABLE acc (id INT64, amount NUMERIC);
WHILE i < 3 DO
  INSERT INTO acc SELECT oid, total FROM `proj.raw.src` WHERE MOD(oid, 3) = i;
  SET i = i + 1;
END WHILE;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * FROM acc;
DROP TABLE acc;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "id", &[SRC_OID]);
}

#[test]
fn loop_with_leave_fills_a_real_table() {
    let text = "DECLARE i INT64 DEFAULT 0;
LOOP
  SET i = i + 1;
  IF i > 3 THEN LEAVE; END IF;
  INSERT INTO `proj.s.t` (id, amount) SELECT oid, total FROM `proj.raw.src` WHERE MOD(oid, 3) = i;
END LOOP;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn for_in_select_fills_a_temp_then_a_table() {
    let text = "CREATE TEMP TABLE acc (id INT64, amount NUMERIC);
FOR r IN (SELECT DISTINCT cid FROM `proj.raw.cust`) DO
  INSERT INTO acc (id, amount) SELECT oid, total FROM `proj.raw.src` WHERE cust = r.cid;
END FOR;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM acc;
DROP TABLE acc;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn exception_handler_writes_its_own_table() {
    let text = "BEGIN
  CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
  INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM a;
EXCEPTION WHEN ERROR THEN
  INSERT INTO `proj.s.errors` (msg) VALUES (@@error.message);
END;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ temporary objects

#[test]
fn temp_function_in_a_script() {
    let text = "CREATE TEMP FUNCTION dbl(x NUMERIC) AS (x * 2);
CREATE TEMP TABLE a AS SELECT oid AS id, dbl(total) AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn temp_with_column_list_then_insert_by_position() {
    let text = "CREATE TEMP TABLE a (id INT64, amount NUMERIC);
INSERT INTO a SELECT oid, total FROM `proj.raw.src`;
INSERT INTO `proj.s.t` SELECT * FROM a;
DROP TABLE a;";
    let mut rows = script(text);
    // the target's columns are known from an earlier job
    rows.insert(
        0,
        row(
            "ddl",
            "CREATE_TABLE",
            Some("proj.s.t"),
            "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
            "2026-10-01T00:00:00Z",
        ),
    );
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn temp_replaced_with_a_different_shape() {
    let text =
        "CREATE OR REPLACE TEMP TABLE x AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.a` AS SELECT id, amount FROM x;
CREATE OR REPLACE TEMP TABLE x AS SELECT cid AS id, name FROM `proj.raw.cust`;
CREATE OR REPLACE TABLE `proj.s.b` AS SELECT id, name FROM x;
DROP TABLE x;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.a", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.b", "name", &[CUST_NAME]);
    assert_traces(&p, "proj.s.b", "id", &["proj.raw.cust.cid"]);
}

#[test]
fn temp_dropped_and_created_again() {
    let text = "CREATE TEMP TABLE x AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.a` AS SELECT * FROM x;
DROP TABLE x;
CREATE TEMP TABLE x AS SELECT cid AS id, name FROM `proj.raw.cust`;
CREATE OR REPLACE TABLE `proj.s.b` AS SELECT * FROM x;
DROP TABLE x;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.a", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.b", "name", &[CUST_NAME]);
}

#[test]
fn temporary_keyword_and_session_prefix() {
    let text =
        "CREATE TEMPORARY TABLE Staged AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM _SESSION.staged;
DROP TABLE staged;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ real staging tables

#[test]
fn drop_if_exists_prelude_and_drop_at_end_with_star() {
    let text = "DROP TABLE IF EXISTS `proj.s.stage`;
CREATE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_reader_traces(script(text), "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn star_except_and_qualified_star_through_dropped_tables() {
    let text = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount, cust FROM `proj.raw.src`;
CREATE TEMP TABLE c AS SELECT cid, name FROM `proj.raw.cust`;
CREATE OR REPLACE TABLE `proj.s.t` AS
  SELECT s.* EXCEPT (cust), c.* EXCEPT (cid) FROM `proj.s.stage` s JOIN c ON s.cust = c.cid;
DROP TABLE `proj.s.stage`;
DROP TABLE c;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
}

#[test]
fn final_table_joins_three_intermediates() {
    let text = "CREATE TEMP TABLE o AS SELECT oid, cust, total FROM `proj.raw.src`;
CREATE TEMP TABLE c AS SELECT cid, name FROM `proj.raw.cust`;
CREATE OR REPLACE TABLE `proj.s.stage_fx` AS SELECT cur, rate FROM `proj.raw.fx`;
CREATE OR REPLACE TABLE `proj.s.t` AS
  SELECT o.oid AS id, o.total * f.rate AS amount, c.name
  FROM o JOIN c ON o.cust = c.cid CROSS JOIN `proj.s.stage_fx` f;
DROP TABLE `proj.s.stage_fx`;
DROP TABLE o;
DROP TABLE c;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
    assert_reader_traces(script(text), "proj.s.t", "name", &[CUST_NAME]);
}

#[test]
fn staging_created_in_dataset_relative_names() {
    // `dataset.table` names, the project from the job
    let text = "CREATE OR REPLACE TABLE s.stage AS SELECT oid AS id, total AS amount FROM raw.src;
CREATE OR REPLACE TABLE s.t AS SELECT * FROM s.stage;
DROP TABLE s.stage;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ dynamic SQL and calls

#[test]
fn execute_immediate_of_a_literal() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
EXECUTE IMMEDIATE \"CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a\";
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn execute_immediate_of_a_constant_variable() {
    let text = "DECLARE q STRING DEFAULT 'INSERT INTO `proj.s.t` (id, amount) SELECT oid, total FROM `proj.raw.src`';
EXECUTE IMMEDIATE q;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn call_of_a_procedure_defined_in_the_script() {
    let text = "CREATE OR REPLACE PROCEDURE `proj.s.build`()
BEGIN
  CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
  CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
  DROP TABLE a;
END;
CALL `proj.s.build`();
CREATE OR REPLACE TABLE `proj.s.u` AS SELECT id, amount FROM `proj.s.t`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.u", "amount", &[SRC_TOTAL]);
}

#[test]
fn call_of_a_loaded_procedure_reading_a_script_temp() {
    let procedures = ProcedureSet::from_sql(["CREATE OR REPLACE PROCEDURE `proj.s.load_t`()
BEGIN
  CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
  INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM `proj.s.stage`;
  DROP TABLE `proj.s.stage`;
END;"]);
    let text = "CALL `proj.s.load_t`();
CREATE OR REPLACE TABLE `proj.s.u` AS SELECT id, amount FROM `proj.s.t`;";
    let set =
        parse_job_history_str(&Value::Array(script(text)).to_string(), "history.json").unwrap();
    let p = with_jobs_and_procedures(&Pipeline::default(), &[set], &procedures);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.u", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ default dataset

#[test]
fn set_default_dataset_and_unqualified_names() {
    let text = "SET @@dataset_id = 's';
CREATE OR REPLACE TABLE stage AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE t AS SELECT id, amount FROM stage;
DROP TABLE stage;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_reader_traces(script(text), "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ replace patterns

#[test]
fn truncate_then_insert_in_a_script() {
    let text = "TRUNCATE TABLE `proj.s.t`;
INSERT INTO `proj.s.t` (id, amount) SELECT oid, total FROM `proj.raw.src`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn delete_then_insert_upsert_from_a_temp() {
    let text = "CREATE TEMP TABLE changes AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
DELETE FROM `proj.s.t` WHERE id IN (SELECT id FROM changes);
INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM changes;
DROP TABLE changes;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn merge_from_a_dropped_staging_table() {
    let text = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
MERGE `proj.s.t` T USING `proj.s.stage` S ON T.id = S.id
  WHEN MATCHED THEN UPDATE SET amount = S.amount
  WHEN NOT MATCHED THEN INSERT (id, amount) VALUES (S.id, S.amount);
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn table_built_under_a_new_name_then_renamed() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t_new` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
DROP TABLE IF EXISTS `proj.s.t`;
ALTER TABLE `proj.s.t_new` RENAME TO t;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_reader_traces(script(text), "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ the history row

const TWO_TABLES: &str = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE TEMP TABLE tmp AS SELECT id, amount * 2 AS amount FROM `proj.s.stage`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM tmp;
INSERT INTO `proj.s.other` (id, amount) SELECT id, amount FROM `proj.s.stage`;
DROP TABLE tmp;
DROP TABLE `proj.s.stage`;";

#[test]
fn script_row_names_a_temporary_destination() {
    for destination in ["proj._script1f3a.anon", "proj._0a1b2c.anon123"] {
        let rows = vec![row("job1", "SCRIPT", Some(destination), TWO_TABLES, DAY)];
        let p = pipeline(rows);
        assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
        assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
    }
}

#[test]
fn script_row_names_one_of_its_tables() {
    for destination in ["proj.s.t", "proj.s.other", "proj.s.stage"] {
        let rows = vec![row("job1", "SCRIPT", Some(destination), TWO_TABLES, DAY)];
        let p = pipeline(rows.clone());
        assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
        assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
        assert_reader_traces(rows, "proj.s.other", "amount", &[SRC_TOTAL]);
    }
}

#[test]
fn script_row_with_another_statement_type() {
    // some exports leave the parent's statement type empty or name its last statement
    for kind in ["", "DROP_TABLE", "CREATE_TABLE_AS_SELECT"] {
        let rows = vec![row("job1", kind, None, TWO_TABLES, DAY)];
        let p = pipeline(rows);
        assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
        assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
    }
}

/// The parent row and one child row per statement, as INFORMATION_SCHEMA.JOBS lists them.
fn with_children(parent_text: &str) -> Vec<Value> {
    vec![
        row("job1", "SCRIPT", None, parent_text, DAY),
        child(
            "job1",
            1,
            "CREATE_TABLE_AS_SELECT",
            Some("proj.s.stage"),
            "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`",
        ),
        child(
            "job1",
            2,
            "CREATE_TABLE_AS_SELECT",
            Some("proj._script1f3a.tmp"),
            "CREATE TEMP TABLE tmp AS SELECT id, amount * 2 AS amount FROM `proj.s.stage`",
        ),
        child(
            "job1",
            3,
            "CREATE_TABLE_AS_SELECT",
            Some("proj.s.t"),
            "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM tmp",
        ),
        child(
            "job1",
            4,
            "INSERT",
            Some("proj.s.other"),
            "INSERT INTO `proj.s.other` (id, amount) SELECT id, amount FROM `proj.s.stage`",
        ),
        child(
            "job1",
            5,
            "DROP_TABLE",
            Some("proj._script1f3a.tmp"),
            "DROP TABLE tmp",
        ),
        child(
            "job1",
            6,
            "DROP_TABLE",
            Some("proj.s.stage"),
            "DROP TABLE `proj.s.stage`",
        ),
    ]
}

#[test]
fn parent_and_child_rows_are_one_script() {
    let rows = with_children(TWO_TABLES);
    let set = parse_job_history_str(&Value::Array(rows.clone()).to_string(), "h.json").unwrap();
    assert_eq!(set.scripts.len(), 1, "{:?}", set.summary);
    assert!(set.unread.is_empty());
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
    assert_eq!(p.models["proj.s.t"].job_id.as_deref(), Some("job1"));
}

#[test]
fn child_rows_without_their_parent_are_one_script() {
    let mut rows = with_children(TWO_TABLES);
    rows.remove(0);
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
}

#[test]
fn child_rows_under_a_parent_with_no_text() {
    let p = pipeline(with_children(""));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
}

#[test]
fn script_run_on_several_days_folds() {
    let mut rows = Vec::new();
    for (n, day) in ["2026-11-01", "2026-11-02", "2026-11-03"]
        .iter()
        .enumerate()
    {
        let mut more = with_children(TWO_TABLES);
        for r in &mut more {
            let id = r["job_id"]
                .as_str()
                .unwrap()
                .replace("job1", &format!("run{n}"));
            r["job_id"] = json!(id);
            if r.get("parent_job_id").is_some() {
                r["parent_job_id"] = json!(format!("run{n}"));
            }
            r["creation_time"] = json!(format!("{day}T06:00:00Z"));
        }
        rows.extend(more);
    }
    let p = pipeline(rows.clone());
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.other", "amount", &[SRC_TOTAL]);
    assert_reader_traces(rows, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn two_scripts_write_the_same_table() {
    let rows = vec![
        row(
            "nightly",
            "SCRIPT",
            None,
            "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;",
            DAY,
        ),
        row(
            "backfill",
            "SCRIPT",
            None,
            "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, rate AS amount FROM `proj.raw.fx`;
INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;",
            "2026-11-02T06:00:00Z",
        ),
    ];
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

// ------------------------------------------------------------------ updates on the way

#[test]
fn update_from_a_temp_then_drop() {
    let text = "CREATE TEMP TABLE fx AS SELECT cur, rate FROM `proj.raw.fx`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount, cur FROM `proj.raw.src`;
UPDATE `proj.s.t` t SET amount = t.amount * fx.rate FROM fx WHERE t.cur = fx.cur;
DROP TABLE fx;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

#[test]
fn ctas_with_column_list_temp() {
    let text =
        "CREATE TEMP TABLE a (id INT64, amount NUMERIC) AS SELECT oid, total FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn create_if_not_exists_then_insert_star_from_dropped_stage() {
    let text = "CREATE TABLE IF NOT EXISTS `proj.s.t` (id INT64, amount NUMERIC);
CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
INSERT INTO `proj.s.t` SELECT * FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ more shapes

#[test]
fn real_staging_table_replaced_with_a_different_shape() {
    let text = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.a` AS SELECT id, amount FROM `proj.s.stage`;
CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT cid AS id, name FROM `proj.raw.cust`;
CREATE OR REPLACE TABLE `proj.s.b` AS SELECT id, name FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.a", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.a", "id", &[SRC_OID]);
    assert_traces(&p, "proj.s.b", "name", &[CUST_NAME]);
    assert_traces(&p, "proj.s.b", "id", &["proj.raw.cust.cid"]);
}

#[test]
fn two_scripts_share_a_staging_name_with_different_shapes() {
    let rows = vec![
        row(
            "orders_job",
            "SCRIPT",
            None,
            "CREATE OR REPLACE TABLE `proj.s.scratch` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.a` AS SELECT id, amount FROM `proj.s.scratch`;
DROP TABLE `proj.s.scratch`;",
            DAY,
        ),
        row(
            "customers_job",
            "SCRIPT",
            None,
            "CREATE OR REPLACE TABLE `proj.s.scratch` AS SELECT cid AS id, name FROM `proj.raw.cust`;
CREATE OR REPLACE TABLE `proj.s.b` AS SELECT id, name FROM `proj.s.scratch`;
DROP TABLE `proj.s.scratch`;",
            "2026-11-01T07:00:00Z",
        ),
    ];
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.a", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.a", "id", &[SRC_OID]);
    assert_traces(&p, "proj.s.b", "name", &[CUST_NAME]);
    assert_traces(&p, "proj.s.b", "id", &["proj.raw.cust.cid"]);
}

#[test]
fn star_of_a_declared_root_through_temp_and_dropped_stage() {
    let text = "CREATE TEMP TABLE a AS SELECT * FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT * FROM a;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * EXCEPT (cust) FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;
DROP TABLE a;";
    let mut schema = SourceSchema::new();
    schema.insert(
        "proj.raw.src".into(),
        [("oid", "INT64"), ("total", "NUMERIC"), ("cust", "INT64")]
            .into_iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect(),
    );
    let base = Pipeline::from_queries(
        [("proj.mart.out", "SELECT total FROM `proj.s.t`")],
        Some(schema),
    );
    let set =
        parse_job_history_str(&Value::Array(script(text)).to_string(), "history.json").unwrap();
    let p = with_jobs(&base, &[set]);
    assert_traces(&p, "proj.mart.out", "total", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "oid", &[SRC_OID]);
}

#[test]
fn named_columns_over_a_temp_built_with_star() {
    let text = "CREATE TEMP TABLE a AS SELECT * FROM `proj.raw.src` WHERE total > 0;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn star_replace_through_a_temp() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * REPLACE (amount * 2 AS amount) FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "id", &[SRC_OID]);
}

#[test]
fn execute_immediate_creates_a_temp_read_later() {
    let text = "EXECUTE IMMEDIATE \"CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`\";
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn execute_immediate_format_with_constant_table_name() {
    let text = "DECLARE target STRING DEFAULT 'proj.s.t';
EXECUTE IMMEDIATE FORMAT(\"CREATE OR REPLACE TABLE `%s` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`\", target);";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn execute_immediate_concatenation_of_literals() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
EXECUTE IMMEDIATE \"CREATE OR REPLACE TABLE `proj.s.t` AS \" || \"SELECT id, amount FROM a\";
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn parent_hiding_work_is_read_from_its_children() {
    let rows = vec![
        row("job1", "SCRIPT", None, "CALL `proj.s.not_loaded`();", DAY),
        child(
            "job1",
            1,
            "CALL",
            None,
            "CALL `proj.s.not_loaded`()",
        ),
        child(
            "job1",
            2,
            "CREATE_TABLE_AS_SELECT",
            Some("proj.s.stage"),
            "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`",
        ),
        child(
            "job1",
            3,
            "CREATE_TABLE_AS_SELECT",
            Some("proj.s.t"),
            "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * FROM `proj.s.stage`",
        ),
        child("job1", 4, "DROP_TABLE", Some("proj.s.stage"), "DROP TABLE `proj.s.stage`"),
    ];
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn many_children_with_one_creation_time_keep_their_order() {
    // child job ids end in a statement index; ordered as text, `_10` sorts before `_2`
    let mut rows = vec![];
    let mut statements = vec![
        "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`".to_string(),
    ];
    for n in 0..9 {
        statements.push(format!(
            "CREATE OR REPLACE TABLE `proj.s.side{n}` AS SELECT id FROM `proj.s.stage`"
        ));
    }
    statements
        .push("CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM `proj.s.stage`".into());
    statements.push("DROP TABLE `proj.s.stage`".into());
    for (n, sql) in statements.iter().enumerate() {
        let mut r = row(
            &format!("script_job_abc_{n}"),
            if sql.starts_with("DROP") {
                "DROP_TABLE"
            } else {
                "CREATE_TABLE_AS_SELECT"
            },
            None,
            sql,
            DAY,
        );
        r["parent_job_id"] = json!("script_job_abc");
        rows.push(r);
    }
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn comments_and_strings_with_semicolons() {
    let text = "-- step 1; build the stage (DROP TABLE x; is only a comment)
CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount, ';' AS sep FROM `proj.raw.src`;
/* a block comment; with semicolons; */
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM `proj.s.stage` WHERE sep != 'a;b';
DROP TABLE `proj.s.stage`; -- done";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn create_options_partition_cluster_and_parenthesised_query() {
    let text = "CREATE TEMP TABLE a CLUSTER BY id AS (SELECT oid AS id, total AS amount FROM `proj.raw.src`);
CREATE OR REPLACE TABLE `proj.s.t` PARTITION BY DATE(ts) CLUSTER BY id OPTIONS (description = 'x') AS
  SELECT id, amount, CURRENT_TIMESTAMP() AS ts FROM a;
DROP TABLE _SESSION.a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn insert_and_delete_without_into_and_from() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
DELETE `proj.s.t` WHERE id IN (SELECT id FROM a);
INSERT `proj.s.t` (id, amount) SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn repeat_case_and_labels() {
    let text = "DECLARE i INT64 DEFAULT 0;
CREATE TEMP TABLE acc (id INT64, amount NUMERIC);
outer_loop: REPEAT
  SET i = i + 1;
  CASE
    WHEN i = 1 THEN INSERT INTO acc (id, amount) SELECT oid, total FROM `proj.raw.src`;
    ELSE INSERT INTO acc (id, amount) SELECT oid, rate FROM `proj.raw.fx`;
  END CASE;
  UNTIL i >= 2
END REPEAT outer_loop;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM acc;
DROP TABLE acc;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

#[test]
fn temp_created_inside_if_and_read_after() {
    let text = "DECLARE mode STRING DEFAULT 'a';
IF mode = 'a' THEN
  CREATE TEMP TABLE pick AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
ELSE
  CREATE TEMP TABLE pick AS SELECT oid AS id, rate AS amount FROM `proj.raw.fx`;
END IF;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM pick;
DROP TABLE pick;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

#[test]
fn intermediate_statements_select_assert_and_export() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
ASSERT (SELECT COUNT(*) FROM a) > 0 AS 'empty';
SELECT * FROM a LIMIT 10;
EXPORT DATA OPTIONS (uri = 'gs://b/x/*.csv', format = 'CSV') AS SELECT * FROM a;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn copy_and_clone_of_a_dropped_stage() {
    let text = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.t` COPY `proj.s.stage`;
CREATE OR REPLACE TABLE `proj.s.t2` CLONE `proj.s.stage`;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t2", "amount", &[SRC_TOTAL]);
}

#[test]
fn create_like_then_insert_star_from_dropped_stage() {
    let text = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE TABLE IF NOT EXISTS `proj.s.t` LIKE `proj.s.stage`;
INSERT INTO `proj.s.t` SELECT * FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn insert_without_columns_into_a_table_the_script_built_empty() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount FROM `proj.raw.src` WHERE FALSE;
CREATE TEMP TABLE a AS SELECT oid, total * 2 AS total FROM `proj.raw.src`;
INSERT INTO `proj.s.t` SELECT oid, total FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn ctes_reading_temps_and_a_dropped_stage() {
    let text = "CREATE TEMP TABLE a AS SELECT oid, cust, total FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT cid, name FROM `proj.raw.cust`;
INSERT INTO `proj.s.t` (id, amount, name)
  WITH j AS (SELECT a.oid, a.total, s.name FROM a JOIN `proj.s.stage` s ON a.cust = s.cid)
  SELECT oid, total, name FROM j;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
}

#[test]
fn merge_into_a_temp_then_build_a_table() {
    let text = "CREATE TEMP TABLE a (id INT64, amount NUMERIC);
MERGE a T USING `proj.raw.src` S ON T.id = S.oid
  WHEN NOT MATCHED THEN INSERT (id, amount) VALUES (S.oid, S.total);
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn staging_built_by_one_script_dropped_by_the_next() {
    let rows = vec![
        row(
            "prep",
            "SCRIPT",
            None,
            "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;",
            DAY,
        ),
        row(
            "build",
            "SCRIPT",
            None,
            "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM `proj.s.stage`;
DROP TABLE `proj.s.stage`;",
            "2026-11-01T07:00:00Z",
        ),
    ];
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn final_select_with_a_history_destination() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
SELECT id, amount FROM a;";
    let rows = vec![row("job1", "SCRIPT", Some("proj.s.t"), text, DAY)];
    let p = pipeline(rows);
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

// ------------------------------------------------------------------ values through variables and loops

#[test]
fn execute_immediate_with_using_parameters() {
    let text = "DECLARE since INT64 DEFAULT 10;
CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
EXECUTE IMMEDIATE \"INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM a WHERE id > ?\" USING since;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn execute_immediate_with_named_using_parameters_as_values() {
    let text =
        "DECLARE q STRING DEFAULT 'INSERT INTO `proj.s.t` (id, amount) VALUES (@id, @amount)';
DECLARE grand NUMERIC;
SET grand = (SELECT SUM(total) FROM `proj.raw.src`);
EXECUTE IMMEDIATE q USING 1 AS id, grand AS amount;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn execute_immediate_with_using_values_that_do_not_fit_is_a_gap() {
    // two parameters, one value: the statement is not read, and the table's writer is a gap
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
EXECUTE IMMEDIATE \"INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM a WHERE id > ? AND id < ?\" USING 10;
DROP TABLE a;";
    let p = pipeline(script(text));
    let trace = p.trace_column_with(&ColumnRef::new("proj.s.t", "amount"), &options());
    assert!(!trace.complete(), "{:?}", trace.sources);
    let writers = p.table_writers("proj.s.t").expect("an untraced writer");
    assert!(
        writers
            .untraced
            .iter()
            .any(|u| u.reason == WriterGap::DynamicSql),
        "{:?}",
        writers.untraced
    );
    assert!(p
        .diagnostics
        .iter()
        .all(|d| !d.message.contains("SELECT id, amount")));
}

#[test]
fn for_loop_row_values_inserted() {
    let text = "FOR r IN (SELECT oid, total FROM `proj.raw.src`) DO
  INSERT INTO `proj.s.t` (id, amount) VALUES (r.oid, r.total);
END FOR;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn for_loop_row_values_selected_with_other_tables() {
    let text = "FOR r IN (SELECT cid, name FROM `proj.raw.cust`) DO
  INSERT INTO `proj.s.t` (id, amount, name) SELECT oid, total, r.name FROM `proj.raw.src` WHERE cust = r.cid;
END FOR;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
}

#[test]
fn for_loop_row_values_set_by_update() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, CAST(NULL AS STRING) AS name FROM `proj.raw.src`;
FOR r IN (SELECT cid, name FROM `proj.raw.cust`) DO
  UPDATE `proj.s.t` SET name = r.name WHERE id = r.cid;
END FOR;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
}

#[test]
fn nested_for_loops_read_the_outer_row_in_the_inner_query() {
    let text = "FOR c IN (SELECT cid FROM `proj.raw.cust`) DO
  FOR r IN (SELECT oid, total FROM `proj.raw.src` WHERE cust = c.cid) DO
    INSERT INTO `proj.s.t` (id, amount) VALUES (r.oid, r.total);
  END FOR;
END FOR;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn for_loop_row_values_set_by_merge() {
    // the MERGE is read as the fills it equals, and those over the loop's rows
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
FOR r IN (SELECT cid, name FROM `proj.raw.cust`) DO
  MERGE `proj.s.t` t USING `proj.raw.src` s ON t.id = s.oid
  WHEN MATCHED THEN UPDATE SET amount = r.name;
END FOR;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, CUST_NAME]);
}

#[test]
fn variable_set_from_a_query_then_inserted() {
    let text = "DECLARE grand NUMERIC;
SET grand = (SELECT SUM(total) FROM `proj.raw.src`);
INSERT INTO `proj.s.t` (id, amount) VALUES (1, grand);
CREATE OR REPLACE TABLE `proj.s.u` AS SELECT oid AS id, grand AS amount FROM `proj.raw.src`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.u", "amount", &[SRC_TOTAL]);
}

#[test]
fn temp_created_by_a_called_procedure_is_read_after_the_call() {
    let text = "CREATE OR REPLACE PROCEDURE `proj.s.prep`()
BEGIN
  CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
END;
CALL `proj.s.prep`();
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn merge_insert_row_from_a_dropped_stage() {
    let text = "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE TABLE IF NOT EXISTS `proj.s.t` (id INT64, amount NUMERIC);
MERGE `proj.s.t` T USING `proj.s.stage` S ON T.id = S.id
  WHEN MATCHED THEN UPDATE SET amount = S.amount
  WHEN NOT MATCHED THEN INSERT ROW;
DROP TABLE `proj.s.stage`;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn table_altered_then_updated_in_the_script() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount, cust FROM `proj.raw.src`;
ALTER TABLE `proj.s.t` ADD COLUMN IF NOT EXISTS name STRING;
UPDATE `proj.s.t` t SET name = c.name FROM `proj.raw.cust` c WHERE t.cust = c.cid;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
}

#[test]
fn temp_altered_then_updated() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount, cust FROM `proj.raw.src`;
ALTER TABLE a ADD COLUMN name STRING;
UPDATE a SET name = c.name FROM `proj.raw.cust` c WHERE a.cust = c.cid;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount, name FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
}

/// The output columns of `table`'s model, in lower case and sorted.
#[track_caller]
fn columns_of(p: &Pipeline, table: &str) -> Vec<String> {
    let mut columns: Vec<String> = p
        .output_columns(table)
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    columns.sort();
    columns
}

#[test]
fn table_altered_then_updated_is_read_downstream() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount, cust FROM `proj.raw.src`;
ALTER TABLE `proj.s.t` ADD COLUMN name STRING;
UPDATE `proj.s.t` t SET name = c.name FROM `proj.raw.cust` c WHERE t.cust = c.cid;";
    assert_reader_traces(script(text), "proj.s.t", "name", &[CUST_NAME]);
    assert_reader_traces(script(text), "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn temp_column_renamed_then_updated() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amt, cur FROM `proj.raw.src`;
ALTER TABLE a RENAME COLUMN amt TO amount;
UPDATE a SET amount = a.amount * f.rate FROM `proj.raw.fx` f WHERE a.cur = f.cur;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
    assert_traces(&p, "proj.s.t", "id", &[SRC_OID]);
}

#[test]
fn temp_filled_twice_then_updated_by_its_own_name() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount, cur FROM `proj.raw.src`;
INSERT INTO a (id, amount, cur) SELECT oid, total, cur FROM `proj.raw.src`;
UPDATE a SET amount = a.amount * f.rate FROM `proj.raw.fx` f WHERE a.cur = f.cur;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT id, amount FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

#[test]
fn temp_column_renamed_then_read_with_star() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amt FROM `proj.raw.src`;
ALTER TABLE a RENAME COLUMN IF EXISTS amt TO amount;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_eq!(columns_of(&p, "proj.s.t"), ["amount", "id"]);
}

#[test]
fn table_column_renamed_then_updated() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amt, cur FROM `proj.raw.src`;
ALTER TABLE `proj.s.t` RENAME COLUMN amt TO amount;
UPDATE `proj.s.t` t SET amount = t.amount * f.rate FROM `proj.raw.fx` f WHERE t.cur = f.cur;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
    assert_eq!(columns_of(&p, "proj.s.t"), ["amount", "cur", "id"]);
    assert_reader_traces(
        script(text),
        "proj.s.t",
        "amount",
        &[SRC_TOTAL, "proj.raw.fx.rate"],
    );
}

#[test]
fn temp_column_dropped_then_read_with_star() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount, cust FROM `proj.raw.src`;
ALTER TABLE a DROP COLUMN cust;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * FROM a;
DROP TABLE a;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_eq!(columns_of(&p, "proj.s.t"), ["amount", "id"]);
}

#[test]
fn table_column_dropped_and_another_added_then_updated() {
    let text = "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount, cust, cur FROM `proj.raw.src`;
ALTER TABLE `proj.s.t` DROP COLUMN IF EXISTS cur, ADD COLUMN name STRING;
UPDATE `proj.s.t` t SET name = c.name FROM `proj.raw.cust` c WHERE t.cust = c.cid;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
    assert_traces(&p, "proj.s.t", "name", &[CUST_NAME]);
    assert_eq!(columns_of(&p, "proj.s.t"), ["amount", "cust", "id", "name"]);
}

#[test]
fn temp_with_the_name_of_a_real_table() {
    let text = "CREATE TEMP TABLE orders AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE OR REPLACE TABLE `proj.s.orders` AS SELECT * FROM orders;
INSERT INTO `proj.s.orders` (id, amount) SELECT oid, rate FROM `proj.raw.fx`;
DROP TABLE orders;";
    let p = pipeline(script(text));
    assert_traces(
        &p,
        "proj.s.orders",
        "amount",
        &[SRC_TOTAL, "proj.raw.fx.rate"],
    );
}

#[test]
fn union_of_three_temps_built_with_ctes_and_labels() {
    let text = "blk: BEGIN
  CREATE TEMP TABLE a AS WITH x AS (SELECT oid, total FROM `proj.raw.src`) SELECT oid AS id, total AS amount FROM x;
  CREATE TEMP TABLE b AS SELECT cid AS id, CAST(NULL AS NUMERIC) AS amount FROM `proj.raw.cust`;
  CREATE TEMP TABLE c AS SELECT 0 AS id, rate AS amount FROM `proj.raw.fx`;
END blk;
INSERT INTO `proj.s.t` (id, amount)
  SELECT id, amount FROM a UNION ALL SELECT id, amount FROM b UNION ALL SELECT id, amount FROM c;
DROP TABLE a; DROP TABLE b; DROP TABLE c;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL, "proj.raw.fx.rate"]);
}

#[test]
fn temp_dropped_before_its_reader_is_built() {
    let text = "CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
CREATE TEMP TABLE b AS SELECT * FROM a;
DROP TABLE a;
CREATE OR REPLACE TABLE `proj.s.t` AS SELECT * FROM b;
DROP TABLE b;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}

#[test]
fn return_break_and_raise_in_a_script() {
    let text = "DECLARE n INT64 DEFAULT (SELECT COUNT(*) FROM `proj.raw.src`);
IF n = 0 THEN
  RETURN;
END IF;
CREATE TEMP TABLE a AS SELECT oid AS id, total AS amount FROM `proj.raw.src`;
WHILE TRUE DO
  INSERT INTO `proj.s.t` (id, amount) SELECT id, amount FROM a;
  BREAK;
END WHILE;
IF (SELECT COUNT(*) FROM a) = 0 THEN
  RAISE USING MESSAGE = 'empty';
END IF;";
    let p = pipeline(script(text));
    assert_traces(&p, "proj.s.t", "amount", &[SRC_TOTAL]);
}
