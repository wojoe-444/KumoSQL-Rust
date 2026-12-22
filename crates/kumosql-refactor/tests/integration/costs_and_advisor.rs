//! Measured cost attribution, workload, backtests, the savings ledger, view selection, the
//! advisor, opportunities, recommendations, readiness and observed usage. Offline only.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Duration;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_refactor::advisor::{self, AdviseOptions, TableSize};
use kumosql_refactor::backtest::{self, Change, MeasuredSaving};
use kumosql_refactor::cost_model::Pricing;
use kumosql_refactor::costs::{self, build_cost, Cost, CostOptions, CostSource, ObservedJob};
use kumosql_refactor::live_insights;
use kumosql_refactor::observed_usage::observed_usage;
use kumosql_refactor::opportunities::{frequency_label, rank_opportunities, OpportunityInput};
use kumosql_refactor::proposal_readiness::{assess_proposal, verify_consumer, ConsumerResult};
use kumosql_refactor::recommendations::{
    build_recommendation, RecommendationInput, RepeatLocation,
};
use kumosql_refactor::savings::{self, CostWindow, Ledger, SavingClaim};
use kumosql_refactor::workload::workload;
use kumosql_refactor::Workspace;
use serde_json::{json, Value};
use tempfile::TempDir;

fn pipeline() -> Pipeline {
    let mut schema = SourceSchema::new();
    let mut columns = indexmap::IndexMap::new();
    for (c, t) in [
        ("id", "INT64"),
        ("amount", "INT64"),
        ("status", "STRING"),
        ("note", "STRING"),
    ] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("p.raw.orders".into(), columns);
    let models = vec![
        Model::new(
            Target::new("p", "d", "paid"),
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        Model::new(
            Target::new("p", "d", "daily"),
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.paid`",
        ),
        Model::new(
            Target::new("p", "d", "other"),
            ModelKind::Table,
            "SELECT id FROM `p.raw.orders`",
        ),
    ];
    Pipeline::new(models, vec![Target::new("p", "raw", "orders")], schema)
}

fn job(id: &str, extra: Value) -> ObservedJob {
    let mut record = json!({"job_id": id, "creation_time": "2026-01-01T00:00:00Z", "total_bytes_billed": 1000,
                            "total_bytes_processed": 2000, "total_slot_ms": 50});
    for (k, v) in extra.as_object().unwrap() {
        record[k] = v.clone();
    }
    ObservedJob::from_record(&record)
}

#[test]
fn jobs_read_exports_and_api_resources() {
    let api = json!({
        "jobReference": {"jobId": "j1", "projectId": "p", "location": "EU"},
        "configuration": {"query": {"query": "SELECT 1", "destinationTable": {"projectId": "p", "datasetId": "d", "tableId": "daily"}},
                          "labels": {"target": "x"}},
        "statistics": {"creationTime": "1767225600000", "totalSlotMs": "12",
                       "query": {"totalBytesBilled": "10485760", "totalBytesProcessed": "123", "cacheHit": false,
                                 "referencedTables": [{"projectId": "p", "datasetId": "raw", "tableId": "orders"}]}},
        "status": {},
    });
    let parsed = ObservedJob::from_record(&api);
    assert_eq!(parsed.job_id, "j1");
    assert_eq!(parsed.location, "EU");
    assert_eq!(parsed.total_bytes_billed, Some(10_485_760));
    assert_eq!(parsed.total_slot_ms, Some(12));
    assert_eq!(
        parsed.creation_time.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(parsed.labels["target"], "x");
    // exact integers past 2^53 and decimal strings; unreadable values stay unmeasured, never zero
    let big = ObservedJob::from_record(
        &json!({"job_id": "b", "total_bytes_billed": "9007199254740993", "total_slot_ms": "12.000"}),
    );
    assert_eq!(big.total_bytes_billed, Some(9_007_199_254_740_993));
    assert_eq!(big.total_slot_ms, Some(12));
    let bad = ObservedJob::from_record(
        &json!({"job_id": "c", "total_bytes_billed": "lots", "total_slot_ms": -3}),
    );
    assert_eq!(bad.total_bytes_billed, None);
    assert_eq!(bad.total_slot_ms, None);
    assert!(bad.cost().is_err());
    assert!(
        Cost::estimated(5).try_add(Cost::default()).is_err(),
        "estimated and measured never mix"
    );
    assert_eq!(Cost::estimated(5).source, CostSource::Estimated);
}

#[test]
fn cost_lands_on_one_node_and_totals_add_up() {
    let p = pipeline();
    let jobs = vec![
        job(
            "build",
            json!({"destination_table": "p.d.daily", "referenced_tables": ["p.d.paid", "p.raw.orders"]}),
        ),
        // a read of the view lands on the view, not on its base table
        job(
            "dash",
            json!({"referenced_tables": ["p.d.paid", "p.raw.orders"], "total_bytes_billed": 500}),
        ),
        job(
            "both",
            json!({"referenced_tables": ["p.d.daily", "p.d.other"], "total_bytes_billed": 7}),
        ),
        job(
            "temp",
            json!({"destination_table": "p._script123.anon", "total_bytes_billed": 3}),
        ),
        job("cached", json!({"cache_hit": true})),
        job(
            "unmeasured",
            json!({"total_bytes_billed": null, "referenced_tables": ["p.d.paid"]}),
        ),
        job("parent", json!({"statement_type": "SCRIPT"})),
        job(
            "child",
            json!({"parent_job_id": "parent", "labels": {"target": "p.d.other"}, "total_bytes_billed": 11}),
        ),
        job("nothing", json!({"total_bytes_billed": 1})),
    ];
    let result = costs::attribute_costs(&p, &jobs, costs::DEFAULT_LABEL_KEYS, None);
    assert_eq!(result.nodes["p.d.daily"].bytes_billed, 1000);
    assert_eq!(result.nodes["p.d.paid"].bytes_billed, 500);
    assert_eq!(result.nodes["p.d.other"].bytes_billed, 11);
    assert_eq!(result.node_methods["p.d.other"]["label"], 1);
    assert_eq!(result.reasons["multiple_readers"].bytes_billed, 7);
    assert_eq!(result.reasons["temporary_destination"].bytes_billed, 3);
    assert_eq!(result.reasons["no_tables"].bytes_billed, 1);
    assert_eq!(result.skipped["cache_hit"], 1);
    assert_eq!(result.skipped["unmeasured"], 1);
    assert_eq!(result.skipped["script_parent"], 1);
    assert_eq!(
        result.attributed().bytes_billed + result.unattributed.bytes_billed,
        result.total.bytes_billed
    );
    assert!(result
        .edges
        .contains_key(&("p.d.paid".to_string(), "p.d.daily".to_string())));

    let unpriced = build_cost(&p, &jobs, &CostOptions::default());
    assert_eq!(unpriced["unit"], json!("bytes_billed"));
    assert_eq!(unpriced["currency"], Value::Null);
    assert_eq!(unpriced["totals"]["measured"], json!(1522));
    assert_eq!(unpriced["counts"]["unmeasured"], json!(1));
    assert_eq!(unpriced["nodes"][0]["node"], json!("p.d.daily"));
    assert_eq!(unpriced["basis"]["invoice_exclusions"], Value::Null);
    let priced = build_cost(
        &p,
        &jobs,
        &CostOptions {
            usd_per_tib: Some(6.25),
            ..CostOptions::default()
        },
    );
    assert_eq!(priced["unit"], json!("currency"));
    assert_eq!(priced["currency"], json!("USD"));
    assert!(priced["basis"]["invoice_exclusions"].is_string());
}

#[test]
fn job_history_files_are_read_as_json_lines_or_csv() {
    let dir = TempDir::new().unwrap();
    let lines = dir.path().join("jobs.jsonl");
    std::fs::write(
        &lines,
        "{\"job_id\": \"a\", \"total_bytes_billed\": 5}\n\n{\"job_id\": \"b\"}\n",
    )
    .unwrap();
    let jobs = costs::load_jobs(&lines).unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].total_bytes_billed, None);
    let csv = dir.path().join("jobs.csv");
    std::fs::write(
        &csv,
        "\u{feff}job_id,total_bytes_billed,cache_hit\nx,10,true\n",
    )
    .unwrap();
    let jobs = costs::load_jobs(&csv).unwrap();
    assert_eq!(jobs[0].total_bytes_billed, Some(10));
    assert!(jobs[0].cache_hit);
}

#[test]
fn workload_sorts_builds_reads_and_templates() {
    let p = pipeline();
    let mut jobs = Vec::new();
    for day in 1..=3 {
        jobs.push(job(&format!("b{day}"), json!({"destination_table": "p.d.daily", "creation_time": format!("2026-01-0{day}T01:00:00Z")})));
        jobs.push(job(&format!("r{day}"), json!({"referenced_tables": ["p.d.paid"], "query": "SELECT id FROM `p.d.paid`",
                                                  "user_email": "ana@x.com", "creation_time": format!("2026-01-0{day}T09:00:00Z")})));
    }
    jobs.push(job("w", json!({"destination_table": "p.raw.orders"})));
    jobs.push(job("failed", json!({"error_result": {"reason": "x"}})));
    let usage = workload(&p, &jobs, None);
    assert_eq!(usage.nodes["p.d.daily"].builds.jobs, 3);
    assert!((usage.nodes["p.d.daily"].builds_per_day().unwrap() - 1.0).abs() < 1e-9);
    assert_eq!(usage.nodes["p.d.paid"].reads.jobs, 3);
    assert_eq!(usage.nodes["p.raw.orders"].writes.len(), 1);
    assert_eq!(usage.templates.len(), 1);
    assert_eq!(usage.excluded["failed"], 1);
    let text = usage.to_json().to_string();
    assert!(
        !text.contains("SELECT"),
        "query text never leaves the workload"
    );
}

#[test]
fn backtests_score_and_measure_savings() {
    let scored = backtest::score(
        &[3.0, 2.0, 1.0, 0.5],
        &[30.0, 25.0, 5.0, 1.0],
        2,
        200,
        7,
        0.95,
    )
    .unwrap();
    assert_eq!(scored["spearman"]["value"], json!(1.0));
    assert_eq!(scored["top_2_precision"]["value"], json!(1.0));
    let changes = vec![Change::from_json(
        &json!({"id": "c1", "deployed_at": "2026-01-10T00:00:00Z", "nodes": ["p.d.daily"]}),
    )
    .unwrap()];
    let mut jobs = Vec::new();
    for day in 5..=14 {
        let billed = if day < 10 { 1000 } else { 400 };
        jobs.push(ObservedJob::from_record(&json!({"job_id": format!("j{day}"), "creation_time": format!("2026-01-{day:02}T12:00:00Z"),
                                                    "destination_table": "p.d.daily", "total_bytes_billed": billed})));
    }
    let touches = |j: &ObservedJob, _c: &Change| j.destination_table == Some(json!("p.d.daily"));
    let out =
        backtest::measured_savings(&changes, &jobs, &touches, Duration::days(5), "bytes_billed")
            .unwrap();
    match &out["c1"] {
        MeasuredSaving::Claim(claim) => {
            assert_eq!(claim.basis, "measured");
            assert_eq!(claim.before.as_ref().unwrap().n_runs, 5);
            assert!((claim.value - 600.0).abs() < 1e-9, "{}", claim.value);
        }
        other => panic!("{other:?}"),
    }
    // a window that reaches past the history ends with it, on both sides
    let wide = backtest::measured_savings(
        &changes,
        &jobs,
        &touches,
        Duration::days(30),
        "bytes_billed",
    )
    .unwrap();
    match &wide["c1"] {
        MeasuredSaving::Claim(claim) => {
            assert!((claim.value - 600.0).abs() < 1e-9, "{}", claim.value);
            assert!(claim.after.as_ref().unwrap().window.starts_with("5 days"));
        }
        other => panic!("{other:?}"),
    }
    let late = &jobs[5..];
    let one_side =
        backtest::measured_savings(&changes, late, &touches, Duration::days(5), "bytes_billed")
            .unwrap();
    assert!(
        matches!(&one_side["c1"], MeasuredSaving::Reason(r) if r.contains("both sides")),
        "{one_side:?}"
    );
    let none =
        backtest::measured_savings(&changes, &[], &touches, Duration::days(5), "slot_ms").unwrap();
    assert!(matches!(&none["c1"], MeasuredSaving::Reason(r) if r.contains("no jobs")));
}

#[test]
fn the_ledger_validates_only_measured_deployed_savings() {
    let dir = TempDir::new().unwrap();
    let ws = Workspace::at(dir.path());
    let mut ledger = Ledger::default();
    let estimate = SavingClaim::estimate(50.0, "bytes_scanned", "planner");
    assert!(ledger
        .accept(
            "c0",
            "r",
            vec![],
            Some(estimate.clone()),
            "unproven",
            "",
            None
        )
        .is_err());
    ledger
        .accept(
            "c1",
            "r1",
            vec!["m".into()],
            Some(estimate.clone()),
            "proven",
            "",
            Some("2026-01-01T00:00:00+00:00"),
        )
        .unwrap();
    ledger
        .accept("c2", "r2", vec![], Some(estimate), "proven", "", None)
        .unwrap();
    assert!(ledger
        .accept("c1", "r1", vec![], None, "proven", "", None)
        .is_err());
    let window = |value: f64, runs: u64| CostWindow {
        value,
        n_runs: runs,
        window: "7 days".into(),
    };
    assert!(ledger
        .record_measurement(
            "c1",
            window(100.0, 3),
            window(40.0, 3),
            "bytes_scanned",
            "before_after_windows",
            vec![]
        )
        .is_err());
    ledger.mark_deployed("c1").unwrap();
    ledger
        .record_measurement(
            "c1",
            window(100.0, 3),
            window(140.0, 3),
            "bytes_scanned",
            "before_after_windows",
            vec![],
        )
        .unwrap();
    let summary = ledger.summary("bytes_scanned", 1);
    assert_eq!(
        summary["validated_savings"],
        json!(-40.0),
        "regressions are kept, never clamped"
    );
    assert_eq!(summary["regressions"], json!(["c1"]));
    assert_eq!(summary["pending_estimates"], json!(50.0));
    ledger.revert("c2").unwrap();
    assert!(ledger.mark_deployed("c2").is_err());
    savings::save(&ws, &ledger).unwrap();
    let loaded = savings::load(&ws);
    assert_eq!(loaded.len(), 2);
    assert_eq!(
        loaded.summary("bytes_scanned", 1)["accepted_changes"],
        json!(1)
    );
    assert!(SavingClaim::new("measured", "u", "m", 0.0, None, None, vec![]).is_err());
    assert!(SavingClaim::new("guess", "u", "m", 0.0, None, None, vec![]).is_err());
}

#[test]
fn the_advisor_counts_only_proven_candidates() {
    let p = pipeline();
    let mut jobs = Vec::new();
    for day in 1..=4 {
        jobs.push(job(&format!("b{day}"), json!({"destination_table": "p.d.daily", "referenced_tables": ["p.d.paid", "p.raw.orders"],
                                                  "creation_time": format!("2026-01-0{day}T01:00:00Z"), "total_bytes_billed": 20_000_000})));
        for n in 0..5 {
            jobs.push(job(&format!("r{day}{n}"), json!({"referenced_tables": ["p.d.paid", "p.raw.orders"], "query": "SELECT id, amount FROM `p.d.paid`",
                                                         "creation_time": format!("2026-01-0{day}T1{n}:00:00Z"), "total_bytes_billed": 30_000_000})));
        }
    }
    let mut sizes = BTreeMap::new();
    sizes.insert(
        "p.raw.orders".to_string(),
        TableSize {
            rows: 1_000_000.0,
            bytes: Some(40_000_000.0),
            ..TableSize::default()
        },
    );
    let advice = advisor::advise(
        &p,
        &jobs,
        &AdviseOptions {
            sizes,
            ..AdviseOptions::default()
        },
    );
    let json = advice.to_json();
    let store = advice
        .candidates
        .iter()
        .find(|c| c["id"] == "store:p.d.paid")
        .expect("a store candidate");
    // the view reads a declared source: a stored copy can be stale, so it needs proof
    assert_eq!(store["evidence"]["label"], json!("conditional"));
    assert!(json["needs_proof"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == "store:p.d.paid"));
    assert!(!advice
        .selection
        .chosen
        .contains(&"store:p.d.paid".to_string()));
    assert_eq!(json["unit"], json!("bytes_billed"));
    assert!(json["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("Storage is not priced")));
    assert!(advisor::structural_names("SELECT DISTINCT a FROM t").is_none());
    assert_eq!(
        advisor::structural_names("SELECT a FROM t WHERE b > 1 GROUP BY a").unwrap(),
        BTreeSet::from(["a".to_string(), "b".to_string()])
    );
    let size = TableSize {
        rows: 10.0,
        bytes: Some(1000.0),
        types: BTreeMap::from([("id".to_string(), "INT64".to_string())]),
        ..TableSize::default()
    };
    assert_eq!(size.column_bytes("id", &["id".into(), "name".into()]), 80.0);
    assert_eq!(
        size.column_bytes("name", &["id".into(), "name".into()]),
        920.0
    );
    assert!(Pricing::new("editions", None, Some(0.04), None)
        .unwrap()
        .priced());
}

#[test]
fn opportunities_never_compare_bases() {
    let items = vec![
        OpportunityInput {
            id: "b".into(),
            title: "B".into(),
            savings_value: Some(10.0),
            savings_basis: Some("estimate".into()),
            ..Default::default()
        },
        OpportunityInput {
            id: "a".into(),
            title: "A".into(),
            savings_value: Some(1.0),
            savings_basis: Some("measured".into()),
            runs: Some(30),
            window_days: Some(30.0),
            ..Default::default()
        },
        OpportunityInput {
            id: "c".into(),
            title: "C".into(),
            ..Default::default()
        },
    ];
    let ranked = rank_opportunities(&items).unwrap();
    let ids: Vec<&str> = ranked.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
    assert_eq!(ranked[0]["frequency"], json!("daily"));
    assert_eq!(ranked[2]["savings"], Value::Null);
    let bad = OpportunityInput {
        id: "x".into(),
        savings_basis: Some("estimate".into()),
        ..Default::default()
    };
    assert!(rank_opportunities(&[bad]).is_err());
    assert_eq!(frequency_label(Some(2), Some(7.0)), "weekly");
    assert_eq!(frequency_label(None, Some(7.0)), "unknown");
}

#[test]
fn recommendations_and_readiness_never_guess() {
    let p = pipeline();
    let graph = kumosql_pipeline::build_query_graph(&p, &[], &Default::default());
    let spec = RecommendationInput {
        repeats: vec![RepeatLocation {
            node: "p.d.paid".into(),
            location: Some("query".into()),
        }],
        ..Default::default()
    };
    let rec = build_recommendation(&spec, Some(&graph), None);
    assert_eq!(rec.consumers, Some(vec!["p.d.daily".to_string()]));
    assert_eq!(rec.consumers_completeness, "partial");
    assert_eq!(rec.evidence_label, "unknown");
    assert_eq!(rec.to_json()["proposed_change"], json!("unknown"));
    let none = build_recommendation(&RecommendationInput::default(), None, None);
    assert_eq!(none.to_json()["consumers"], json!("unknown"));
    assert!(none.to_text().contains("Evidence so far: unknown"));

    let proposal = json!({"id": "p1", "consumers": [{"node": "a"}, "b", {"node": "c", "label": "planner_checked"}]});
    let mut results = BTreeMap::new();
    results.insert(
        "a".to_string(),
        ConsumerResult {
            node: "a".into(),
            label: "proven".into(),
            reason: String::new(),
        },
    );
    let assessed = assess_proposal(&proposal, &results);
    assert_eq!(assessed["ready"], json!(false));
    assert_eq!(assessed["consumers"][1]["label"], json!("unknown"));
    let all_proven = json!({"consumers": ["a"], "consumers_complete": true});
    assert_eq!(assess_proposal(&all_proven, &results)["ready"], json!(true));
    let incomplete = json!({"consumers": ["a"], "consumers_complete": false});
    let assessed = assess_proposal(&incomplete, &results);
    assert_eq!(assessed["ready"], json!(false));
    assert_eq!(
        assessed["consumers"][1]["node"],
        json!("<unresolved readers>")
    );
    assert_eq!(assess_proposal(&json!({}), &results)["ready"], json!(false));
    let weird = json!({"consumers": [{"node": "z", "label": "great"}]});
    assert_eq!(
        assess_proposal(&weird, &BTreeMap::new())["consumers"][0]["label"],
        json!("unknown")
    );
    assert_eq!(
        verify_consumer(None, Some("SELECT 1"), "n", None).label,
        "unknown"
    );
    assert_eq!(
        verify_consumer(Some("SELECT 1 AS x"), Some("SELECT 1 AS x"), "n", None).label,
        "unchanged"
    );
}

#[test]
fn observed_usage_counts_readers_not_jobs() {
    let p = pipeline();
    let mut records = Vec::new();
    for n in 0..12 {
        records.push(json!({"job_id": format!("j{n}"), "user_email": format!("u{}@x.com", n % 4),
            "query": "SELECT o.id, SUM(o.amount) AS total FROM `p.raw.orders` AS o JOIN `p.d.daily` AS d ON d.id = o.id GROUP BY o.id",
            "referenced_tables": ["p.raw.orders", "p.d.daily"]}));
    }
    records.push(json!({"job_id": "v", "query": "CREATE VIEW `p.d.v` AS SELECT 1 AS x"}));
    records.push(json!({"job_id": "t", "user_email": "z@x.com", "query": "SELECT * FROM", "referenced_tables": ["p.d.daily"]}));
    records
        .push(json!({"job_id": "n", "user_email": "y@x.com", "referenced_tables": ["p.d.daily"]}));
    records.push(json!("not a record"));
    let usage = observed_usage(&p, &records, None);
    let orders = &usage.tables["p.raw.orders"];
    assert_eq!(orders.readers_examined, 4, "twelve jobs from four people");
    assert_eq!(orders.joined_as["driving_side"], 4);
    assert!(orders
        .columns_aggregated
        .iter()
        .any(|(c, n)| c == "amount" && *n == 4));
    assert!(orders.columns_grouped.iter().any(|(c, _)| c == "id"));
    let daily = &usage.tables["p.d.daily"];
    assert_eq!(daily.joined_as["lookup_side"], 4);
    assert!(daily.join_columns.iter().any(|(c, _)| c == "id"));
    assert_eq!(daily.readers_unexamined, 2);
    assert_eq!(usage.records_unexamined["view_definition"], 1);
    assert_eq!(usage.records_unexamined["invalid_record"], 1);
    assert_eq!(usage.records_unexamined["no_query_text"], 1);
    assert_eq!(orders.confidence, "medium");
    let text = usage.to_json().to_string();
    assert!(
        !text.contains("u0@x.com") && !text.contains("SUM("),
        "no identities or query text leave"
    );
}

#[test]
fn the_cost_view_lists_rules_and_validated_savings() {
    let dir = TempDir::new().unwrap();
    let ws = Workspace::at(dir.path());
    let p = pipeline();
    let reads = vec![
        json!({"job_id": "a", "destination_table": "p.d.daily", "total_bytes_billed": 10, "creation_time": "2026-01-01T00:00:00Z"}),
    ];
    let payload = live_insights::cost_payload(&ws, &p, &reads, None, None).unwrap();
    assert_eq!(payload["has_jobs"], json!(true));
    assert_eq!(payload["nodes"][0]["node"], json!("p.d.daily"));
    assert_eq!(payload["rules"][0]["outcome"], json!("Not yet measured"));
    assert_eq!(payload["validated"]["accepted_changes"], json!(0));
    assert!(live_insights::cost_payload(&ws, &p, &reads, Some(-1.0), None).is_err());
    let coverage = live_insights::evidence_coverage(&[
        json!({"verification": {"label": "proven", "checks": []}}),
        json!({"verification": {"label": "weird", "checks": [{"kind": "synthetic_results", "outcome": "passed"}]}}),
    ]);
    assert_eq!(coverage["proven"], json!(1));
    assert_eq!(coverage["unproven"], json!(1));
    assert_eq!(coverage["synthetic_agreed"], json!(1));
    assert_eq!(coverage["useful_evidence"], json!(2));
}
