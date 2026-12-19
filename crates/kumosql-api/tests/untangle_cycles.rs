//! `untangle` carries the cycle report: edges in order, origins with lines, classes, and nothing
//! when the project has no cycle. Projects are invented folders; nothing touches the network.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Request, UntangleOptions};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-untangle-cycles-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn untangle(dir: &Dir) -> Value {
    let output = run(
        &Request::Untangle {
            project_dir: dir.0.clone(),
            compiled: None,
            compare_dir: None,
            compare_compiled: None,
            repo: None,
            usage: Vec::new(),
            generated_tags: Vec::new(),
            generated_paths: Vec::new(),
            options: UntangleOptions::default(),
            schema: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn project(dir: &Dir) {
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\n",
    );
    dir.write(
        "definitions/raw_events.sqlx",
        r#"config { type: "declaration" }"#,
    );
    dir.write(
        "definitions/events.sqlx",
        "config {type: \"incremental\"}\nSELECT id FROM ${ref(\"raw_events\")}\n${when(incremental(), `WHERE id > (SELECT MAX(id) FROM ${self()})`)}\n",
    );
}

#[test]
fn a_project_without_cycles_has_no_cycles_member() {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\n",
    );
    dir.write(
        "definitions/raw_events.sqlx",
        r#"config { type: "declaration" }"#,
    );
    dir.write(
        "definitions/events.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"raw_events\")}\n",
    );
    assert!(untangle(&dir).get("cycles").is_none());
}

#[test]
fn true_and_benign_cycles_are_reported_apart_with_origins() {
    let dir = Dir::new();
    project(&dir);
    dir.write(
        "definitions/orders.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"payments\")}\n",
    );
    dir.write(
        "definitions/payments.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    let doc = untangle(&dir);
    let cycles = &doc["cycles"];
    let cycle = &cycles["true_cycles"][0];
    assert_eq!(cycle["class"], "true_cycle");
    assert_eq!(
        cycle["models"],
        serde_json::json!(["shop.core.orders", "shop.core.payments"])
    );
    let origin = &cycle["edges"][0]["origins"][0];
    assert_eq!(origin["kind"], "ref");
    assert_eq!(origin["file"], "definitions/orders.sqlx");
    assert_eq!(origin["line"], 2);
    assert_eq!(cycles["true_cycles"].as_array().unwrap().len(), 1);
    let benign = &cycles["benign"][0];
    assert_eq!(benign["class"], "incremental_self_reference");
    assert_eq!(benign["edges"][0]["origins"][0]["line"], 3);
    assert_eq!(cycles["limits"]["max_cycles_per_component"], 8);
    assert!(cycles.get("capped").is_none());
}
