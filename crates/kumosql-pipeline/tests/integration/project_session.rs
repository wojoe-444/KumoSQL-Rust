//! `ProjectSession`: incremental reuse, stable identities and parity with a clean rebuild.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use kumosql_pipeline::{
    BuildMode, ColumnRef, NodeKind, Pipeline, ProjectSession, RebuildReason, SessionError,
    SessionLimits, SessionOptions, SourceSchema,
};
use serde_json::{json, Value};

/// Everything a caller can ask of a pipeline, in a comparable form. Analysis diagnostics are
/// sorted: a session analyses independent parts separately, so only their order may differ.
fn view(p: &Pipeline) -> Value {
    let mut diagnostics: Vec<Value> = p
        .all_diagnostics()
        .iter()
        .map(|d| json!([d.model, d.code, d.message]))
        .collect();
    diagnostics.sort_by_key(|v| v.to_string());
    let lineage: Vec<Value> = p
        .column_lineage()
        .iter()
        .map(|(k, v)| json!([k, v]))
        .collect();
    let explain: Vec<Value> = p
        .explain_lineage()
        .iter()
        .map(|(k, v)| json!([k, v]))
        .collect();
    let traces: Vec<Value> = p
        .explain_lineage()
        .keys()
        .map(|c| {
            json!([
                c,
                p.trace_column(c),
                p.downstream_columns(c),
                p.upstream_columns(c)
            ])
        })
        .collect();
    let outputs: BTreeMap<&String, Vec<String>> =
        p.models.keys().map(|k| (k, p.output_columns(k))).collect();
    let mut report = p.lineage_report();
    report.sort_by_key(|v| v.to_string());
    json!({
        "models": p.models.keys().collect::<Vec<_>>(),
        "sources": p.sources.keys().collect::<Vec<_>>(),
        "upstream": p.upstream(),
        "order": p.topological_order(),
        "cyclic": p.cyclic_models(),
        "outputs": outputs,
        "lineage": lineage,
        "explain": explain,
        "traces": traces,
        "consumed": p.consumed_columns(),
        "dead": p.dead_columns(),
        "diagnostics": diagnostics,
        "statements": p.statement_counts(),
        "statements_by_model": p.statement_counts_by_model(),
        "reads": p.table_reads(),
        "writes": p.table_writes(),
        "report": report,
    })
}

/// The session's snapshot answers exactly as a clean rebuild of the same inputs.
fn assert_parity(session: &mut ProjectSession, step: &str) {
    let clean = session.clean_pipeline();
    let incremental = view(session.snapshot().pipeline());
    let reference = view(&clean);
    if incremental != reference {
        let a = serde_json::to_string_pretty(&incremental).unwrap();
        let b = serde_json::to_string_pretty(&reference).unwrap();
        let first = a
            .lines()
            .zip(b.lines())
            .position(|(x, y)| x != y)
            .unwrap_or(0);
        panic!(
            "{step}: incremental snapshot differs from a clean rebuild near line {first}:\n{}\n---\n{}",
            a.lines().skip(first.saturating_sub(5)).take(15).collect::<Vec<_>>().join("\n"),
            b.lines().skip(first.saturating_sub(5)).take(15).collect::<Vec<_>>().join("\n"),
        );
    }
}

fn col(table: &str, column: &str) -> ColumnRef {
    ColumnRef::new(table, column)
}

/// A branching graph (two raw sources -> staging -> joined -> two marts) and an unrelated part.
fn branching_session() -> ProjectSession {
    let mut s = ProjectSession::new();
    s.add(
        "raw.orders",
        "CREATE TABLE raw.orders (order_id INT64, customer_id INT64, amount NUMERIC, status STRING)",
    )
    .unwrap();
    s.add(
        "raw.customers",
        "CREATE TABLE raw.customers (customer_id INT64, region STRING)",
    )
    .unwrap();
    s.add(
        "stg.orders",
        "SELECT order_id, customer_id, amount FROM raw.orders WHERE status = 'paid'",
    )
    .unwrap();
    s.add(
        "stg.customers",
        "SELECT customer_id, region FROM raw.customers",
    )
    .unwrap();
    s.add(
        "core.order_facts",
        r#"config { type: "table" }
SELECT o.order_id, o.amount, c.region
FROM ${ref("stg", "orders")} o JOIN ${ref("stg", "customers")} c USING (customer_id)"#,
    )
    .unwrap();
    s.add(
        "mart.revenue_by_region",
        "SELECT region, SUM(amount) AS revenue FROM core.order_facts GROUP BY region",
    )
    .unwrap();
    s.add(
        "mart.order_sizes",
        "SELECT order_id, amount > 100 AS is_large FROM core.order_facts",
    )
    .unwrap();
    // Unrelated part: shares no table with the graph above.
    s.add(
        "raw.page_views",
        "CREATE TABLE raw.page_views (view_id INT64, url STRING, viewed_at TIMESTAMP)",
    )
    .unwrap();
    s.add(
        "web.daily_views",
        "SELECT DATE(viewed_at) AS day, COUNT(*) AS views FROM raw.page_views GROUP BY day",
    )
    .unwrap();
    s.add(
        "web.view_trend",
        "SELECT day, views, views - LAG(views) OVER (ORDER BY day) AS delta FROM web.daily_views",
    )
    .unwrap();
    s
}

const ORDERS_PART: [&str; 5] = [
    "core.order_facts",
    "mart.order_sizes",
    "mart.revenue_by_region",
    "stg.customers",
    "stg.orders",
];
const WEB_PART: [&str; 2] = ["web.daily_views", "web.view_trend"];

#[test]
fn branching_graph_reuses_the_unrelated_part() {
    let mut s = branching_session();
    let first = s.snapshot().build_report().clone();
    assert_eq!(
        first.mode,
        BuildMode::Full {
            reason: RebuildReason::NoCache
        }
    );
    assert_eq!(first.parts, 2);
    assert_eq!(first.analysed_models.len(), 7);
    assert_parity(&mut s, "initial");

    let snap = s.snapshot();
    let facts_id = snap.node_id("core.order_facts").unwrap();
    let trend_id = snap.node_id("web.view_trend").unwrap();
    let raw_orders_id = snap.node_id("raw.orders").unwrap();
    let doc_id = s.document_id("mart.order_sizes").unwrap();

    // Edit a leaf of the branching graph: only its part is analysed again.
    let updated = s
        .update(
            "mart.order_sizes",
            "SELECT order_id, amount, amount > 500 AS is_large FROM core.order_facts",
        )
        .unwrap();
    assert_eq!(updated, doc_id, "an update keeps the document id");
    let report = s.snapshot().build_report().clone();
    assert_eq!(report.mode, BuildMode::Incremental);
    assert_eq!(report.parts_analysed, 1);
    assert_eq!(report.parts_reused, 1);
    assert_eq!(report.analysed_models, ORDERS_PART.to_vec());
    assert_eq!(report.reused_models, WEB_PART.to_vec());
    assert_eq!(
        s.snapshot().output_columns("mart.order_sizes"),
        vec!["order_id", "amount", "is_large"]
    );
    assert_parity(&mut s, "leaf edit");

    // Edit the unrelated part: the branching graph is reused.
    s.update(
        "web.view_trend",
        "SELECT day, views FROM web.daily_views WHERE views > 0",
    )
    .unwrap();
    let report = s.snapshot().build_report().clone();
    assert_eq!(report.analysed_models, WEB_PART.to_vec());
    assert_eq!(report.reused_models, ORDERS_PART.to_vec());
    assert_parity(&mut s, "unrelated edit");

    // Ids survive every edit.
    let snap = s.snapshot();
    assert_eq!(snap.node_id("core.order_facts"), Some(facts_id));
    assert_eq!(snap.node_id("web.view_trend"), Some(trend_id));
    assert_eq!(snap.node_id("raw.orders"), Some(raw_orders_id));
    assert_eq!(snap.node_key(facts_id), Some("core.order_facts"));
    assert_eq!(snap.document_of("mart.order_sizes"), Some(doc_id));
    assert_eq!(
        snap.document_of("raw.orders"),
        s.document_id("raw.orders"),
        "a DDL source belongs to its document"
    );

    let stats = s.stats();
    assert_eq!(stats.builds, 3);
    assert_eq!(stats.full_rebuilds, 1);
    assert_eq!(stats.models_analysed, 7 + 5 + 2);
    assert_eq!(stats.models_reused, 2 + 5);
    assert_eq!(stats.parts_reused, 2);
}

#[test]
fn queries_answer_graph_lineage_impact_and_affected_models() {
    let mut s = branching_session();
    let snap = s.snapshot();

    let graph = snap.graph();
    let id = |k: &str| snap.node_id(k).unwrap();
    assert!(graph
        .edges
        .contains(&(id("stg.orders"), id("core.order_facts"))));
    assert!(graph.edges.contains(&(id("raw.orders"), id("stg.orders"))));
    let raw = graph.nodes.iter().find(|n| n.key == "raw.orders").unwrap();
    assert_eq!(raw.kind, NodeKind::Source);
    assert_eq!(graph.order.len(), 7);

    let trace = snap.trace_column(&col("mart.revenue_by_region", "revenue"));
    assert!(trace.upstream.contains(&col("raw.orders", "amount")));
    let record = snap
        .column_lineage(&col("core.order_facts", "region"))
        .unwrap();
    assert!(record.sources.contains(&col("stg.customers", "region")));

    let impact = snap.column_impact(&col("raw.orders", "amount"));
    assert!(impact.contains(&col("mart.revenue_by_region", "revenue")));
    assert!(impact.contains(&col("mart.order_sizes", "is_large")));
    assert!(!impact.iter().any(|c| c.table.starts_with("web.")));

    let affected = snap.affected_models("stg.customers").unwrap();
    let keys: Vec<(&str, usize)> = affected
        .iter()
        .map(|a| (a.key.as_str(), a.distance))
        .collect();
    assert_eq!(
        keys,
        vec![
            ("core.order_facts", 1),
            ("mart.order_sizes", 2),
            ("mart.revenue_by_region", 2)
        ]
    );
    assert!(matches!(
        snap.affected_models("nowhere.table"),
        Err(SessionError::UnknownTable(_))
    ));
    let change = snap
        .impact(
            kumosql_pipeline::ChangeKind::DropColumn,
            "stg.customers",
            Some("region"),
        )
        .unwrap();
    assert!(change
        .affected
        .iter()
        .any(|a| a.model == "core.order_facts"));
    assert!(snap.diagnostics().is_empty(), "{:?}", snap.diagnostics());
}

#[test]
fn clean_pipeline_is_the_public_from_sql_result() {
    let s = branching_session();
    let pairs: Vec<(String, String)> = s
        .documents()
        .into_iter()
        .map(|d| {
            (
                d.name.clone(),
                s.document_text(&d.name).unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(view(&s.clean_pipeline()), view(&Pipeline::from_sql(pairs)));
}

#[test]
fn edits_removals_dependencies_schema_invalid_input_duplicates_and_cycles_match_a_clean_rebuild() {
    let mut s = branching_session();
    assert_parity(&mut s, "initial");

    // Removal: readers of the removed model lose their edge and say so.
    let removed = s.remove("stg.customers").unwrap();
    assert_parity(&mut s, "removal");
    assert!(!s.snapshot().pipeline().upstream()["core.order_facts"].contains("stg.customers"));
    s.add(
        "stg.customers",
        "SELECT customer_id, region FROM raw.customers",
    )
    .unwrap();
    assert_ne!(
        s.document_id("stg.customers"),
        Some(removed),
        "ids are not reused"
    );
    assert_parity(&mut s, "re-add");

    // Dependency change joining the two parts, then splitting them again.
    s.update(
        "web.view_trend",
        "SELECT d.day, d.views, f.revenue FROM web.daily_views d CROSS JOIN mart.revenue_by_region f",
    )
    .unwrap();
    let report = s.snapshot().build_report().clone();
    assert_eq!(report.parts, 1, "the edit connected the parts");
    assert_parity(&mut s, "dependency joins parts");
    assert!(s
        .snapshot()
        .affected_models("raw.orders")
        .unwrap()
        .iter()
        .any(|a| a.key == "web.view_trend"));
    s.update("web.view_trend", "SELECT day, views FROM web.daily_views")
        .unwrap();
    assert_eq!(s.snapshot().build_report().parts, 2);
    assert_parity(&mut s, "dependency splits parts");

    // Schema change: a star over a source whose columns change.
    s.add("web.raw_copy", "SELECT * FROM raw.page_views")
        .unwrap();
    assert_parity(&mut s, "star over DDL source");
    let mut schema = SourceSchema::new();
    schema.insert(
        "raw.page_views".to_string(),
        IndexMap::from([
            ("view_id".to_string(), "INT64".to_string()),
            ("url".to_string(), "STRING".to_string()),
            ("viewed_at".to_string(), "TIMESTAMP".to_string()),
            ("referrer".to_string(), "STRING".to_string()),
        ]),
    );
    s.set_schema(Some(schema));
    let report = s.snapshot().build_report().clone();
    assert_eq!(
        report.mode,
        BuildMode::Full {
            reason: RebuildReason::SharedContextChanged
        }
    );
    assert!(s
        .snapshot()
        .output_columns("web.raw_copy")
        .contains(&"referrer".to_string()));
    assert_parity(&mut s, "schema change");
    s.set_schema(None);
    assert!(!s
        .snapshot()
        .output_columns("web.raw_copy")
        .contains(&"referrer".to_string()));
    assert_parity(&mut s, "schema cleared");

    // Invalid SQL never keeps the previous success.
    s.update(
        "mart.order_sizes",
        "SELECT order_id, FROM FROM core.order_facts WHERE",
    )
    .unwrap();
    {
        let snap = s.snapshot();
        assert!(snap
            .diagnostics()
            .iter()
            .any(|d| d.model == "mart.order_sizes" && d.code == "parse_error"));
        assert!(!snap
            .output_columns("mart.order_sizes")
            .contains(&"is_large".to_string()));
        assert!(snap
            .column_lineage(&col("mart.order_sizes", "is_large"))
            .is_none());
    }
    assert_parity(&mut s, "invalid SQL");

    // A broken SQLX config.
    s.update(
        "core.order_facts",
        "config { type: \"table\", \nSELECT 1 AS x",
    )
    .unwrap();
    assert_parity(&mut s, "broken SQLX");
    assert!(!s.snapshot().diagnostics().is_empty());
    s.update(
        "core.order_facts",
        r#"config { type: "table" }
SELECT o.order_id, o.amount, c.region
FROM ${ref("stg", "orders")} o JOIN ${ref("stg", "customers")} c USING (customer_id)"#,
    )
    .unwrap();
    s.update(
        "mart.order_sizes",
        "SELECT order_id, amount > 100 AS is_large FROM core.order_facts",
    )
    .unwrap();
    assert_parity(&mut s, "repaired");
    assert!(s.snapshot().diagnostics().is_empty());

    // Duplicate table names: a second document defines stg.orders through its SQLX config.
    s.add(
        "stg_orders_v2",
        r#"config { type: "view", schema: "stg", name: "orders" }
SELECT order_id, customer_id, amount * 2 AS amount FROM raw.orders"#,
    )
    .unwrap();
    {
        let snap = s.snapshot();
        assert!(snap
            .diagnostics()
            .iter()
            .any(|d| d.code == "duplicate_model"));
        assert_eq!(
            snap.document_of("stg.orders"),
            s.document_id("stg_orders_v2")
        );
    }
    assert_parity(&mut s, "duplicate");
    s.remove("stg_orders_v2").unwrap();
    assert!(!s
        .snapshot()
        .diagnostics()
        .iter()
        .any(|d| d.code == "duplicate_model"));
    assert_parity(&mut s, "duplicate removed");

    // A cycle, then its repair.
    s.update(
        "stg.customers",
        "SELECT customer_id, region FROM raw.customers UNION ALL SELECT 0, region FROM mart.revenue_by_region",
    )
    .unwrap();
    {
        let snap = s.snapshot();
        let cyclic = snap.pipeline().cyclic_models();
        assert!(cyclic.contains(&"stg.customers".to_string()), "{cyclic:?}");
        assert!(snap.diagnostics().iter().any(|d| d.code == "cycle"));
        assert!(snap.graph().nodes.iter().any(|n| n.cyclic));
    }
    assert_parity(&mut s, "cycle");
    s.update(
        "stg.customers",
        "SELECT customer_id, region FROM raw.customers",
    )
    .unwrap();
    assert!(s.snapshot().pipeline().cyclic_models().is_empty());
    assert_parity(&mut s, "cycle repaired");
}

#[test]
fn ambiguous_names_and_wildcards_stay_in_one_part() {
    let mut s = ProjectSession::new();
    s.add("a.orders", "SELECT 1 AS id").unwrap();
    s.add("b.orders", "SELECT 2 AS id").unwrap();
    s.add("report", "SELECT id FROM orders").unwrap();
    s.add("ds.events_2024", "SELECT 1 AS e").unwrap();
    s.add("ds.events_2025", "SELECT 2 AS e").unwrap();
    s.add("all_events", "SELECT e FROM `ds.events_*`").unwrap();
    s.add("lonely", "SELECT 3 AS z").unwrap();
    let snap = s.snapshot();
    assert!(snap
        .diagnostics()
        .iter()
        .any(|d| d.model == "report" && d.code == "ambiguous_reference"));
    assert_eq!(snap.build_report().parts, 3);
    assert_parity(&mut s, "ambiguity and wildcard");

    // Making the name unambiguous re-analyses that part only.
    s.remove("b.orders").unwrap();
    let report = s.snapshot().build_report().clone();
    assert_eq!(report.analysed_models, vec!["a.orders", "report"]);
    assert!(report.reused_models.contains(&"all_events".to_string()));
    assert!(s.snapshot().pipeline().upstream()["report"].contains("a.orders"));
    assert_parity(&mut s, "ambiguity resolved");

    s.add("ds.events_2026", "SELECT 3 AS e").unwrap();
    let report = s.snapshot().build_report().clone();
    assert!(report.analysed_models.contains(&"all_events".to_string()));
    assert!(s.snapshot().pipeline().upstream()["all_events"].contains("ds.events_2026"));
    assert_parity(&mut s, "wildcard member added");
}

#[test]
fn procedures_force_an_explained_full_rebuild() {
    let mut s = branching_session();
    s.snapshot();
    s.add(
        "ops.refresh",
        "CREATE OR REPLACE PROCEDURE ops.refresh() BEGIN SELECT 1; END",
    )
    .unwrap();
    let report = s.snapshot().build_report().clone();
    assert_eq!(report.parts, 1);
    assert_eq!(
        report.mode,
        BuildMode::Full {
            reason: RebuildReason::ProceduresOrTableFunctions
        }
    );
    assert_parity(&mut s, "procedure");
    s.remove("ops.refresh").unwrap();
    assert_eq!(s.snapshot().build_report().parts, 2);
    assert_parity(&mut s, "procedure removed");
}

#[test]
fn persistent_sql_functions_force_a_full_rebuild_that_models_their_calls() {
    let mut s = branching_session();
    s.snapshot();
    s.add(
        "ops.udfs",
        "CREATE OR REPLACE FUNCTION util.cents(x NUMERIC) AS (CAST(ROUND(x * 100) AS INT64))",
    )
    .unwrap();
    s.add(
        "mart.cents",
        "SELECT order_id, util.cents(amount) AS amount_cents FROM stg.orders",
    )
    .unwrap();
    let report = s.snapshot().build_report().clone();
    assert_eq!(report.parts, 1);
    assert_eq!(
        report.mode,
        BuildMode::Full {
            reason: RebuildReason::ProceduresOrTableFunctions
        }
    );
    let hop = s
        .snapshot()
        .pipeline()
        .trace_column(&ColumnRef::new("mart.cents", "amount_cents"))
        .hops[0]
        .clone();
    assert_eq!(
        hop.expression.as_deref(),
        Some("CAST(ROUND(CAST(amount AS NUMERIC) * 100) AS INT64)")
    );
    assert_parity(&mut s, "persistent function");
}

#[test]
fn incremental_off_always_rebuilds_and_agrees() {
    let mut s = ProjectSession::with_options(SessionOptions {
        incremental: false,
        ..SessionOptions::default()
    });
    s.add("a", "SELECT 1 AS x").unwrap();
    s.add("b", "SELECT x FROM a").unwrap();
    s.add("c", "SELECT 2 AS y").unwrap();
    s.snapshot();
    s.update("c", "SELECT 3 AS y").unwrap();
    let report = s.snapshot().build_report().clone();
    assert_eq!(
        report.mode,
        BuildMode::Full {
            reason: RebuildReason::IncrementalDisabled
        }
    );
    assert_eq!(report.analysed_models, vec!["a", "b", "c"]);
    assert_eq!(s.stats().models_reused, 0);
    assert_parity(&mut s, "incremental off");
}

#[test]
fn snapshots_follow_every_revision_and_cache_can_be_cleared() {
    let mut s = ProjectSession::new();
    s.add("a", "SELECT 1 AS x").unwrap();
    assert_eq!(s.snapshot().revision(), s.revision());
    s.update("a", "SELECT 1 AS x").unwrap(); // same text: no new revision
    assert_eq!(s.revision(), 1);
    assert_eq!(s.stats().builds, 1);
    s.snapshot();
    assert_eq!(s.stats().builds, 1, "no edit, no rebuild");
    s.update("a", "SELECT 2 AS renamed").unwrap();
    assert_eq!(s.snapshot().output_columns("a"), vec!["renamed"]);
    s.clear_cache();
    assert_eq!(
        s.snapshot().build_report().mode,
        BuildMode::Full {
            reason: RebuildReason::NoCache
        }
    );
    assert_eq!(s.upsert("b", "SELECT renamed FROM a").unwrap().0, 1);
    assert_eq!(s.snapshot().pipeline().upstream()["b"].len(), 1);
}

#[test]
fn limits_refuse_edits_without_echoing_text() {
    let mut s = ProjectSession::with_options(SessionOptions {
        limits: SessionLimits {
            max_documents: 2,
            max_document_bytes: 64,
            max_total_bytes: 75,
        },
        ..SessionOptions::default()
    });
    s.add("a", "SELECT 'secret-value-1' AS x").unwrap();
    let secret = "SELECT 'secret-value-2' AS x, 'more' AS y, 'and more padding' AS z";
    let err = s.add("b", secret).unwrap_err();
    assert!(matches!(
        err,
        SessionError::LimitExceeded {
            limit: "document size",
            ..
        }
    ));
    assert!(!err.to_string().contains("secret"));
    s.add("b", "SELECT 'secret-value-3' AS y").unwrap();
    let err = s.add("c", "SELECT 1").unwrap_err();
    assert!(matches!(
        err,
        SessionError::LimitExceeded {
            limit: "document count",
            ..
        }
    ));
    let err = s
        .update("b", "SELECT 'secret-value-4' AS y, 'padding-padding' AS z")
        .unwrap_err();
    assert!(matches!(
        err,
        SessionError::LimitExceeded {
            limit: "total size",
            ..
        }
    ));
    assert!(!err.to_string().contains("secret"));
    assert_eq!(s.document_text("b"), Some("SELECT 'secret-value-3' AS y"));
    assert_eq!(s.revision(), 2, "refused edits change nothing");
    assert!(matches!(
        s.add("a", "SELECT 1"),
        Err(SessionError::DocumentExists(_))
    ));
    assert!(matches!(
        s.remove("zz"),
        Err(SessionError::UnknownDocument(_))
    ));
    assert!(matches!(
        s.add("", "SELECT 1"),
        Err(SessionError::InvalidName)
    ));
    let err = s.set_schema_ddl("CREATE TABLE secret_table (").unwrap_err();
    assert!(!err.to_string().contains("secret_table ("));
}

/// A deterministic random walk over adds, updates, removals and schema changes, checking parity
/// with a clean rebuild after every step.
#[test]
fn random_edit_walk_matches_clean_rebuilds() {
    let names = [
        "raw.a",
        "raw.b",
        "s.a",
        "s.b",
        "m.ab",
        "m.top",
        "x.solo",
        "x.solo_child",
    ];
    let variants: [&[&str]; 8] = [
        &[
            "CREATE TABLE raw.a (id INT64, v INT64, w STRING)",
            "CREATE TABLE raw.a (id INT64, v INT64)",
        ],
        &[
            "CREATE TABLE raw.b (id INT64, k STRING)",
            "SELECT 1 AS id, 'k' AS k",
        ],
        &[
            "SELECT id, v FROM raw.a",
            "SELECT * FROM raw.a",
            "SELECT id, v + 1 AS v FROM raw.a WHERE w IS NOT NULL",
            "SELECT id FROM",
        ],
        &[
            "SELECT id, k FROM raw.b",
            "SELECT b.id, b.k FROM raw.b b JOIN m.top t ON t.id = b.id",
            "config { type: \"view\" }\nSELECT id, k FROM ${ref(\"raw\", \"b\")}",
        ],
        &[
            "SELECT a.id, a.v, b.k FROM s.a a JOIN s.b b USING (id)",
            "SELECT id, SUM(v) AS total FROM s.a GROUP BY id",
            "SELECT * FROM s.a",
        ],
        &[
            "SELECT id, k FROM m.ab",
            "SELECT id, total FROM m.ab WHERE total > 10",
            "config { type: \"table\", name: \"ab\", schema: \"m\" }\nSELECT 1 AS id",
        ],
        &["SELECT 1 AS q, 2 AS r", "SELECT q FROM x.solo_child"],
        &["SELECT q * 2 AS q2 FROM x.solo", "SELECT 5 AS q"],
    ];
    let mut s = ProjectSession::new();
    let mut seed: u64 = 0x5eed_1234_abcd_0001;
    let mut next = |n: usize| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) as usize) % n
    };
    let mut reused_total = 0;
    for step in 0..80 {
        let i = next(names.len());
        let text = variants[i][next(variants[i].len())];
        match next(6) {
            0 if s.document_id(names[i]).is_some() => {
                s.remove(names[i]).unwrap();
            }
            1 => {
                let schema = if next(2) == 0 {
                    None
                } else {
                    let mut schema = SourceSchema::new();
                    schema.insert(
                        "raw.a".to_string(),
                        IndexMap::from([
                            ("id".to_string(), "INT64".to_string()),
                            ("extra".to_string(), "STRING".to_string()),
                        ]),
                    );
                    Some(schema)
                };
                s.set_schema(schema);
            }
            _ => {
                s.upsert(names[i], text).unwrap();
            }
        }
        assert_parity(&mut s, &format!("step {step}"));
        reused_total = s.stats().models_reused;
    }
    assert!(reused_total > 0, "the walk reused some analyses");
}

#[test]
fn diagnostics_of_invalid_input_do_not_echo_literals() {
    let mut s = ProjectSession::new();
    s.add(
        "a",
        "SELECT 'ssn-123-45-6789' 'pw-hunter2' FROM t WHERE x = 'tok-abc' AND",
    )
    .unwrap();
    s.add("b", "SELECT c FROM WHERE 'tok-xyz'").unwrap();
    s.add(
        "c",
        "config { type: \"table\", password: 'pw-zzz' \nSELECT 1",
    )
    .unwrap();
    let diagnostics = s.snapshot().diagnostics();
    assert!(diagnostics.len() >= 3, "{diagnostics:?}");
    for d in &diagnostics {
        for secret in ["ssn-123", "hunter2", "tok-abc", "tok-xyz", "pw-zzz"] {
            assert!(!d.message.contains(secret), "{d:?}");
        }
    }
}
