//! A compiled Dataform graph as the project input, the safe-subset evaluator for `includes/`
//! helpers, and declarations made in a loop. Synthetic projects held in memory, offline.

use std::collections::BTreeMap;

use kumosql_pipeline::actions::action_records;
use kumosql_pipeline::loader::load_from_files_with;
use kumosql_pipeline::{InputResolution, LoadOptions};
use serde_json::json;

const CALENDAR: &str = r#"
// fiscal calendar helpers
const WEEK = "WEEK(MONDAY)";
function fiscalWeekStart(col) {
  return `DATE_TRUNC(${col}, ${WEEK})`;
}
function today() { return new Date().toISOString(); }
module.exports = { fiscalWeekStart, today };
"#;

fn project(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files: BTreeMap<String, String> = [
        (
            "workflow_settings.yaml",
            "defaultProject: acme\ndefaultDataset: core\n",
        ),
        ("includes/calendar.js", CALENDAR),
        (
            "definitions/sources.js",
            r#"declare({ database: "acme", schema: "raw", name: "orders" });"#,
        ),
    ]
    .into_iter()
    .map(|(p, t)| (p.to_string(), t.to_string()))
    .collect();
    for (path, text) in extra {
        files.insert((*path).to_string(), (*text).to_string());
    }
    files
}

const WEEKLY: &str = "config { type: \"table\" }\nSELECT ${calendar.fiscalWeekStart(\"order_date\")} AS week, COUNT(*) AS n\nFROM ${ref(\"orders\")}\nGROUP BY week\n";

fn graph() -> serde_json::Value {
    json!({
        "tables": [{
            "type": "table",
            "target": {"database": "acme", "schema": "core", "name": "weekly"},
            "fileName": "definitions/weekly.sqlx",
            "query": "SELECT DATE_TRUNC(order_date, WEEK(MONDAY)) AS week, COUNT(*) AS n\nFROM `acme.raw.orders`\nGROUP BY week",
            "dependencyTargets": [{"database": "acme", "schema": "raw", "name": "orders"}]
        }],
        "declarations": [{
            "target": {"database": "acme", "schema": "raw", "name": "orders"},
            "fileName": "definitions/sources.js"
        }]
    })
}

#[test]
fn safe_subset_inlines_a_helper_without_a_graph() {
    let files = project(&[("definitions/weekly.sqlx", WEEKLY)]);
    let pipeline = load_from_files_with(&files, &LoadOptions::default()).unwrap();
    let model = &pipeline.models["acme.core.weekly"];
    assert!(
        model
            .sql
            .contains("DATE_TRUNC(order_date, WEEK(MONDAY)) AS week"),
        "{}",
        model.sql
    );
    assert!(model.masked_expressions.is_empty(), "{model:?}");
    assert!(!model.sql.contains("__sqlx_token"));
    assert_eq!(model.dependencies.len(), 1);
    assert!(
        pipeline
            .diagnostics
            .iter()
            .all(|d| d.code != "include_helper_unevaluated" && d.code != "unresolved_template"),
        "{:?}",
        pipeline.diagnostics
    );
    // the original text is unchanged
    assert_eq!(model.raw_text, WEEKLY);
    assert_eq!(
        pipeline.input_resolution(),
        InputResolution {
            from_compiled_graph: 0,
            from_sqlx: 2
        }
    );
}

#[test]
fn a_helper_outside_the_subset_is_reported_with_file_function_and_reason() {
    let text =
        "config { type: \"table\" }\nSELECT ${calendar.today()} AS d FROM ${ref(\"orders\")}\n";
    let files = project(&[("definitions/stamp.sqlx", text)]);
    let pipeline = load_from_files_with(&files, &LoadOptions::default()).unwrap();
    let model = &pipeline.models["acme.core.stamp"];
    // nothing ran: the expression stays masked
    assert_eq!(model.masked_expressions, vec!["${calendar.today()}"]);
    let found: Vec<_> = pipeline
        .diagnostics
        .iter()
        .filter(|d| d.code == "include_helper_unevaluated")
        .collect();
    assert_eq!(found.len(), 1, "{:?}", pipeline.diagnostics);
    assert_eq!(found[0].model, "acme.core.stamp");
    let message = &found[0].message;
    assert!(message.contains("includes/calendar.js"), "{message}");
    assert!(message.contains("today"), "{message}");
    assert!(message.contains("unsupported_syntax"), "{message}");
    let report = action_records(&pipeline);
    let unknown = report
        .unknown
        .iter()
        .find(|u| u.code == "include_helper_unevaluated")
        .expect("listed under unknown");
    assert_eq!(unknown.file, "definitions/stamp.sqlx");
    assert!(unknown.reason.contains("includes/calendar.js"));
}

#[test]
fn a_compiled_graph_is_the_truth_and_the_files_keep_their_paths() {
    let text = "config { type: \"table\" }\nSELECT ${calendar.today()} AS d, ${ref(\"orders\")}.x FROM ${ref(\"orders\")}\n";
    let files = project(&[
        ("definitions/weekly.sqlx", WEEKLY),
        ("definitions/stamp.sqlx", text),
    ]);
    // an action the graph does not list stays as read from its file
    let options = LoadOptions {
        compiled_graph: Some(graph()),
        ..LoadOptions::default()
    };
    let pipeline = load_from_files_with(&files, &options).unwrap();
    let weekly = &pipeline.models["acme.core.weekly"];
    assert!(weekly
        .sql
        .starts_with("SELECT DATE_TRUNC(order_date, WEEK(MONDAY))"));
    assert!(weekly.sql.contains("`acme.raw.orders`"));
    assert!(weekly.masked_expressions.is_empty());
    assert_eq!(weekly.path.as_deref(), Some("definitions/weekly.sqlx"));
    assert!(pipeline.sources.contains_key("acme.raw.orders"));
    // the raw-only action keeps its masked expression and its file
    let stamp = &pipeline.models["acme.core.stamp"];
    assert_eq!(stamp.masked_expressions[0], "${calendar.today()}");
    assert_eq!(stamp.path.as_deref(), Some("definitions/stamp.sqlx"));
    // the model, the declaration (graph) and the raw-only action (files)
    assert_eq!(
        pipeline.input_resolution(),
        InputResolution {
            from_compiled_graph: 2,
            from_sqlx: 1
        }
    );
    let report = action_records(&pipeline);
    assert_eq!(report.resolution, pipeline.input_resolution());
    let files_of: Vec<_> = report
        .actions
        .iter()
        .map(|a| (a.name.as_str(), a.file.as_deref()))
        .collect();
    assert!(files_of.contains(&("weekly", Some("definitions/weekly.sqlx"))));
    // no gap is reported for what the graph covers
    assert!(report
        .unknown
        .iter()
        .all(|u| u.file != "definitions/weekly.sqlx"));
    assert!(pipeline
        .diagnostics
        .iter()
        .any(|d| d.code == "compiled_graph_read"));
}

#[test]
fn a_graph_without_the_raw_project_still_loads() {
    let graph = graph();
    let pipeline = kumosql_pipeline::load_compiled_graph_value(&graph, None).unwrap();
    assert_eq!(
        pipeline.input_resolution(),
        InputResolution {
            from_compiled_graph: 2,
            from_sqlx: 0
        }
    );
}

#[test]
fn declarations_made_in_a_loop_are_sources_not_missing_refs() {
    let loops = r#"
const feeds = ["clicks", "views"];
["orders", "customers"].forEach(name => {
  declare({ database: "acme", schema: "raw", name });
});
for (const feed of feeds) {
  declare({ database: "acme", schema: "feeds", name: feed });
}
[{ schema: "billing", name: "invoices" }].forEach(function (t) {
  declare({ database: "acme", schema: t.schema, name: t.name });
});
"#;
    let report = "config { type: \"table\" }\nSELECT * FROM ${ref(\"customers\")}\nJOIN ${ref(\"clicks\")} USING (id)\nJOIN ${ref(\"invoices\")} USING (id)\nJOIN ${ref(\"views\")} USING (id)\n";
    let mut files = project(&[
        ("definitions/loop.js", loops),
        ("definitions/rep.sqlx", report),
    ]);
    files.remove("definitions/sources.js");
    let pipeline = load_from_files_with(&files, &LoadOptions::default()).unwrap();
    for key in [
        "acme.raw.orders",
        "acme.raw.customers",
        "acme.feeds.clicks",
        "acme.feeds.views",
        "acme.billing.invoices",
    ] {
        assert!(
            pipeline.sources.contains_key(key),
            "{key}: {:?}",
            pipeline.sources
        );
    }
    assert!(
        pipeline.diagnostics.iter().all(|d| d.code != "missing_ref"
            && d.code != "js_declaration_dynamic"
            && d.code != "unsupported_ref"),
        "{:?}",
        pipeline.diagnostics
    );
    let rep = &pipeline.models["acme.core.rep"];
    assert_eq!(rep.dependencies.len(), 4, "{:?}", rep.dependencies);
}
