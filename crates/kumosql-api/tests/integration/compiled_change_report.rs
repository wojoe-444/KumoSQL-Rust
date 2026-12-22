//! `change-report` over a compiled Dataform graph: a compiled model is verified on the SQL the
//! graph holds, readers list models and assertions apart, and `complete: false` says why.
//!
//! Small projects are written to throwaway folders. Offline.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-compiled-report-{}-{}",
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

/// A helper outside the safe subset: the raw file keeps its `${...}` masked.
const CLOCK: &str =
    "function today() { return new Date().toISOString(); }\nmodule.exports = { today };\n";

/// One project folder: a declared `orders`, a `daily` table whose text holds a template, an
/// assertion over `daily` and optionally an operation over `daily`.
fn project(s: &Scratch, name: &str, filter: &str, operation: Option<&str>) -> PathBuf {
    s.write(
        &format!("{name}/workflow_settings.yaml"),
        "defaultProject: acme\ndefaultDataset: core\n",
    );
    s.write(&format!("{name}/includes/clock.js"), CLOCK);
    s.write(
        &format!("{name}/definitions/orders.sqlx"),
        "config { type: \"declaration\", database: \"acme\", schema: \"raw\", name: \"orders\" }\n",
    );
    s.write(
        &format!("{name}/definitions/daily.sqlx"),
        &format!(
            "config {{ type: \"table\" }}\nSELECT id, ${{clock.today()}} AS d\nFROM ${{ref(\"orders\")}}\n{filter}\n"
        ),
    );
    s.write(
        &format!("{name}/definitions/daily_ok.sqlx"),
        "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"daily\")} WHERE id < 0\n",
    );
    if let Some(text) = operation {
        s.write(
            &format!("{name}/definitions/cleanup.sqlx"),
            &format!("config {{ type: \"operations\" }}\n{text}\n"),
        );
    }
    s.0.join(name)
}

fn target(schema: &str, name: &str) -> Value {
    json!({"database": "acme", "schema": schema, "name": name})
}

/// The compiled graph of [`project`]. `operation` is `(query, dependencies)` of `cleanup`.
fn graph(filter: &str, operation: Option<(&str, Vec<Value>)>) -> Value {
    let mut graph = json!({
        "tables": [{
            "type": "table",
            "target": target("core", "daily"),
            "fileName": "definitions/daily.sqlx",
            "query": format!("SELECT id, CURRENT_DATE() AS d FROM `acme.raw.orders` {filter}"),
            "dependencyTargets": [target("raw", "orders")]
        }],
        "assertions": [{
            "target": target("dataform_assertions", "daily_ok"),
            "fileName": "definitions/daily_ok.sqlx",
            "query": "SELECT * FROM `acme.core.daily` WHERE id < 0",
            "dependencyTargets": [target("core", "daily")]
        }],
        "declarations": [{
            "target": target("raw", "orders"),
            "fileName": "definitions/orders.sqlx"
        }]
    });
    if let Some((query, dependencies)) = operation {
        graph["operations"] = json!([{
            "target": target("core", "cleanup"),
            "fileName": "definitions/cleanup.sqlx",
            "queries": [query],
            "dependencyTargets": dependencies
        }]);
    }
    graph
}

fn report(base: &Path, head: &Path, graphs: Option<(PathBuf, PathBuf)>, schema: &Path) -> Value {
    let (base_compiled, head_compiled) = match graphs {
        Some((b, h)) => (Some(b), Some(h)),
        None => (None, None),
    };
    let output = run(
        &Request::ChangeReport {
            costs: None,
            base: base.to_path_buf(),
            head: head.to_path_buf(),
            base_compiled,
            head_compiled,
            repo: None,
            schema: Some(schema.to_path_buf()),
            usage: Vec::new(),
            cost: Default::default(),
            gates: Default::default(),
            overlaps: false,
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn change<'a>(report: &'a Value, model: &str) -> &'a Value {
    report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == model)
        .unwrap_or_else(|| panic!("{model} not in {report}"))
}

fn setup(operation: Option<(&str, Vec<Value>)>, raw_operation: Option<&str>) -> (Scratch, Value) {
    let s = Scratch::new();
    let schema = s.write("schema.sql", "CREATE TABLE `acme.raw.orders` (id INT64);\n");
    let base = project(&s, "base", "WHERE 1 = 1", raw_operation);
    let head = project(&s, "head", "", raw_operation);
    let base_graph = s.write(
        "base.json",
        &graph("WHERE 1 = 1", operation.clone()).to_string(),
    );
    let head_graph = s.write("head.json", &graph("", operation).to_string());
    let doc = report(&base, &head, Some((base_graph, head_graph)), &schema);
    (s, doc)
}

#[test]
fn a_compiled_model_is_verified_on_the_graphs_sql_not_the_raw_template() {
    let s = Scratch::new();
    let schema = s.write("schema.sql", "CREATE TABLE `acme.raw.orders` (id INT64);\n");
    let base = project(&s, "base", "WHERE 1 = 1", None);
    let head = project(&s, "head", "", None);
    // without the graph the helper stays masked and the proof cannot read the model
    let raw = report(&base, &head, None, &schema);
    assert_eq!(
        change(&raw, "core.daily")["verification"]["unknown_reason"]["code"],
        "masked_template",
        "{raw}"
    );
    // with it the graph's SQL is compared: no masked template, and a proof is attempted
    let base_graph = s.write("base.json", &graph("WHERE 1 = 1", None).to_string());
    let head_graph = s.write("head.json", &graph("", None).to_string());
    let compiled = report(&base, &head, Some((base_graph, head_graph)), &schema);
    let daily = change(&compiled, "core.daily");
    assert_ne!(
        daily["verification"]["unknown_reason"]["code"], "masked_template",
        "{daily}"
    );
    assert!(
        daily["verification"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["kind"] == "equivalence_proof"),
        "{daily}"
    );
    assert!(
        !daily.to_string().contains("CURRENT_DATE"),
        "no SQL in the report"
    );
}

#[test]
fn readers_list_models_and_assertions_apart() {
    let (_s, doc) = setup(None, None);
    let consumers = &change(&doc, "core.daily")["consumers"];
    assert_eq!(consumers["models"], json!([]), "{consumers}");
    assert_eq!(
        consumers["assertions"],
        json!(["dataform_assertions.daily_ok"])
    );
    assert_eq!(consumers["complete"], true);
    assert_eq!(consumers["incomplete_reasons"], json!([]));
    // the counts keep assertions apart too
    let head = &doc["resolution"]["head"];
    assert_eq!(head["from_compiled_graph"], 3, "{head}");
    assert_eq!(head["assertions"]["from_compiled_graph"], 1);
    assert_eq!(head["assertions"]["from_sqlx"], 0);
}

#[test]
fn a_compiled_action_with_graph_dependencies_does_not_make_the_report_incomplete() {
    // the operation's text cannot be parsed, but the graph says what it depends on
    let unparsable = "FOO BAR ??? BAZ";
    let (_s, doc) = setup(Some((unparsable, vec![target("core", "daily")])), None);
    let diagnostics = doc["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics
            .iter()
            .any(|d| d["code"] == "parse_error" && d["asset"] == "acme.core.cleanup"),
        "{diagnostics:?}"
    );
    let consumers = &change(&doc, "core.daily")["consumers"];
    assert_eq!(consumers["models"], json!(["core.cleanup"]), "{consumers}");
    assert_eq!(consumers["complete"], true, "{consumers}");
    assert_eq!(consumers["incomplete_reasons"], json!([]));
}

#[test]
fn a_gap_nothing_declares_is_reported_with_its_code_and_actions() {
    // the graph lists the operation without dependencies: what it reads is unknown
    let (_s, doc) = setup(Some(("FOO BAR ??? BAZ", Vec::new())), None);
    let consumers = &change(&doc, "core.daily")["consumers"];
    assert_eq!(consumers["complete"], false, "{consumers}");
    assert_eq!(
        consumers["incomplete_reasons"],
        json!([
            {"code": "parse_error", "affected": ["core.cleanup"]},
            {"code": "unknown_reads", "affected": ["core.cleanup"]}
        ]),
        "{consumers}"
    );
    // the reasons name actions, never SQL
    assert!(!consumers.to_string().contains("FOO"));

    // an action read from raw files has no graph to declare its reads
    let s = Scratch::new();
    let schema = s.write("schema.sql", "CREATE TABLE `acme.raw.orders` (id INT64);\n");
    let base = project(&s, "base", "WHERE 1 = 1", Some("FOO BAR ??? BAZ"));
    let head = project(&s, "head", "", Some("FOO BAR ??? BAZ"));
    let doc = report(&base, &head, None, &schema);
    let consumers = &change(&doc, "core.daily")["consumers"];
    assert_eq!(consumers["complete"], false, "{consumers}");
    let reasons = consumers["incomplete_reasons"].as_array().unwrap();
    assert!(
        reasons
            .iter()
            .any(|r| r["code"] == "parse_error" && r["affected"] == json!(["core.cleanup"])),
        "{reasons:?}"
    );
}

#[test]
fn the_reasons_are_sorted_and_stable() {
    let first = setup(Some(("FOO BAR ??? BAZ", Vec::new())), None).1;
    let second = setup(Some(("FOO BAR ??? BAZ", Vec::new())), None).1;
    assert_eq!(
        change(&first, "core.daily")["consumers"],
        change(&second, "core.daily")["consumers"]
    );
}
