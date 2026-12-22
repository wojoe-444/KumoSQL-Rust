//! `column-docs` never drops a description taken from an `includes/` property: a plain reference
//! is read, and anything else is listed under `unread`.
//!
//! Projects are written to throwaway folders with invented models; nothing touches the network.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-column-docs-includes-{}-{}",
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

const DOCS: &str = r#"const orders = { id: "Id of the order" };
const common = { id: "Common id" };
module.exports = {
  order_id: "Id of the order",
  nested: { deep: "Deep text" },
  orders,
  common,
  id: "id",
  describe: (name) => "Described " + name,
};
"#;

fn project() -> Dir {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    dir.write("includes/docs.js", DOCS);
    dir
}

fn report(dir: &Dir) -> Value {
    serde_json::to_value(kumosql_api::column_docs(&dir.0, None, None).unwrap()).unwrap()
}

/// The description reported for column `id` of `table`.
fn description(report: &Value, table: &str) -> Option<String> {
    report["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"].as_str().unwrap().ends_with(&format!(".{table}")))?["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column"] == "id")?["attributes"]["description"]
        .as_str()
        .map(str::to_string)
}

/// Every `unread` reason about a file.
fn unread<'a>(report: &'a Value, file: &str) -> Vec<&'a str> {
    report["unread"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["file"] == file)
        .map(|u| u["reason"].as_str().unwrap())
        .collect()
}

fn view(columns: &str) -> String {
    format!("config {{ type: \"view\", columns: {columns} }}\nSELECT 1 AS id\n")
}

#[test]
fn plain_include_references_are_read() {
    let dir = project();
    for (name, columns) in [
        ("direct", "{ id: docs.order_id }"),
        ("attribute", "{ id: { description: docs.order_id } }"),
    ] {
        dir.write(&format!("definitions/{name}.sqlx"), &view(columns));
    }
    dir.write(
        "definitions/deep.sqlx",
        &view("{ id: docs . nested . deep }"),
    );
    dir.write(
        "definitions/source.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"source\", columns: { id: docs.order_id } }\n",
    );
    dir.write(
        "definitions/actions.js",
        r#"declare({ schema: "raw", name: "js_source", columns: { id: docs.order_id } });
publish("js_config", { columns: { id: docs.order_id } }).query("SELECT 1 AS id");
publish("js_chain").columns({ id: { description: docs.order_id } }).query("SELECT 1 AS id");
"#,
    );
    let report = report(&dir);
    for table in [
        "direct",
        "attribute",
        "source",
        "js_source",
        "js_config",
        "js_chain",
    ] {
        assert_eq!(
            description(&report, table).as_deref(),
            Some("Id of the order"),
            "{table}: {report:#}"
        );
    }
    assert_eq!(description(&report, "deep").as_deref(), Some("Deep text"));
    assert_eq!(report["unread"].as_array().unwrap().len(), 0, "{report:#}");
}

#[test]
fn what_cannot_be_read_is_listed_and_never_guessed() {
    let dir = project();
    let cases = [
        ("whole", "docs.orders"),
        ("missing", "{ id: docs.nope }"),
        ("object_value", "{ id: docs.orders }"),
        ("computed", "{ id: docs[\"order_id\"] }"),
        ("call", "{ id: docs.describe(\"id\") }"),
        ("spread", "{ ...docs.common }"),
        ("spread_entry", "{ id: { ...docs.common } }"),
        ("shorthand", "{ id }"),
        ("template", "{ id: `${docs.order_id} (key)` }"),
        ("concat", "{ id: docs.order_id + \" (key)\" }"),
        ("computed_key", "{ [docs.id]: \"text\" }"),
        ("unknown_module", "{ id: other.order_id }"),
    ];
    for (name, columns) in cases {
        dir.write(&format!("definitions/{name}.sqlx"), &view(columns));
    }
    let report = report(&dir);
    for (name, _) in cases {
        assert_eq!(description(&report, name), None, "{name}: {report:#}");
        assert!(
            !unread(&report, &format!("definitions/{name}.sqlx")).is_empty(),
            "{name}: {report:#}"
        );
    }
    // a reference is named; other expressions are described without quoting them
    assert!(unread(&report, "definitions/missing.sqlx")[0].contains("docs.nope"));
    assert!(!unread(&report, "definitions/call.sqlx")[0].contains("describe"));
}

#[test]
fn a_name_the_file_binds_again_is_not_read_from_the_include() {
    let dir = project();
    dir.write(
        "definitions/local.sqlx",
        "config { type: \"view\", columns: { id: docs.order_id } }\njs { const docs = { order_id: \"Local text\" }; }\nSELECT 1 AS id\n",
    );
    dir.write(
        "definitions/destructured.sqlx",
        "config { type: \"view\", columns: { id: docs.order_id } }\njs { const { docs } = other; }\nSELECT 1 AS id\n",
    );
    dir.write(
        "definitions/parameter.js",
        r#"function make(docs) {
  declare({ schema: "raw", name: "parameter", columns: { id: docs.order_id } });
}
make({ order_id: "Local text" });
"#,
    );
    let report = report(&dir);
    for (table, file) in [
        ("local", "definitions/local.sqlx"),
        ("destructured", "definitions/destructured.sqlx"),
        ("parameter", "definitions/parameter.js"),
    ] {
        assert_eq!(description(&report, table), None, "{table}: {report:#}");
        assert!(!unread(&report, file).is_empty(), "{table}: {report:#}");
    }
}

#[test]
fn a_javascript_action_with_an_unreadable_block_is_listed() {
    for (name, columns) in [
        ("whole", "docs.orders"),
        ("spread", "{ ...docs.common }"),
        ("concat", "{ id: docs.order_id + \"!\" }"),
    ] {
        let dir = project();
        dir.write(
            "definitions/actions.js",
            &format!("declare({{ schema: \"raw\", name: \"source\", columns: {columns} }});\n"),
        );
        dir.write(
            "definitions/chain.js",
            &format!("publish(\"chained\").columns({columns}).query(\"SELECT 1 AS id\");\n"),
        );
        let report = report(&dir);
        for (table, file) in [
            ("source", "definitions/actions.js"),
            ("chained", "definitions/chain.js"),
        ] {
            assert_eq!(description(&report, table), None, "{name}: {report:#}");
            assert!(
                !unread(&report, file).is_empty(),
                "{name} {table}: {report:#}"
            );
        }
    }
}
