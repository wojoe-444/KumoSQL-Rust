//! Temporary and intermediate tables of scheduled job scripts: each is a model of its own, so a
//! trace shows the whole chain, with the job, the statements that build each table, and whether
//! the table outlives the script.

use kumosql_pipeline::job_sql::{
    parse_job_history_str, script_dataset, script_steps, script_table_key, with_jobs, JobScript,
    JobSet,
};
use kumosql_pipeline::*;
use serde_json::json;

/// A `SCRIPT` parent job and one child job per statement, as a job-history export lists them.
fn script_rows(job_id: &str, time: &str, text: &str) -> Vec<String> {
    let mut rows = vec![json!({
        "job_id": job_id,
        "creation_time": time,
        "project_id": "proj",
        "statement_type": "SCRIPT",
        "query": text,
    })
    .to_string()];
    for (index, statement) in text
        .split(";\n")
        .filter(|s| !s.trim().is_empty())
        .enumerate()
    {
        rows.push(
            json!({
                "job_id": format!("{job_id}_{}", index + 1),
                "parent_job_id": job_id,
                "creation_time": time,
                "project_id": "proj",
                "statement_type": "CREATE_TABLE_AS_SELECT",
                "query": statement,
                "destination_table": {"project_id": "proj", "dataset_id": "_script1f3a", "table_id": "anon"},
            })
            .to_string(),
        );
    }
    rows
}

fn history(scripts: &[(&str, &str, &str)]) -> JobSet {
    let rows: Vec<String> = scripts
        .iter()
        .flat_map(|(id, time, text)| script_rows(id, time, text))
        .collect();
    parse_job_history_str(&rows.join("\n"), "history.jsonl").unwrap()
}

fn joined(scripts: &[(&str, &str, &str)]) -> Pipeline {
    with_jobs(&Pipeline::default(), &[history(scripts)])
}

fn chain(trace: &ColumnTrace) -> Vec<(String, Option<String>, Vec<usize>, TableLifecycle)> {
    trace
        .hops
        .iter()
        .map(|h| {
            (
                h.column.to_string(),
                h.job_id.clone(),
                h.statements.clone(),
                h.lifecycle,
            )
        })
        .collect()
}

fn sources(trace: &ColumnTrace) -> Vec<String> {
    trace.sources.iter().map(|s| s.to_string()).collect()
}

/// No lineage edge of the pipeline ends at a bare (one-part) table name.
fn assert_no_bare_edges(p: &Pipeline) {
    for (column, record) in p.explain_lineage() {
        for source in &record.sources {
            assert!(
                source.table.contains('.'),
                "{column} reads a bare table: {source}"
            );
        }
    }
}

const NESTED: &str = "DECLARE run_day DATE DEFAULT CURRENT_DATE();\n\
CREATE TEMP TABLE staged AS SELECT order_id, customer_id, amount FROM staging.orders WHERE amount > 0;\n\
CREATE TEMP TABLE per_customer AS SELECT customer_id, SUM(amount) AS total FROM staged GROUP BY customer_id;\n\
CREATE OR REPLACE TABLE marts.customer_totals AS SELECT customer_id, total AS lifetime_total FROM per_customer;\n";

#[test]
fn a_nested_chain_of_temporary_tables_is_one_hop_each() {
    let p = joined(&[("nightly_totals", "2026-11-20T06:00:00Z", NESTED)]);
    let staged = script_table_key("proj", "nightly_totals", "staged");
    let per_customer = script_table_key("proj", "nightly_totals", "per_customer");
    assert_eq!(staged, "proj._script_nightly_totals.staged");
    assert!(p.models.contains_key(&staged), "{:?}", p.models.keys());
    assert_eq!(p.models[&per_customer].lifecycle, TableLifecycle::Temporary);

    let trace = p.trace_column(&ColumnRef::new(
        "proj.marts.customer_totals",
        "lifetime_total",
    ));
    let job = Some("nightly_totals".to_string());
    assert_eq!(
        chain(&trace),
        vec![
            (
                "proj.marts.customer_totals.lifetime_total".into(),
                job.clone(),
                vec![4],
                TableLifecycle::Persistent
            ),
            (
                format!("{per_customer}.total"),
                job.clone(),
                vec![3],
                TableLifecycle::Temporary
            ),
            (
                format!("{staged}.amount"),
                job.clone(),
                vec![2],
                TableLifecycle::Temporary
            ),
        ]
    );
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    // each hop says how its table computes the column
    assert_eq!(trace.hops[1].transform, Transform::Aggregated);
    assert_eq!(trace.hops[1].expression.as_deref(), Some("SUM(amount)"));
    // the filter of the first temporary table belongs to its own hop
    assert!(trace.hops[2]
        .filters
        .iter()
        .any(|f| f.condition.contains("amount > 0")));
    assert_no_bare_edges(&p);

    // the trace as JSON carries the statements and the lifecycle
    let row = &trace.to_json()["hops"][1];
    assert_eq!(row["statements"], json!([3]));
    assert_eq!(row["lifecycle"], json!("temporary"));
    assert!(trace.to_json()["hops"][0].get("lifecycle").is_none());
    // and so do the lineage report rows
    let report = p.lineage_report();
    let total = report
        .iter()
        .find(|r| r["node"] == json!(per_customer) && r["column"] == "total")
        .expect("a row for the temporary table");
    assert_eq!(total["job_id"], json!("nightly_totals"));
    assert_eq!(total["lifecycle"], json!("temporary"));
}

#[test]
fn a_temporary_table_filled_by_insert_after_create_traces_every_fill() {
    let text = "CREATE TEMP TABLE events (event_id INT64, amount NUMERIC);\n\
INSERT INTO events SELECT id, amount FROM staging.web_events;\n\
INSERT INTO events (event_id, amount) SELECT event_id, total FROM staging.store_events;\n\
CREATE OR REPLACE TABLE marts.events AS SELECT event_id, amount FROM events;\n";
    let p = joined(&[("events_load", "2026-11-20T06:00:00Z", text)]);
    let events = script_table_key("proj", "events_load", "events");
    let trace = p.trace_column(&ColumnRef::new("proj.marts.events", "amount"));
    assert_eq!(trace.hops.len(), 2, "{:?}", chain(&trace));
    assert_eq!(trace.hops[1].model, events);
    assert_eq!(trace.hops[1].statements, [1, 2, 3]);
    assert_eq!(trace.hops[1].step, p.models[&events].job_step);
    // one logic step per INSERT that fills it
    let scopes: Vec<&str> = trace.hops[1]
        .steps
        .iter()
        .map(|s| s.scope.as_str())
        .collect();
    assert_eq!(scopes.len(), 2, "{:?}", trace.hops[1].steps);
    assert_eq!(
        sources(&trace),
        [
            "proj.staging.store_events.total",
            "proj.staging.web_events.amount"
        ]
    );
}

#[test]
fn scripts_that_use_the_same_temporary_name_do_not_meet() {
    let first = "CREATE TEMP TABLE work AS SELECT id, amount FROM staging.orders;\n\
CREATE OR REPLACE TABLE marts.orders_out AS SELECT id, amount FROM work;\n";
    let second = "CREATE TEMP TABLE work AS SELECT id, refund AS amount FROM staging.refunds;\n\
CREATE OR REPLACE TABLE marts.refunds_out AS SELECT id, amount FROM work;\n";
    let p = joined(&[
        ("orders_job", "2026-11-20T06:00:00Z", first),
        ("refunds_job", "2026-11-20T07:00:00Z", second),
    ]);
    let orders = p.trace_column(&ColumnRef::new("proj.marts.orders_out", "amount"));
    let refunds = p.trace_column(&ColumnRef::new("proj.marts.refunds_out", "amount"));
    assert_eq!(
        orders.hops[1].model,
        script_table_key("proj", "orders_job", "work")
    );
    assert_eq!(
        refunds.hops[1].model,
        script_table_key("proj", "refunds_job", "work")
    );
    assert_eq!(sources(&orders), ["proj.staging.orders.amount"]);
    assert_eq!(sources(&refunds), ["proj.staging.refunds.refund"]);
    assert!(!p
        .diagnostics
        .iter()
        .any(|d| d.code == "job_writer_ambiguous"));
}

#[test]
fn a_bare_name_never_reaches_a_script_local_table() {
    let p = joined(&[("orders_job", "2026-11-20T06:00:00Z", NESTED)]);
    assert_eq!(p.resolve("staged"), None);
    assert_eq!(
        p.resolve("_script_orders_job.staged").as_deref(),
        Some("proj._script_orders_job.staged")
    );
}

#[test]
fn script_datasets_are_stable_and_never_shared() {
    assert_eq!(script_dataset("bquxjob_12ab"), "_script_bquxjob_12ab");
    let dashed = script_dataset("nightly-load");
    let dotted = script_dataset("nightly.load");
    assert!(dashed.starts_with("_script_nightly_load_"), "{dashed}");
    assert_ne!(dashed, dotted);
    assert_ne!(dashed, script_dataset("nightly_load"));
    assert_eq!(dashed, script_dataset("nightly-load"));
    assert_eq!(script_table_key("", "j", "t"), "_script_j.t");
}

#[test]
fn a_temporary_table_read_between_fills_has_a_state_per_read() {
    let text = "CREATE TEMP TABLE batch AS SELECT id, amount FROM staging.orders;\n\
CREATE OR REPLACE TABLE marts.first_pass AS SELECT id, amount FROM batch;\n\
INSERT INTO batch SELECT id, amount FROM staging.late_orders;\n\
CREATE OR REPLACE TABLE marts.second_pass AS SELECT id, amount FROM batch;\n\
CREATE OR REPLACE TEMP TABLE batch AS SELECT id, fee AS amount FROM staging.fees;\n\
CREATE OR REPLACE TABLE marts.third_pass AS SELECT id, amount FROM batch;\n";
    let p = joined(&[("passes", "2026-11-20T06:00:00Z", text)]);
    let trace = |table: &str| p.trace_column(&ColumnRef::new(table, "amount"));
    let first = trace("proj.marts.first_pass");
    let second = trace("proj.marts.second_pass");
    let third = trace("proj.marts.third_pass");
    assert_eq!(
        first.hops[1].model,
        script_table_key("proj", "passes", "batch__1")
    );
    assert_eq!(sources(&first), ["proj.staging.orders.amount"]);
    assert_eq!(
        second.hops[1].model,
        script_table_key("proj", "passes", "batch__3")
    );
    assert_eq!(second.hops[1].statements, [1, 3]);
    assert_eq!(
        sources(&second),
        [
            "proj.staging.late_orders.amount",
            "proj.staging.orders.amount"
        ]
    );
    // CREATE OR REPLACE starts the table again: the last state keeps the plain name
    assert_eq!(
        third.hops[1].model,
        script_table_key("proj", "passes", "batch")
    );
    assert_eq!(third.hops[1].statements, [5]);
    assert_eq!(sources(&third), ["proj.staging.fees.fee"]);
}

#[test]
fn temporary_tables_inside_blocks_and_procedures_are_hops_too() {
    let text = "CREATE TEMP PROCEDURE build_daily()\n\
BEGIN\n\
  CREATE TEMP TABLE day_rows AS SELECT order_day, amount FROM staging.orders;\n\
  CREATE OR REPLACE TABLE marts.daily AS SELECT order_day, SUM(amount) AS revenue FROM day_rows GROUP BY order_day;\n\
END;\n\
BEGIN\n\
  CREATE TEMP TABLE recent AS SELECT id, amount FROM staging.orders WHERE amount > 10;\n\
  IF (SELECT COUNT(*) FROM recent) > 0 THEN\n\
    CREATE OR REPLACE TABLE marts.recent AS SELECT id, amount FROM recent;\n\
  END IF;\n\
END;\n\
CALL build_daily();\n";
    let p = joined(&[("blocks", "2026-11-20T06:00:00Z", text)]);

    let recent = p.trace_column(&ColumnRef::new("proj.marts.recent", "amount"));
    assert_eq!(
        recent.hops[1].model,
        script_table_key("proj", "blocks", "recent")
    );
    assert_eq!(sources(&recent), ["proj.staging.orders.amount"]);

    let daily = p.trace_column(&ColumnRef::new("proj.marts.daily", "revenue"));
    let call = p.models["proj.marts.daily"].job_statements.clone();
    assert_eq!(call.len(), 1, "the CALL builds it");
    assert_eq!(
        daily.hops[1].model,
        script_table_key("proj", "blocks", &format!("call{}__day_rows", call[0]))
    );
    assert_eq!(daily.hops[1].lifecycle, TableLifecycle::Temporary);
    assert_eq!(daily.hops[1].job_id.as_deref(), Some("blocks"));
    assert_eq!(sources(&daily), ["proj.staging.orders.amount"]);
    assert_no_bare_edges(&p);
}

#[test]
fn a_table_created_and_dropped_in_a_script_is_flagged_dropped() {
    let builder = "DROP TABLE IF EXISTS work.order_scratch;\n\
CREATE TABLE work.order_scratch AS SELECT id, amount FROM staging.orders;\n\
INSERT INTO work.order_scratch SELECT id, amount FROM staging.backfill_orders;\n\
CREATE OR REPLACE TABLE marts.orders AS SELECT id, amount FROM work.order_scratch;\n\
DROP TABLE work.order_scratch;\n";
    // a later, different job reads the table the first one built and dropped
    let reader = "CREATE OR REPLACE TABLE marts.order_audit AS SELECT id, amount * 100 AS cents FROM work.order_scratch;\n";
    let p = joined(&[
        ("builder", "2026-11-20T06:00:00Z", builder),
        ("reader", "2026-11-20T09:00:00Z", reader),
    ]);
    let scratch = &p.models["proj.work.order_scratch"];
    assert_eq!(scratch.lifecycle, TableLifecycle::Dropped);
    assert_eq!(scratch.job_id.as_deref(), Some("builder"));
    // the CREATE and the INSERT are one step, read as one query
    assert_eq!(scratch.job_statements, [2, 3]);
    assert!(!p
        .diagnostics
        .iter()
        .any(|d| d.code == "job_writer_ambiguous"));
    // the table the builder keeps is not flagged
    assert_eq!(
        p.models["proj.marts.orders"].lifecycle,
        TableLifecycle::Persistent
    );

    let inside = p.trace_column(&ColumnRef::new("proj.marts.orders", "amount"));
    assert_eq!(inside.hops[1].lifecycle, TableLifecycle::Dropped);
    assert_eq!(
        sources(&inside),
        [
            "proj.staging.backfill_orders.amount",
            "proj.staging.orders.amount"
        ]
    );

    let later = p.trace_column(&ColumnRef::new("proj.marts.order_audit", "cents"));
    let hops = chain(&later);
    assert_eq!(hops[0].1.as_deref(), Some("reader"));
    assert_eq!(
        hops[1],
        (
            "proj.work.order_scratch.amount".to_string(),
            Some("builder".to_string()),
            vec![2, 3],
            TableLifecycle::Dropped
        )
    );
    assert!(later.complete(), "{:?}", later.unknown);
    assert_eq!(later.to_json()["hops"][1]["lifecycle"], json!("dropped"));
}

#[test]
fn a_real_table_defined_with_columns_then_merged_keeps_its_create() {
    let text = "CREATE TABLE work.balances (account_id INT64, balance NUMERIC);\n\
MERGE work.balances b USING staging.ledger l ON b.account_id = l.account_id\n\
  WHEN NOT MATCHED THEN INSERT (account_id, balance) VALUES (l.account_id, l.amount);\n\
CREATE OR REPLACE TABLE marts.balances AS SELECT account_id, balance FROM work.balances;\n\
DROP TABLE work.balances;\n";
    let mut script = JobScript::new("balances", text);
    script.project = "proj".into();
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty(), "{problems:?}");
    let merge = steps
        .iter()
        .find(|s| s.destination.last().map(String::as_str) == Some("balances") && s.statement == 2)
        .expect("the MERGE step");
    assert_eq!(merge.statements, [1, 2]);
    assert_eq!(merge.lifecycle, TableLifecycle::Dropped);
    assert!(merge.sql.contains("CREATE TABLE"), "{}", merge.sql);

    let p = with_jobs(
        &Pipeline::default(),
        &[JobSet {
            source: "folder".into(),
            scripts: vec![script],
            ..JobSet::default()
        }],
    );
    let trace = p.trace_column(&ColumnRef::new("proj.marts.balances", "balance"));
    assert_eq!(sources(&trace), ["proj.staging.ledger.amount"]);
    assert_eq!(trace.hops[1].lifecycle, TableLifecycle::Dropped);
}

#[test]
fn a_temporary_table_changed_by_update_is_a_hop_the_trace_passes() {
    // an UPDATE is read as the MERGE it equals, and that as the fills it equals (see
    // tests/dml_intermediates.rs for MERGE, UPDATE ... FROM and what still cannot be followed)
    let text = "CREATE TEMP TABLE adjusted AS SELECT id, amount FROM staging.orders;\n\
UPDATE adjusted SET amount = amount * 2 WHERE id > 100;\n\
CREATE OR REPLACE TABLE marts.adjusted AS SELECT id, amount FROM adjusted;\n";
    let p = joined(&[("adjust", "2026-11-20T06:00:00Z", text)]);
    let trace = p.trace_column(&ColumnRef::new("proj.marts.adjusted", "amount"));
    let key = script_table_key("proj", "adjust", "adjusted");
    assert_eq!(trace.hops[1].model, key);
    assert_eq!(trace.hops[1].statements, [1, 2]);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    assert_no_bare_edges(&p);
}

#[test]
fn a_temporary_table_whose_columns_are_not_listed_is_read_with_its_reader() {
    // `SELECT *` of a source with no known columns: the temporary table stays in the reader's
    // query, which still traces through it by name
    let text = "CREATE TEMP TABLE copied AS SELECT * FROM staging.orders;\n\
CREATE OR REPLACE TABLE marts.copied AS SELECT id, amount FROM copied;\n";
    let p = joined(&[("copy", "2026-11-20T06:00:00Z", text)]);
    let trace = p.trace_column(&ColumnRef::new("proj.marts.copied", "amount"));
    assert_eq!(trace.hops.len(), 1);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    assert!(!p.models.keys().any(|k| k.contains("_script_")));
    assert_no_bare_edges(&p);
}
