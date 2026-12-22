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
pub(crate) fn every_project_command_accepts_the_graph_and_counts_actions() {
    let dir = project("everywhere");
    let root = dir.path("");
    let graph = dir.path("graph.json");
    let commands: [(&str, &[&str]); 16] = [
        ("shared-models", &[]),
        ("overlap", &["--model", "weekly"]),
        ("rollups", &["--model", "weekly"]),
        ("view-candidates", &[]),
        ("repeated-work", &[]),
        ("advisor", &[]),
        ("table-profile", &[]),
        ("duplicate-drift", &[]),
        ("metric-candidates", &[]),
        (
            "metric-diff",
            &["--left", "weekly.d", "--right", "weekly.n"],
        ),
        ("incremental", &[]),
        ("find-expression", &["-e", "amount * 2 + 1"]),
        ("definition-conflicts", &[]),
        ("policy-tags", &[]),
        ("shared-logic", &[]),
        ("filter-pushdown", &[]),
    ];
    for (command, extra) in commands {
        for flag in ["--compiled", "--compiled-graph"] {
            let mut args = vec![command, root.as_str(), flag, graph.as_str()];
            args.extend_from_slice(extra);
            let doc = checked(&args, command);
            assert_eq!(doc["resolution"]["from_compiled_graph"], 2, "{command}");
            assert_eq!(doc["resolution"]["from_sqlx"], 0, "{command}");
        }
    }
    // without the graph every action counts under from_sqlx
    let plain = checked(&["advisor", &root], "advisor");
    assert_eq!(plain["resolution"]["from_compiled_graph"], 0);
    assert_eq!(plain["resolution"]["from_sqlx"], 2);
}

/// The commands of a `PROJECT_DIR` whose reports only the raw files fed before.
#[test]
fn the_graph_and_fact_commands_accept_the_graph_and_count_actions() {
    let dir = project("graph-and-facts");
    dir.write("schema.sql", "CREATE TABLE `acme.raw.orders` (id INT64);\n");
    dir.write(
        "reads.csv",
        "job_id,referenced_table,referenced_column,destination_table\n\
         j1,acme.raw.orders,id,acme.core.weekly\n",
    );
    let root = dir.path("");
    let graph = dir.path("graph.json");
    let schema = dir.path("schema.sql");
    let reads = dir.path("reads.csv");
    let commands: [(&[&str], &str, &[&str]); 15] = [
        (&["facts"], "facts", &[]),
        (&["facts-propagate"], "facts-propagate", &[]),
        (&["assertions"], "assertions", &[]),
        (&["pipeline-graph"], "pipeline-graph", &[]),
        (&["impact"], "impact", &["--table", "orders"]),
        (
            &["schema-change"],
            "schema-change",
            &["--before", &schema, "--after", &schema],
        ),
        (&["project-checks"], "project-checks", &[]),
        (&["column-docs"], "column-docs", &[]),
        (&["coverage"], "coverage", &[]),
        (&["infer-schema"], "infer-schema", &[]),
        (&["duplicates"], "duplicates", &[]),
        (&["metric-definition"], "metric-definition", &[]),
        (
            &["metric-proof"],
            "metric-proof",
            &["--left", "weekly.n", "--right", "weekly.n"],
        ),
        (&["metrics", "consistency"], "metric-consistency", &[]),
        (
            &["job-lineage-compare"],
            "job-lineage-compare",
            &["--job-lineage", &reads],
        ),
    ];
    for (command, schema_name, extra) in commands {
        let mut args = command.to_vec();
        args.push(&root);
        args.extend_from_slice(extra);
        let plain = checked(&args, schema_name);
        assert_eq!(plain["resolution"]["from_sqlx"], 2, "{command:?}");
        for flag in ["--compiled", "--compiled-graph"] {
            let mut args = args.clone();
            args.extend([flag, graph.as_str()]);
            let doc = checked(&args, schema_name);
            assert_eq!(doc["resolution"]["from_compiled_graph"], 2, "{command:?}");
            assert_eq!(doc["resolution"]["from_sqlx"], 0, "{command:?}");
        }
    }
    // the config key does the same for a command and for a subcommand
    dir.write("kumosql.yaml", "compiled: graph.json\n");
    let config = dir.path("kumosql.yaml");
    for (command, schema_name) in [
        (vec!["facts"], "facts"),
        (vec!["metrics", "consistency"], "metric-consistency"),
    ] {
        let mut args = command.clone();
        args.extend([root.as_str(), "--config", config.as_str()]);
        let doc = checked(&args, schema_name);
        assert_eq!(doc["resolution"]["from_compiled_graph"], 2, "{command:?}");
    }
}

/// The graph is the only source of a table that JavaScript publishes: what each command says
/// about it changes with the graph.
#[test]
fn a_table_that_only_the_graph_lists_is_known_to_the_graph_commands() {
    let dir = project("generated");
    let graph: Value = serde_json::from_str(GRAPH).unwrap();
    let mut graph = graph;
    graph["tables"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "type": "table",
            "target": {"database": "acme", "schema": "core", "name": "generated"},
            "fileName": "definitions/generated.js",
            "query": "SELECT d, SUM(n) AS total FROM `acme.core.weekly` GROUP BY d",
            "dependencyTargets": [{"database": "acme", "schema": "core", "name": "weekly"}]
        }));
    dir.write("generated.json", &graph.to_string());
    dir.write(
        "run.malloy",
        "source: s is bigquery.table('acme.raw.orders') extend { measure: n is count() }\n\
         run: s -> { aggregate: n }\n",
    );
    let root = dir.path("");
    let graph = dir.path("generated.json");
    let run = dir.path("run.malloy");
    let with = |args: &[&str], schema: &str| {
        let mut args = args.to_vec();
        args.extend(["--compiled", graph.as_str()]);
        checked(&args, schema)
    };

    let nodes = |doc: &Value| doc["nodes"].as_array().unwrap().len();
    let plain = checked(&["pipeline-graph", &root], "pipeline-graph");
    let compiled = with(&["pipeline-graph", &root], "pipeline-graph");
    assert_eq!(nodes(&compiled), nodes(&plain) + 1);

    let args = ["impact", &root, "--table", "weekly"];
    assert_eq!(checked(&args, "impact")["affected"], serde_json::json!([]));
    let affected = with(&args, "impact");
    assert_eq!(affected["affected"].as_array().unwrap().len(), 1);

    // the commands of `--project`
    let args = ["warehouse-lineage", "--project", &root];
    let of = |doc: &Value| {
        doc["columns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c.to_string().contains("acme.core.generated"))
            .count()
    };
    assert_eq!(of(&checked(&args, "warehouse-lineage")), 0);
    let table = with(&args, "warehouse-lineage");
    assert_eq!(table["resolution"]["from_compiled_graph"], 3);
    assert!(of(&table) > 0, "{table}");

    let args = [
        "fingerprint-sql",
        "--project",
        &root,
        "--before-dataset",
        "a",
        "--after-dataset",
        "b",
        "--model",
        "generated",
    ];
    assert_eq!(kumosql(&args).0, 2);
    let sql = with(&args, "fingerprint-sql");
    assert_eq!(sql["tables"].as_array().unwrap().len(), 1);
    assert_eq!(sql["resolution"]["from_compiled_graph"], 3);

    let args = ["check-malloy", &run, "--project", &root];
    let malloy = with(&args, "check-malloy");
    assert_eq!(malloy["resolution"]["from_compiled_graph"], 3);
    let args = ["serve", &run, "--target", "generated", "--project", &root];
    assert_eq!(checked(&args, "serve")["target_model"], Value::Null);
    let serve = with(&args, "serve");
    assert_ne!(serve["target_model"], Value::Null);
    assert_eq!(serve["resolution"]["from_compiled_graph"], 3);

    // to-sqlx asks for no declaration of a table the project builds
    dir.write(
        "q.sql",
        "CREATE TABLE `acme.core.report` AS SELECT total FROM `acme.core.generated`;\n",
    );
    let query = dir.path("q.sql");
    let args = ["to-sqlx", &query, "--project", &root];
    let undeclared = |doc: &Value| {
        let tables = &doc["project_changes"]["undeclared_tables"];
        tables.as_array().unwrap().len()
    };
    assert_eq!(undeclared(&checked(&args, "to-sqlx")), 1);
    assert_eq!(undeclared(&with(&args, "to-sqlx")), 0);

    // without --project there is nothing for the graph to complete
    let (code, out, _) = kumosql(&["check-malloy", &run, "--compiled", &graph]);
    assert_eq!(code, 2);
    assert!(out.contains("--project"), "{out}");
}

#[test]
fn ci_check_takes_a_graph_for_each_side() {
    let dir = project("ci-check");
    let root = dir.path("");
    let graph = dir.path("graph.json");
    let doc = checked(
        &[
            "ci-check",
            &root,
            &root,
            "--base-compiled",
            &graph,
            "--compiled",
            &graph,
        ],
        "ci-check",
    );
    assert_eq!(doc["resolution"]["base"]["from_compiled_graph"], 2);
    assert_eq!(doc["resolution"]["head"]["from_compiled_graph"], 2);
    assert_eq!(doc["snapshots"]["base"]["kind"], "folder");
    let plain = checked(&["ci-check", &root, &root], "ci-check");
    assert_eq!(plain["resolution"]["head"]["from_sqlx"], 2);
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

/// A project and graph pair for a change to `weekly`, with an assertion over it and an operation
/// whose text cannot be parsed. `deps` are the operation's graph dependencies.
fn changing_project(name: &str, filter: &str, deps: &str) -> Dir {
    let dir = project(name);
    dir.write(
        "definitions/weekly.sqlx",
        &format!(
            "config {{ type: \"table\" }}\nSELECT id, ${{calendar.today()}} AS d\nFROM ${{ref(\"orders\")}}\n{filter}\n"
        ),
    );
    dir.write(
        "definitions/weekly_ok.sqlx",
        "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"weekly\")} WHERE id < 0\n",
    );
    dir.write(
        "definitions/cleanup.sqlx",
        "config { type: \"operations\" }\nFOO BAR ??? BAZ\n",
    );
    dir.write("schema.sql", "CREATE TABLE `acme.raw.orders` (id INT64);\n");
    dir.write(
        "graph.json",
        &format!(
            r#"{{
  "tables": [{{
    "type": "table",
    "target": {{"database": "acme", "schema": "core", "name": "weekly"}},
    "fileName": "definitions/weekly.sqlx",
    "query": "SELECT id, CURRENT_DATE() AS d FROM `acme.raw.orders` {filter}",
    "dependencyTargets": [{{"database": "acme", "schema": "raw", "name": "orders"}}]
  }}],
  "assertions": [{{
    "target": {{"database": "acme", "schema": "dataform_assertions", "name": "weekly_ok"}},
    "fileName": "definitions/weekly_ok.sqlx",
    "query": "SELECT * FROM `acme.core.weekly` WHERE id < 0",
    "dependencyTargets": [{{"database": "acme", "schema": "core", "name": "weekly"}}]
  }}],
  "operations": [{{
    "target": {{"database": "acme", "schema": "core", "name": "cleanup"}},
    "fileName": "definitions/cleanup.sqlx",
    "queries": ["FOO BAR ??? BAZ"],
    "dependencyTargets": [{deps}]
  }}],
  "declarations": [{{"target": {{"database": "acme", "schema": "raw", "name": "orders"}}, "fileName": "definitions/orders.sqlx"}}]
}}"#
        ),
    );
    dir
}

fn change_report_of(base: &Dir, head: &Dir) -> Value {
    checked(
        &[
            "change-report",
            &base.path(""),
            &head.path(""),
            "--base-compiled",
            &base.path("graph.json"),
            "--compiled",
            &head.path("graph.json"),
            "--schema",
            &head.path("schema.sql"),
        ],
        "change-report",
    )
}

#[test]
fn change_report_verifies_compiled_sql_and_lists_readers_apart() {
    let dep = r#"{"database": "acme", "schema": "core", "name": "weekly"}"#;
    let base = changing_project("report-base", "WHERE 1 = 1", dep);
    let head = changing_project("report-head", "", dep);
    let doc = change_report_of(&base, &head);
    let weekly = doc["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == "core.weekly")
        .expect("weekly changed");
    // the template in the raw file is never read: the graph's SQL is compared
    assert_ne!(
        weekly["verification"]["unknown_reason"]["code"], "masked_template",
        "{weekly}"
    );
    let consumers = &weekly["consumers"];
    assert_eq!(consumers["models"], serde_json::json!(["core.cleanup"]));
    assert_eq!(
        consumers["assertions"],
        serde_json::json!(["dataform_assertions.weekly_ok"])
    );
    // the operation has no parsable text, but the graph declares what it reads
    assert_eq!(consumers["complete"], true, "{consumers}");
    assert_eq!(consumers["incomplete_reasons"], serde_json::json!([]));
    assert_eq!(
        doc["resolution"]["head"]["assertions"]["from_compiled_graph"],
        1
    );
    assert_eq!(doc["resolution"]["head"]["assertions"]["from_sqlx"], 0);
}

#[test]
fn change_report_says_why_the_readers_may_be_incomplete() {
    let base = changing_project("gap-base", "WHERE 1 = 1", "");
    let head = changing_project("gap-head", "", "");
    let doc = change_report_of(&base, &head);
    let weekly = doc["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == "core.weekly")
        .expect("weekly changed");
    let consumers = &weekly["consumers"];
    assert_eq!(consumers["complete"], false, "{consumers}");
    assert_eq!(
        consumers["incomplete_reasons"],
        serde_json::json!([
            {"code": "parse_error", "affected": ["core.cleanup"]},
            {"code": "unknown_reads", "affected": ["core.cleanup"]}
        ])
    );
}

#[test]
fn a_masked_name_at_the_end_of_a_quoted_path_keeps_the_path_quoted() {
    let dir = project("masked-path");
    dir.write(
        "definitions/weekly.sqlx",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")}\nWHERE id IN (SELECT id FROM `acme.raw.${helpers.zone()}`)\n",
    );
    let doc = checked(&["lineage", "--project", &dir.path("")], "lineage");
    let text = doc.to_string();
    assert!(
        text.contains("`acme.raw.${helpers.zone()}`)"),
        "the closing backtick is kept: {text}"
    );
}
