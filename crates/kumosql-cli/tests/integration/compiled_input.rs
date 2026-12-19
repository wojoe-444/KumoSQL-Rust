//! `--compiled FILE` on the project commands: the compiled graph is the source of truth, the
//! `.sqlx` files keep supplying paths, and every report says how many actions came from each.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn kumosql(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(BIN)
        .args(args)
        .env_remove("RUST_BACKTRACE")
        .output()
        .expect("kumosql runs");
    (
        out.status.code().expect("exited"),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn schema_of(command: &str) -> Value {
    let (code, out, err) = kumosql(&["schema", command]);
    assert_eq!(code, 0, "{err}");
    serde_json::from_str(&out).unwrap()
}

fn checked(args: &[&str], command: &str) -> Value {
    let (code, out, err) = kumosql(args);
    assert_eq!(code, 0, "stderr: {err}\nstdout: {out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let validator = jsonschema::validator_for(&schema_of(command)).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{command}: {}\n{out}", errors.join("\n"));
    doc
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-compiled-input")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn path(&self, relative: &str) -> String {
        self.0.join(relative).to_string_lossy().into_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const CALENDAR: &str =
    "function today() { return new Date().toISOString(); }\nmodule.exports = { today };\n";
const WEEKLY: &str = "config { type: \"table\" }\nSELECT ${calendar.today()} AS d, COUNT(*) AS n\nFROM ${ref(\"orders\")}\nGROUP BY d\n";
const GRAPH: &str = r#"{
  "tables": [{
    "type": "table",
    "target": {"database": "acme", "schema": "core", "name": "weekly"},
    "fileName": "definitions/weekly.sqlx",
    "query": "SELECT CAST(CURRENT_DATE() AS STRING) AS d, COUNT(*) AS n FROM `acme.raw.orders` GROUP BY d",
    "dependencyTargets": [{"database": "acme", "schema": "raw", "name": "orders"}]
  }],
  "declarations": [{"target": {"database": "acme", "schema": "raw", "name": "orders"}, "fileName": "definitions/orders.sqlx"}]
}"#;

fn project(name: &str) -> Dir {
    let dir = Dir::new(name);
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: core\n",
    );
    dir.write("includes/calendar.js", CALENDAR);
    dir.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"acme\", schema: \"raw\", name: \"orders\" }\n",
    );
    dir.write("definitions/weekly.sqlx", WEEKLY);
    dir.write("graph.json", GRAPH);
    dir
}

#[test]
fn actions_reports_where_each_action_was_resolved() {
    let dir = project("actions");
    let root = dir.path("");
    let plain = checked(&["actions", &root], "actions");
    assert_eq!(plain["resolution"]["from_compiled_graph"], 0);
    assert_eq!(plain["resolution"]["from_sqlx"], 2);
    // the helper is outside the safe subset: reported with its file, never run
    assert!(plain["unknown"].as_array().unwrap().iter().any(|u| {
        u["code"] == "include_helper_unevaluated"
            && u["reason"]
                .as_str()
                .unwrap()
                .contains("includes/calendar.js")
    }));

    let graph = dir.path("graph.json");
    for flag in ["--compiled", "--compiled-graph"] {
        let doc = checked(&["actions", &root, flag, &graph], "actions");
        assert_eq!(doc["resolution"]["from_compiled_graph"], 2, "{flag}");
        assert_eq!(doc["resolution"]["from_sqlx"], 0, "{flag}");
        let weekly = doc["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "weekly")
            .unwrap();
        // the file stays the .sqlx path
        assert_eq!(weekly["file"], "definitions/weekly.sqlx");
        assert_eq!(weekly["refs"][0]["name"], "orders");
        assert!(doc["unknown"].as_array().unwrap().is_empty(), "{doc}");
    }
}

#[test]
fn project_commands_accept_the_graph_and_count_actions() {
    let dir = project("commands");
    let root = dir.path("");
    let graph = dir.path("graph.json");
    let transforms = checked(&["transforms", &root, "--compiled", &graph], "transforms");
    assert_eq!(transforms["resolution"]["from_compiled_graph"], 2);
    let untangle = checked(
        &["untangle", &root, "--compiled", &graph, "--compare", &root],
        "untangle",
    );
    assert_eq!(untangle["resolution"]["from_compiled_graph"], 2);
    assert_eq!(untangle["compare_resolution"]["from_compiled_graph"], 0);
    let compared = checked(
        &[
            "untangle",
            &root,
            "--compare",
            &root,
            "--compare-compiled",
            &graph,
        ],
        "untangle",
    );
    assert_eq!(compared["resolution"]["from_sqlx"], 2);
    assert_eq!(compared["compare_resolution"]["from_compiled_graph"], 2);
    let report = checked(
        &[
            "change-report",
            &root,
            &root,
            "--base-compiled",
            &graph,
            "--compiled",
            &graph,
        ],
        "change-report",
    );
    assert_eq!(report["resolution"]["base"]["from_compiled_graph"], 2);
    assert_eq!(report["resolution"]["head"]["from_compiled_graph"], 2);
    let lineage = checked(&["lineage", "--compiled", &graph], "lineage");
    assert_eq!(lineage["resolution"]["from_compiled_graph"], 2);
    let alias = checked(&["lineage", "--compiled-graph", &graph], "lineage");
    assert_eq!(alias["column_lineage"], lineage["column_lineage"]);
}

#[test]
fn a_bad_graph_is_an_input_error_without_its_content() {
    let dir = project("bad");
    dir.write("not_a_graph.json", "{\"secret_marker\": 1}");
    let root = dir.path("");
    for bad in [dir.path("not_a_graph.json"), dir.path("missing.json")] {
        let (code, out, err) = kumosql(&["actions", &root, "--compiled", &bad]);
        assert_ne!(code, 0);
        assert!(!out.contains("secret_marker") && !err.contains("secret_marker"));
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["schema"], "kumosql/error/v1");
    }
}
