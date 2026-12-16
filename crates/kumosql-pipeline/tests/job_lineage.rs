//! Scheduled-job SQL loaded beside a Dataform project (port of KumoSQL's test_job_lineage.py),
//! and the logic each trace hop carries (expression, grain).

use std::path::{Path, PathBuf};

use kumosql_pipeline::job_sql::{
    load_job_sql, read_manifest, script_steps, with_jobs, JobScript, ManifestStep,
};
use kumosql_pipeline::*;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/job_lineage")
}

fn project() -> Pipeline {
    load_sqlx_project(&fixture().join("dataform"), None).unwrap()
}

fn joined() -> Pipeline {
    with_jobs(&project(), &[load_job_sql(fixture().join("jobs")).unwrap()])
}

fn gap<'a>(p: &'a Pipeline, asset: &str, code: &str) -> Option<&'a PipelineDiagnostic> {
    p.diagnostics
        .iter()
        .find(|d| d.model == asset && d.code == code)
}

#[test]
fn trace_runs_from_a_dataform_model_through_every_job_step() {
    let p = joined();
    let trace = p.trace_column(&ColumnRef::new(
        "shop-analytics.marts.daily_revenue",
        "daily_revenue",
    ));
    let chain: Vec<(String, String, Option<String>, Option<u32>)> = trace
        .hops
        .iter()
        .map(|h| {
            (
                h.model.clone(),
                h.column.column.clone(),
                h.job_id.clone(),
                h.step,
            )
        })
        .collect();
    assert_eq!(
        chain,
        vec![
            (
                "shop-analytics.marts.daily_revenue".into(),
                "daily_revenue".into(),
                None,
                None
            ),
            (
                "shop-legacy.sandbox.orders_daily".into(),
                "revenue".into(),
                Some("daily_orders".into()),
                Some(2)
            ),
            (
                "shop-legacy.sandbox.orders_clean".into(),
                "amount".into(),
                Some("daily_orders".into()),
                Some(1)
            ),
            // the temporary table the first step reads is a hop of its own
            (
                "shop-legacy._script_daily_orders.paid".into(),
                "amount".into(),
                Some("daily_orders".into()),
                Some(3)
            ),
        ]
    );
    assert!(trace.complete(), "{:?}", trace.unknown);
    let sources: Vec<String> = trace.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(sources, ["shop-legacy.raw.orders.amount"]);
    assert_eq!(trace.hops[1].transform, Transform::Aggregated);
    assert_eq!(
        trace.hops[1].aggregation_keys,
        Some(vec!["order_day".to_string()])
    );
    assert_eq!(trace.hops[1].expression.as_deref(), Some("SUM(amount)"));

    let rows = trace.to_json()["hops"].clone();
    assert!(rows[0].get("job_id").is_none() && rows[0].get("step").is_none());
    assert_eq!(
        (rows[1]["job_id"].as_str(), rows[1]["step"].as_u64()),
        (Some("daily_orders"), Some(2))
    );
    // the first hop's WHERE revenue > 0 is named under `where`
    assert!(rows[0]["where"][0]["condition"]
        .as_str()
        .unwrap()
        .contains("revenue > 0"));
}

#[test]
fn job_models_carry_their_job_and_step_and_keep_only_what_they_need() {
    let p = joined();
    let model = &p.models["shop-legacy.sandbox.orders_daily"];
    assert_eq!(
        (model.job_id.as_deref(), model.job_step),
        (Some("daily_orders"), Some(2))
    );
    assert_eq!(model.path.as_deref(), Some("daily_orders.sql"));
    assert!(p.sources.contains_key("shop-legacy.sandbox.orders_daily"));
    let one = &p.models["shop-legacy.sandbox.orders_clean"].sql;
    let two = &model.sql;
    // step 1 reads the temporary table by its script-local key, and keeps the DECLARE
    assert!(one.contains("shop-legacy._script_daily_orders.paid") && one.contains("DECLARE"));
    assert!(!one.contains("CREATE TEMP TABLE"), "{one}");
    assert!(
        !two.contains("paid"),
        "step 2 reads what step 1 wrote: {two}"
    );
    let original = std::fs::read_to_string(fixture().join("jobs/daily_orders.sql")).unwrap();
    assert_eq!(two.matches('\n').count(), original.matches('\n').count());
    // a bare name in a job is the job's dataset, never the project's own model of that name
    let trace = p.trace_column(&ColumnRef::new(
        "shop-legacy.sandbox.orders_daily",
        "revenue",
    ));
    let models: Vec<&str> = trace.hops.iter().map(|h| h.model.as_str()).collect();
    assert_eq!(
        models,
        [
            "shop-legacy.sandbox.orders_daily",
            "shop-legacy.sandbox.orders_clean",
            "shop-legacy._script_daily_orders.paid"
        ]
    );
    assert!(!trace
        .upstream
        .iter()
        .any(|c| c.table == "shop-analytics.marts.orders_clean"));
}

#[test]
fn scheduled_copy_is_a_value_writing_step_and_qualifies_its_source() {
    let mut job = JobScript::new(
        "publish",
        "SELECT pk, COUNT(*) FROM staging GROUP BY 1 HAVING COUNT(*) > 1;
         CREATE OR REPLACE TABLE prod COPY staging;
         DROP TABLE staging;",
    );
    job.project = "p".into();
    job.dataset = "d".into();
    let (steps, problems) = script_steps(&job);
    assert!(problems.is_empty(), "{problems:?}");
    let [step] = steps.as_slice() else {
        panic!("expected only the table copy: {steps:?}");
    };
    assert_eq!(step.statement, 2);
    assert_eq!(step.destination, ["p", "d", "prod"]);
    let analysis = kumosql_sql::analyse_script(&step.sql);
    assert_eq!(analysis.final_target().unwrap().dotted(), "p.d.prod");
    let reads = analysis.final_query().unwrap().referenced_tables();
    assert_eq!(reads[0].dotted(), "p.d.staging");
    assert_eq!(reads.len(), 1);
}

#[test]
fn writer_gaps_are_named() {
    let p = joined();
    // two loaded writers: both are traced and the table's lineage is their union
    let two = gap(
        &p,
        "shop-legacy.sandbox.customer_totals",
        "job_writers_unioned",
    )
    .expect("note");
    assert!(
        two.message.contains("job customer_totals step 1"),
        "{}",
        two.message
    );
    assert!(two.message.contains("job customer_totals_backfill step 1"));
    assert!(!is_asset_failure(&two.code));
    assert!(gap(
        &p,
        "shop-legacy.sandbox.customer_totals",
        "job_writer_ambiguous"
    )
    .is_none());
    let model = &p.models["shop-legacy.sandbox.customer_totals"];
    assert_eq!(model.job_id.as_deref(), Some("customer_totals"));
    let writers = p
        .table_writers("shop-legacy.sandbox.customer_totals")
        .unwrap();
    assert_eq!((writers.writers_total, writers.writers_traced), (2, 2));
    let trace = p.trace_column(&ColumnRef::new(
        "shop-analytics.marts.top_customers",
        "lifetime_amount",
    ));
    let jobs: Vec<Option<&str>> = trace
        .hops
        .iter()
        .filter(|h| h.model == "shop-legacy.sandbox.customer_totals")
        .map(|h| h.job_id.as_deref())
        .collect();
    assert_eq!(
        jobs,
        [Some("customer_totals"), Some("customer_totals_backfill")]
    );
    assert!(gap(
        &p,
        "shop-legacy.sandbox.returns_daily",
        "job_writer_missing"
    )
    .is_some());
    assert!(gap(
        &p,
        "shop-legacy.sandbox.returns_weekly",
        "job_writer_missing"
    )
    .is_some());
    assert!(!p
        .diagnostics
        .iter()
        .any(|d| d.model == "shop-legacy.raw.orders"));
    let missing = gap(
        &p,
        "shop-legacy.sandbox.returns_daily",
        "job_writer_missing",
    )
    .unwrap();
    let entry = diagnostic_entry(missing);
    assert!(entry.effect.contains(&"lineage".to_string()));
    assert!(!p.completeness().complete);
}

#[test]
fn a_job_history_folds_runs_of_one_scheduled_query() {
    let set = load_job_sql(fixture().join("history.jsonl")).unwrap();
    assert!(set.summary["runs_folded"] >= 2, "{:?}", set.summary);
    let weekly: Vec<&JobScript> = set
        .scripts
        .iter()
        .filter(|s| s.destination.ends_with("returns_weekly"))
        .collect();
    assert_eq!(weekly.len(), 1);
    assert_eq!(weekly[0].runs, 3);
    let p = with_jobs(
        &project(),
        &[load_job_sql(fixture().join("jobs")).unwrap(), set],
    );
    assert!(p.models.contains_key("shop-legacy.sandbox.returns_weekly"));
    assert!(gap(
        &p,
        "shop-legacy.sandbox.returns_weekly",
        "job_writer_missing"
    )
    .is_none());
}

#[test]
fn manifest_problems_name_the_job() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.sql"), "SELECT 1 AS x").unwrap();
    std::fs::write(
        dir.path().join("jobs.yaml"),
        "jobs:\n  - job_id: a\n    script: a.sql\n    destinaton: d.t\n  - job_id: b\n    script: missing.sql\n",
    )
    .unwrap();
    let error = read_manifest(dir.path().join("jobs.yaml"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("did you mean destination?"), "{error}");
    assert!(
        error.contains("job b script missing.sql is not a file"),
        "{error}"
    );
    assert!(load_job_sql(dir.path().join("nothing")).is_err());
}

#[test]
fn manifest_steps_pick_statements() {
    let mut script = JobScript::new(
        "j",
        "CREATE TABLE d.a AS SELECT 1 AS x;\nCREATE TABLE d.a AS SELECT 2 AS x;\nSELECT x FROM d.a",
    );
    script.steps = Some(vec![ManifestStep {
        step: 1,
        destination: "d.a".into(),
        statement: None,
    }]);
    let (_, problems) = script_steps(&script);
    assert!(problems[0].contains("give `statement`"), "{problems:?}");
    script.steps = Some(vec![
        ManifestStep {
            step: 1,
            destination: "d.a".into(),
            statement: Some(2),
        },
        ManifestStep {
            step: 2,
            destination: "d.out".into(),
            statement: Some(3),
        },
    ]);
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(steps[0].statement, 2);
    assert_eq!(steps[1].destination, ["d", "out"]);
}

#[test]
fn lineage_report_rows_carry_the_logic() {
    let p = joined();
    let rows = p.lineage_report();
    let row = rows
        .iter()
        .find(|r| r["node"] == "shop-legacy.sandbox.orders_daily" && r["column"] == "revenue")
        .unwrap();
    assert_eq!(row["expression"], "SUM(amount)");
    assert_eq!(row["aggregation_keys"], serde_json::json!(["order_day"]));
    let record =
        &p.explain_lineage()[&ColumnRef::new("shop-legacy.sandbox.orders_daily", "order_day")];
    assert_eq!(record.expression.as_deref(), Some("order_day"));
    assert!(record.aggregated());
}

/// A script whose own text is only `CALL proc()` of a procedure that is not loaded: the work is
/// in its child jobs, so the script is read from them, in run order, nested calls included.
#[test]
fn a_script_that_only_calls_a_procedure_is_read_from_its_child_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let rows = [
        r#"{"job_id": "nb_1", "creation_time": "2026-11-20T07:00:00Z", "project_id": "shop-legacy", "statement_type": "SCRIPT", "query": "CALL `shop-legacy.ops.refresh_returns`();"}"#,
        // the procedure's statements, one child job each; the nested CALL has children of its own
        r#"{"job_id": "nb_1_1", "parent_job_id": "nb_1", "creation_time": "2026-11-20T07:00:01Z", "project_id": "shop-legacy", "statement_type": "CREATE_TABLE_AS_SELECT", "query": "CREATE TEMP TABLE r AS SELECT DATE(returned_at) AS return_day, order_id FROM `shop-legacy.raw.returns`", "destination_table": {"project_id": "shop-legacy", "dataset_id": "_script5f2", "table_id": "r"}}"#,
        r#"{"job_id": "nb_1_2", "parent_job_id": "nb_1", "creation_time": "2026-11-20T07:00:02Z", "project_id": "shop-legacy", "statement_type": "CALL", "query": "CALL `shop-legacy.ops.write_daily`()"}"#,
        r#"{"job_id": "nb_1_2_1", "parent_job_id": "nb_1_2", "creation_time": "2026-11-20T07:00:03Z", "project_id": "shop-legacy", "statement_type": "CREATE_TABLE_AS_SELECT", "query": "CREATE OR REPLACE TABLE `shop-legacy.sandbox.returns_daily` AS SELECT return_day, COUNT(DISTINCT order_id) AS returns FROM r GROUP BY return_day", "destination_table": {"project_id": "shop-legacy", "dataset_id": "sandbox", "table_id": "returns_daily"}}"#,
    ];
    let path = dir.path().join("history.jsonl");
    std::fs::write(&path, rows.join("\n")).unwrap();
    let set = load_job_sql(&path).unwrap();
    assert_eq!(
        set.summary["scripts_from_child_jobs"], 1,
        "{:?}",
        set.summary
    );
    assert_eq!(set.scripts.len(), 1, "a nested CALL is part of its script");
    let text = &set.scripts[0].text;
    assert!(!text.contains("CALL"), "{text}");
    let temp = text.find("CREATE TEMP TABLE r").expect("first child");
    let daily = text.find("returns_daily").expect("nested child");
    assert!(temp < daily, "run order is kept: {text}");

    let p = with_jobs(&project(), &[set]);
    let key = "shop-legacy.sandbox.returns_daily";
    assert!(p.models.contains_key(key));
    let returns = p.trace_column(&ColumnRef::new(key, "returns"));
    assert!(
        returns
            .sources
            .contains(&ColumnRef::new("shop-legacy.raw.returns", "order_id")),
        "{returns:?}"
    );
    // through the temporary table the first child job built
    assert_eq!(returns.hops[1].model, "shop-legacy._script_nb_1.r");
}

/// A parent whose text the analysis can read keeps its own text (its control flow and order).
#[test]
fn a_readable_script_keeps_its_own_text() {
    let set = load_job_sql(fixture().join("history.jsonl")).unwrap();
    assert_eq!(set.summary["scripts_from_child_jobs"], 0);
}
