//! Synthetic, in-memory inputs only.

use kumosql_pipeline::Pipeline;
use kumosql_refactor::costs::{self, CostOptions, ObservedJob};
use kumosql_refactor::workload::{workload, workload_script, workload_sql, workload_sqlx};
use serde_json::json;

#[test]
fn minimal_observations_keep_missing_metrics_unknown() {
    let jobs = [
        ObservedJob::write("daily", 32),
        ObservedJob::read("daily", 0),
    ];
    let models = [("daily", "SELECT 1 AS id")];
    let report = costs::build_cost_sql(models, &jobs);
    assert_eq!(report["unit"], "bytes_billed");
    assert_eq!(report["counts"]["jobs"], 2);
    assert_eq!(
        report["counts"]["missing_fields"],
        json!({
            "total_bytes_processed": 2, "total_slot_ms": 2
        })
    );
    assert_eq!(report["totals"]["measured"], 32);
    let usage = workload_sql(models, &jobs);
    assert_eq!(usage.nodes["daily"].builds.bytes_billed, 32);
    assert_eq!(usage.nodes["daily"].reads.jobs, 1);
    assert_eq!(usage.days, 1.0);
}

#[test]
fn inline_models_preserve_attribution_exclusions_window_and_privacy() {
    let models = [("base", "SELECT 1 AS id"), ("daily", "SELECT id FROM base")];
    let jobs = costs::parse_jobs(r#"
        {"destination_table":"daily","referenced_tables":["base"],"total_bytes_billed":20,"creation_time":"2026-01-01T00:00:00Z"}
        {"referenced_tables":["base","daily"],"query":"SELECT id FROM daily","user_email":"reader@example.test","total_bytes_billed":7,"creation_time":"2026-01-04T00:00:00Z"}
        {"labels":{"target":"base"},"total_bytes_billed":8}
        {"referenced_tables":["other.daily"],"total_bytes_billed":5}
        {"total_bytes_billed":"unknown"}
        {"cache_hit":true,"total_bytes_billed":9}
        {"dry_run":true}
    "#).unwrap();
    let pipeline = Pipeline::from_queries(models, None);
    let result = costs::attribute_costs_sql(models, &jobs);
    assert_eq!(
        result,
        costs::attribute_costs(&pipeline, &jobs, costs::DEFAULT_LABEL_KEYS, None)
    );
    assert_eq!(result.nodes["daily"].bytes_billed, 27);
    assert_eq!(result.node_methods["base"]["label"], 1);
    assert_eq!(result.unattributed.bytes_billed, 5);
    assert_eq!(result.total.bytes_billed, 40);
    assert_eq!(result.skipped["unmeasured"], 1);
    let report = costs::build_cost_sql(models, &jobs);
    assert_eq!(
        report,
        costs::build_cost(&pipeline, &jobs, &CostOptions::default())
    );

    let usage = workload_sql(models, &jobs);
    assert_eq!(usage, workload(&pipeline, &jobs, None));
    assert_eq!(usage.days, 3.0);
    assert_eq!(usage.nodes["daily"].reads.jobs, 1);
    assert_eq!(usage.nodes["base"].reads.jobs, 0);
    assert_eq!(usage.excluded["unmeasured"], 1);
    assert_eq!(usage.excluded["cache_hit"], 1);
    assert_eq!(usage.excluded["dry_run"], 1);
    for output in [usage.to_json(), report] {
        let text = output.to_string();
        assert!(!text.contains("SELECT"));
        assert!(!text.contains("reader@example.test"));
    }
}

#[test]
fn scripts_support_sources_views_and_a_bare_query() {
    let sql = "CREATE TABLE events (id INT64); CREATE VIEW recent AS SELECT id FROM events;";
    let jobs = costs::parse_jobs_csv(
        "\u{feff}destination_table,creation_time,total_bytes_billed\nevents,2026-01-01T00:00:00Z,4\nrecent,,6\nrecent,,\n",
    ).unwrap();
    let usage = workload_script(sql, &jobs);
    assert_eq!(usage.nodes["events"].writes.len(), 1);
    assert_eq!(usage.nodes["recent"].kind, "view");
    assert_eq!(usage.nodes["recent"].builds.jobs, 1);
    assert_eq!(
        costs::attribute_costs_script(sql, &jobs).total.bytes_billed,
        10
    );
    assert_eq!(
        costs::build_cost_script(sql, &jobs)["counts"]["unmeasured"],
        1
    );

    let jobs = [ObservedJob::read("query", 9)];
    assert_eq!(
        workload_script("SELECT 1", &jobs).nodes["query"].reads.jobs,
        1
    );
    assert_eq!(
        costs::attribute_costs_script("SELECT 1", &jobs).nodes["query"].bytes_billed,
        9
    );
}

#[test]
fn sqlx_resolves_refs_and_config_without_settings() {
    let models = [
        ("base", "config { type: \"table\" }\nSELECT 1 AS id"),
        (
            "summary",
            "config { type: \"view\", schema: \"mart\" }\nSELECT id FROM ${ref('base')}",
        ),
    ];
    let jobs = costs::jobs_from_records(&[json!({
        "referenced_tables": ["base", "mart.summary"], "total_bytes_billed": 11
    })]);
    let usage = workload_sqlx(models, &jobs).unwrap();
    assert_eq!(usage.nodes["mart.summary"].kind, "view");
    assert_eq!(usage.nodes["mart.summary"].reads.jobs, 1);
    assert_eq!(usage.nodes["base"].reads.jobs, 0);
    let result = costs::attribute_costs_sqlx(models, &jobs).unwrap();
    assert_eq!(result.nodes["mart.summary"].bytes_billed, 11);
    assert_eq!(
        costs::build_cost_sqlx(models, &jobs).unwrap()["totals"]["attributed"],
        11
    );
}

#[test]
fn sqlx_rejects_ambiguous_actions_without_echoing_the_definition() {
    assert!(workload_sqlx([("a", "SELECT 1"), ("a", "SELECT 2")], &[]).is_err());
    assert!(costs::build_cost_sqlx([("../a", "SELECT 1")], &[]).is_err());
    let definition = "config { type: \"table\", name: \"shared\" }\nSELECT 42 AS id";
    let err = costs::attribute_costs_sqlx([("a", definition), ("b", definition)], &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("duplicate_model"));
    assert!(!err.contains("SELECT"));
}

#[test]
fn in_memory_job_exports_reuse_record_parsing_and_reject_bad_input() {
    let jobs = costs::parse_jobs("\u{feff}[{}]").unwrap();
    assert!(!jobs[0].measured());
    let resource = json!({
        "jobReference": {"jobId": "sample"},
        "statistics": {"query": {"totalBytesBilled": "9007199254740993"}}
    });
    let jobs = costs::parse_jobs(&json!([resource]).to_string()).unwrap();
    assert_eq!(jobs, [ObservedJob::from_record(&resource)]);
    assert_eq!(jobs[0].total_bytes_billed, Some(9_007_199_254_740_993));
    assert!(costs::parse_jobs("[{").is_err());
    assert!(costs::parse_jobs_csv("job_id,total_bytes_billed\na\n").is_err());
}
