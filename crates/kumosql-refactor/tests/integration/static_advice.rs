//! Static advice needs the project alone: no job history, sizes or other telemetry.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{load_from_files, Pipeline};
use kumosql_refactor::advisor::{self, AdviseOptions};
use kumosql_refactor::static_advice::{
    advise_static, advise_static_sql, StaticAdvice, StaticOptions, BASIS, KINDS,
};

fn named(models: &[(&str, &str)]) -> Pipeline {
    Pipeline::from_queries(
        models.iter().map(|(n, s)| (n.to_string(), s.to_string())),
        None,
    )
}

fn inline(models: &[(&str, &str)], options: &StaticOptions) -> StaticAdvice {
    advise_static_sql(
        models.iter().map(|(n, s)| (n.to_string(), s.to_string())),
        None,
        options,
    )
}

fn sqlx(files: &[(&str, &str)]) -> Pipeline {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(n, t)| (format!("{n}.sqlx"), t.to_string()))
        .collect();
    load_from_files(&files, None).unwrap()
}

fn kinds(advice: &StaticAdvice) -> BTreeMap<&str, Vec<&str>> {
    let mut out: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for item in &advice.items {
        out.entry(item.kind).or_default().push(item.id.as_str());
    }
    out
}

const WIDE_VIEW: &str = "SELECT o.customer_id, SUM(o.amount) AS total FROM raw.orders o JOIN raw.customers c ON o.customer_id = c.id GROUP BY o.customer_id";

fn readers(view: &str) -> Vec<(String, String)> {
    (1..=3)
        .map(|i| {
            (
                format!("report_{i}"),
                format!("SELECT customer_id FROM {view}"),
            )
        })
        .collect()
}

#[test]
fn a_project_alone_gets_advice_with_no_telemetry() {
    let mut models: Vec<(String, String)> = vec![("customer_totals".into(), WIDE_VIEW.into())];
    models.extend(readers("customer_totals"));
    let refs: Vec<(&str, &str)> = models
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let pipeline = named(&refs);
    let mut pipeline = pipeline;
    for m in pipeline.models.values_mut() {
        m.kind = kumosql_pipeline::ModelKind::View;
    }
    pipeline.invalidate();
    // The telemetry-based advisor has nothing to say without job history ...
    let measured = advisor::advise(&pipeline, &[], &AdviseOptions::default());
    assert!(measured.candidates.is_empty());
    // ... the static advice still finds work.
    let advice = advise_static(&pipeline, &StaticOptions::default());
    let found = kinds(&advice);
    assert_eq!(
        found["view_could_be_table"],
        vec!["static:view_table:customer_totals"],
        "{advice:#?}"
    );
    // The three reports read nothing downstream: they are unread in the project.
    assert_eq!(found["unread_model"].len(), 3, "{advice:#?}");
    let view = advice
        .items
        .iter()
        .find(|i| i.kind == "view_could_be_table")
        .unwrap();
    assert_eq!(view.confidence, "medium");
    assert_eq!(view.models[0], "customer_totals");
    assert!(view.signals.contains(&"read by 3 models".to_string()));
    assert!(view.signals.iter().any(|s| s.contains("joins")));
    // Every item says its evidence is static and states no cost.
    let json = advice.to_json();
    assert_eq!(json["basis"], BASIS);
    for item in json["items"].as_array().unwrap() {
        assert_eq!(item["evidence"]["basis"], "static", "{item}");
        assert!(item.get("saving_per_day").is_none());
        assert!(KINDS.contains(&item["kind"].as_str().unwrap()));
    }
    assert_eq!(json["summary"]["view_could_be_table"], 1);
    assert_eq!(json["truncated"], serde_json::json!({}));
    // Deterministic.
    assert_eq!(advice, advise_static(&pipeline, &StaticOptions::default()));
}

#[test]
fn a_view_that_would_change_results_or_is_cheap_is_not_suggested() {
    let mut models: Vec<(String, String)> = vec![
        (
            "sampled".into(),
            "SELECT a.id, RAND() AS r FROM raw.a a JOIN raw.b b ON a.id = b.id".into(),
        ),
        ("plain".into(), "SELECT id FROM raw.a".into()),
        ("few".into(), WIDE_VIEW.into()),
    ];
    models.extend(readers("sampled"));
    for i in 1..=3 {
        models.push((format!("p{i}"), "SELECT id FROM plain".into()));
    }
    models.push(("only".into(), "SELECT customer_id FROM few".into()));
    let refs: Vec<(&str, &str)> = models
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let advice = inline(&refs, &StaticOptions::default());
    assert!(
        !kinds(&advice).contains_key("view_could_be_table"),
        "{advice:#?}"
    );
    // A lower reader threshold accepts the view that one model reads.
    let one = inline(
        &refs,
        &StaticOptions {
            min_readers: 1,
            ..StaticOptions::default()
        },
    );
    assert_eq!(
        kinds(&one)["view_could_be_table"],
        vec!["static:view_table:few"]
    );
}

#[test]
fn repeated_joins_become_advice() {
    let models = [
        ("a", "SELECT o.id FROM raw.orders o JOIN raw.customers c ON o.customer_id = c.id"),
        ("b", "SELECT c.id, o.amount FROM raw.customers c JOIN raw.orders o ON c.id = o.customer_id WHERE o.amount > 3"),
        ("c", "SELECT COUNT(*) AS n FROM raw.orders x, raw.customers y WHERE x.customer_id = y.id"),
    ];
    let advice = inline(&models, &StaticOptions::default());
    let item = advice
        .items
        .iter()
        .find(|i| i.kind == "repeated_join")
        .unwrap_or_else(|| panic!("{advice:#?}"));
    assert_eq!(item.models, vec!["a", "b", "c"]);
    assert_eq!(item.tables, vec!["raw.customers", "raw.orders"]);
    assert!(item
        .signals
        .iter()
        .any(|s| s.contains("raw.customers.id = raw.orders.customer_id")));
    assert!(item.id.starts_with("static:rw-join-"));
}

#[test]
fn incremental_tables_without_partition_or_cluster_are_listed() {
    let pipeline = sqlx(&[
        (
            "events",
            r#"config { type: "incremental", uniqueKey: ["event_id"] }
            SELECT event_id, event_date, user_id FROM raw.events WHERE event_date > DATE '2024-01-01'"#,
        ),
        (
            "configured",
            r#"config { type: "incremental", uniqueKey: ["event_id"], bigquery: { partitionBy: "event_date", clusterBy: ["event_id"] } }
            SELECT event_id, event_date FROM raw.events"#,
        ),
        (
            "no_time",
            r#"config { type: "incremental" }
            SELECT user_id, amount FROM raw.sales"#,
        ),
    ]);
    let advice = advise_static(&pipeline, &StaticOptions::default());
    let found = kinds(&advice);
    assert_eq!(found["missing_partition"].len(), 1, "{advice:#?}");
    assert_eq!(found["missing_cluster"].len(), 1, "{advice:#?}");
    let partition = advice
        .items
        .iter()
        .find(|i| i.kind == "missing_partition")
        .unwrap();
    assert!(partition.models[0].ends_with("events"));
    assert_eq!(partition.confidence, "medium");
    assert!(partition.suggestion.contains("event_date"));
    assert!(partition
        .signals
        .iter()
        .any(|s| s.contains("filters event_date")));
    let cluster = advice
        .items
        .iter()
        .find(|i| i.kind == "missing_cluster")
        .unwrap();
    assert!(cluster.suggestion.contains("event_id"));
    for item in advice.items.iter().filter(|i| i.kind != "unread_model") {
        assert!(
            !item.models.iter().any(|m| m.ends_with("configured")),
            "{item:?}"
        );
    }
}

#[test]
fn listing_is_capped_per_kind_but_counted_in_full() {
    let models: Vec<(String, String)> = (0..5)
        .map(|i| (format!("m{i}"), "SELECT 1 AS x".to_string()))
        .collect();
    let refs: Vec<(&str, &str)> = models
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let advice = inline(
        &refs,
        &StaticOptions {
            max_per_kind: 2,
            ..StaticOptions::default()
        },
    );
    assert_eq!(advice.totals["unread_model"], 5);
    assert_eq!(advice.items.len(), 2);
    let json = advice.to_json();
    assert_eq!(json["truncated"]["unread_model"], 3);
    let ids: BTreeSet<&str> = advice.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), 2);
}
