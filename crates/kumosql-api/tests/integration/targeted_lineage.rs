//! Targeted lineage and column impact through the API: one node's neighborhood, counts, NDJSON
//! records, and the merge of project lineage, job history and readers outside the project.
//!
//! Projects and exports are invented and written to throwaway folders.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{
    run, ImpactKind, ImpactView, LineageView, ParityCoreRequest, RecordFormat, Request,
};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-targeted-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn model(name: &str, query: &str, depends: &[&str]) -> Value {
    json!({
        "target": {"database": "acme", "schema": "shop", "name": name},
        "type": "table",
        "query": query,
        "dependencyTargets": depends
            .iter()
            .map(|d| json!({"database": "acme", "schema": "shop", "name": d}))
            .collect::<Vec<_>>()
    })
}

/// stg_orders -> fct_sales -> rpt_daily, a side branch and an unparseable model of its own.
fn graph(s: &Scratch) -> PathBuf {
    let graph = json!({
        "projectConfig": {"defaultDatabase": "acme", "defaultSchema": "shop"},
        "declarations": [
            {"target": {"database": "acme", "schema": "raw", "name": "orders"}},
            {"target": {"database": "acme", "schema": "raw", "name": "clicks"}}
        ],
        "tables": [
            model("stg_orders", "SELECT id, amount, region FROM `acme.raw.orders`", &[]),
            model("fct_sales", "SELECT id, amount * 2 AS doubled, region FROM `acme.shop.stg_orders`", &["stg_orders"]),
            model("rpt_daily", "SELECT region, SUM(doubled) AS total FROM `acme.shop.fct_sales` GROUP BY region", &["fct_sales"]),
            model("dim_region", "SELECT DISTINCT region FROM `acme.raw.orders`", &[]),
            model("stg_clicks", "SELECT user_id FROM `acme.raw.clicks`", &[]),
            model("rpt_clicks", "SELECT ((( FROM `acme.shop.stg_clicks`", &["stg_clicks"])
        ]
    });
    s.write("graph.json", &graph.to_string())
}

fn lineage(graph: &Path, view: LineageView) -> (i32, String) {
    let output = run(
        &Request::CompiledLineage {
            compiled_graph: graph.to_path_buf(),
            jobs: Vec::new(),
            schema: None,
            view,
        },
        false,
    );
    (output.exit_code, output.stdout)
}

fn doc(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| panic!("{text}"))
}

fn view(model: &str, column: Option<&str>, depth: Option<usize>) -> LineageView {
    LineageView {
        model: Some(model.into()),
        column: column.map(str::to_string),
        depth,
        ..LineageView::default()
    }
}

#[test]
fn a_targeted_query_reports_the_neighborhood_and_what_it_analyzed() {
    let s = Scratch::new();
    let graph = graph(&s);
    let (code, text) = lineage(&graph, view("fct_sales", Some("doubled"), None));
    assert_eq!(code, 0, "{text}");
    let report = doc(&text);
    assert_eq!(report["target"]["model"], "acme.shop.fct_sales");
    assert_eq!(
        report["target"]["upstream_models"],
        json!(["acme.shop.stg_orders", "acme.raw.orders"])
    );
    assert_eq!(
        report["target"]["downstream_models"],
        json!(["acme.shop.rpt_daily"])
    );
    // three of the six models answer the question; the rest are never traced
    assert_eq!(report["target"]["models_analyzed"], 3);
    assert_eq!(report["target"]["models_total"], 6);
    let edges: Vec<(String, String, String, String)> = report["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                format!("{}.{}", e["from"]["node"], e["from"]["column"]),
                format!("{}.{}", e["to"]["node"], e["to"]["column"]),
                e["transform"].as_str().unwrap().to_string(),
                e["direction"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(edges.len(), 3);
    assert!(edges.contains(&(
        "\"acme.shop.stg_orders\".\"amount\"".into(),
        "\"acme.shop.fct_sales\".\"doubled\"".into(),
        "computed".into(),
        "upstream".into()
    )));
    assert!(edges
        .iter()
        .any(|e| e.2 == "aggregated" && e.3 == "downstream"));
    // the unparseable model is unrelated, so its gap is not this answer's
    assert_eq!(report["complete"], true, "{report}");
    let rows = report["column_lineage"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["node"] != "acme.shop.rpt_clicks"));

    // the whole graph still reports the gap
    let (_, whole) = lineage(&graph, LineageView::default());
    let whole = doc(&whole);
    assert_eq!(whole["complete"], false);
    assert!(whole.get("target").is_none() && whole.get("edges").is_none());
}

#[test]
fn depth_summary_and_ndjson() {
    let s = Scratch::new();
    let graph = graph(&s);

    let (_, text) = lineage(&graph, view("fct_sales", Some("doubled"), Some(1)));
    let one = doc(&text);
    assert_eq!(one["edges"].as_array().unwrap().len(), 2);
    assert_eq!(one["target"]["depth"], 1);
    assert_eq!(
        one["target"]["upstream_models"],
        json!(["acme.shop.stg_orders"])
    );

    let mut counts = view("fct_sales", Some("doubled"), None);
    counts.summary = true;
    let (code, text) = lineage(&graph, counts.clone());
    assert_eq!(code, 0, "{text}");
    let report = doc(&text);
    assert_eq!(report["column_lineage"], json!([]));
    assert!(report.get("edges").is_none());
    assert_eq!(report["summary"]["upstream"]["edges"], 2);
    assert_eq!(report["summary"]["downstream"]["edges"], 1);
    assert_eq!(
        report["summary"]["downstream"]["by_transform"]["aggregated"],
        1
    );
    assert_eq!(report["summary"]["upstream"]["by_source"]["project"], 2);

    // counts and records are different outputs
    counts.format = RecordFormat::Ndjson;
    let (code, text) = lineage(&graph, counts);
    assert_eq!(code, 2, "{text}");

    let mut records = view("fct_sales", Some("doubled"), None);
    records.format = RecordFormat::Ndjson;
    let (code, text) = lineage(&graph, records.clone());
    assert_eq!(code, 0);
    assert!(text.ends_with('\n') && !text.contains("\n\n"));
    let lines: Vec<Value> = text.lines().map(doc).collect();
    assert_eq!(lines.len(), 3);
    for line in &lines {
        assert_eq!(line["schema"], "kumosql/lineage/v1");
        assert_eq!(line["record"], "edge");
        assert_eq!(line["command"], "lineage");
        assert!(line["kumosql_version"].is_string());
        for key in [
            "from",
            "to",
            "transform",
            "status",
            "source",
            "direction",
            "distance",
        ] {
            assert!(line.get(key).is_some(), "{key} in {line}");
        }
    }
    // the same bytes every time
    assert_eq!(lineage(&graph, records).1, text);

    // the whole graph streams as one level of edges
    let all = LineageView {
        format: RecordFormat::Ndjson,
        ..LineageView::default()
    };
    let (code, text) = lineage(&graph, all);
    assert_eq!(code, 0);
    assert!(text.lines().count() >= 6);
}

#[test]
fn bad_targets_are_argument_errors() {
    let s = Scratch::new();
    let graph = graph(&s);
    for bad in [
        view("nope", None, None),
        view("fct_sales", Some("missing"), None),
        LineageView {
            column: Some("doubled".into()),
            ..LineageView::default()
        },
        LineageView {
            depth: Some(1),
            ..LineageView::default()
        },
    ] {
        let (code, text) = lineage(&graph, bad);
        assert_eq!(code, 2, "{text}");
        assert_eq!(doc(&text)["error"]["kind"], "bad_arguments", "{text}");
    }
}

fn project(s: &Scratch) -> PathBuf {
    s.write("p/workflow_settings.yaml", "defaultDataset: shop\n");
    s.write(
        "p/definitions/stg_orders.sqlx",
        "config { type: \"table\" }\nselect 1 as id, 10 as amount\n",
    );
    s.write(
        "p/definitions/fct_sales.sqlx",
        "config { type: \"table\" }\nselect id, amount * 2 as doubled from ${ref(\"stg_orders\")}\n",
    );
    s.write(
        "p/definitions/rpt_daily.sqlx",
        "config { type: \"table\" }\nselect id, doubled as total from ${ref(\"fct_sales\")}\n",
    );
    s.0.join("p")
}

fn impact(dir: &Path, usage: Vec<PathBuf>, view: ImpactView) -> (i32, String) {
    let output = run(
        &Request::ParityCore(ParityCoreRequest::Impact {
            compiled: None,
            project_dir: dir.to_path_buf(),
            table: "shop.stg_orders".into(),
            column: Some("amount".into()),
            kind: Some(ImpactKind::DropColumn),
            schema: None,
            usage,
            view,
        }),
        false,
    );
    (output.exit_code, output.stdout)
}

const ROWS: &str = "consumer,consumer_type,table,columns,last_seen,frequency\n\
Weekly sales board,bi_workbook,shop.fct_sales,doubled,2026-11-12,42\n\
Region board,dashboard,shop.fct_sales,region,2026-11-11,7\n\
nightly_export,scheduled_job,shop.rpt_daily,,2026-11-12,30\n";

#[test]
fn impact_by_column_merges_project_jobs_and_readers() {
    let s = Scratch::new();
    let dir = project(&s);
    let usage = s.write("usage.csv", ROWS);
    let jobs = s.write(
        "history.json",
        &json!([{
            "job_id": "summary_job",
            "statement_type": "SELECT",
            "destination_table": "shop.job_summary",
            "query": "SELECT total AS grand FROM `shop.rpt_daily`"
        }])
        .to_string(),
    );
    let view = ImpactView {
        jobs: vec![jobs],
        ..ImpactView::default()
    };
    let (code, text) = impact(&dir, vec![usage.clone()], view.clone());
    assert_eq!(code, 0, "{text}");
    let report = doc(&text);
    let column = &report["column_impact"];
    assert_eq!(
        column["target"],
        json!({"node": "shop.stg_orders", "column": "amount"})
    );
    let edges: Vec<(String, String, String)> = column["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["to"]["node"].as_str().unwrap().to_string(),
                e["transform"].as_str().unwrap().to_string(),
                e["source"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        edges,
        [
            ("shop.fct_sales".into(), "computed".into(), "project".into()),
            ("shop.rpt_daily".into(), "rename".into(), "project".into()),
            ("shop.job_summary".into(), "rename".into(), "jobs".into()),
        ]
    );
    // readers of the changed column and of each column built from it, by where they come from
    let consumers: Vec<(String, String, String)> = column["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["consumer"].as_str().unwrap().to_string(),
                c["source"].as_str().unwrap().to_string(),
                c["via"]["column"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        consumers,
        [
            ("Weekly sales board".into(), "bi".into(), "doubled".into()),
            ("nightly_export".into(), "jobs".into(), "total".into()),
        ]
    );
    assert_eq!(column["summary"]["consumers"]["total"], 2);
    assert_eq!(
        column["summary"]["consumers"]["by_source"],
        json!({"bi": 1, "jobs": 1})
    );
    assert_eq!(
        column["summary"]["downstream"]["by_source"],
        json!({"jobs": 1, "project": 2})
    );

    // depth stops the walk; counts-only drops the lists
    let (_, text) = impact(
        &dir,
        vec![usage.clone()],
        ImpactView {
            depth: Some(1),
            summary: true,
            ..view.clone()
        },
    );
    let short = doc(&text);
    assert_eq!(short["column_impact"]["summary"]["downstream"]["edges"], 1);
    assert!(short["column_impact"].get("edges").is_none());
    assert!(short["column_impact"].get("consumers").is_none());

    // the same facts as records: edges, then consumers
    let (code, text) = impact(
        &dir,
        vec![usage],
        ImpactView {
            format: RecordFormat::Ndjson,
            ..view
        },
    );
    assert_eq!(code, 0, "{text}");
    let kinds: Vec<String> = text
        .lines()
        .map(|l| doc(l)["record"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["edge", "edge", "edge", "consumer", "consumer"]);
    assert!(text.lines().all(|l| doc(l)["command"] == "impact"));
}

#[test]
fn impact_without_a_column_has_no_column_report() {
    let s = Scratch::new();
    let dir = project(&s);
    let output = run(
        &Request::ParityCore(ParityCoreRequest::Impact {
            compiled: None,
            project_dir: dir,
            table: "shop.stg_orders".into(),
            column: None,
            kind: None,
            schema: None,
            usage: vec![],
            view: ImpactView::default(),
        }),
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    assert!(doc(&output.stdout).get("column_impact").is_none());
    // records need a column
    let (code, _) = {
        let output = run(
            &Request::ParityCore(ParityCoreRequest::Impact {
                compiled: None,
                project_dir: s.0.join("p"),
                table: "shop.stg_orders".into(),
                column: None,
                kind: None,
                schema: None,
                usage: vec![],
                view: ImpactView {
                    format: RecordFormat::Ndjson,
                    ..ImpactView::default()
                },
            }),
            false,
        );
        (output.exit_code, output.stdout)
    };
    assert_eq!(code, 2);
}
