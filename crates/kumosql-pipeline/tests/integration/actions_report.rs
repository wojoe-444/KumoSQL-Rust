//! One record per Dataform action: refs resolved and not, assertions, declarations with their
//! files, and what could not be read. A synthetic project on disk, offline.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use kumosql_pipeline::actions::{action_records, load_actions, ActionRecord, ActionRef};
use kumosql_pipeline::load_from_files;
use tempfile::TempDir;

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const FILES: &[(&str, &str)] = &[
    (
        "workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: core\ndefaultAssertionDataset: checks\n",
    ),
    (
        "definitions/sources/raw_orders.sqlx",
        r#"config { type: "declaration", database: "raw_db", schema: "shop", name: "orders", uniqueKey: ["id"] }"#,
    ),
    (
        "definitions/sources.js",
        r#"declare({ database: "raw_db", schema: "shop", name: "customers" });"#,
    ),
    (
        "definitions/staging/stg_orders.sqlx",
        "config { type: \"view\", schema: \"staging\", tags: [\"hourly\", \"daily\"] }\nSELECT id AS order_id, amount, status FROM ${ref(\"orders\")}\n",
    ),
    (
        "definitions/marts/orders_mart.sqlx",
        r#"config {
  type: "table",
  schema: "marts",
  tags: ["daily"],
  dependencies: ["stg_orders"],
  assertions: {
    uniqueKey: ["order_id"],
    nonNull: ["order_id", "amount"],
    rowConditions: ["amount >= 0", "status IN ('paid', 'open')"]
  }
}
SELECT o.order_id, o.amount, o.status, c.name
FROM ${ref("stg_orders")} AS o
LEFT JOIN ${ref("customers")} AS c ON TRUE
LEFT JOIN ${ref("missing_table")} AS m ON TRUE
LEFT JOIN ${ref("other_ds", "ghost")} AS g ON TRUE
"#,
    ),
    (
        "definitions/marts/orders_inc.sqlx",
        "config { type: \"incremental\", schema: \"marts\", uniqueKey: [\"order_id\"] }\nSELECT * FROM ${ref(\"stg_orders\")}\n",
    ),
    (
        "definitions/ops/cleanup.sqlx",
        "config { type: \"operations\", disabled: true }\nDELETE FROM ${ref(\"orders_mart\")} WHERE FALSE\n",
    ),
    (
        "definitions/marts/computed.sqlx",
        "config { type: \"table\", schema: \"marts\", assertions: dataform.projectConfig.vars.checks }\nSELECT 1 AS x\n",
    ),
    (
        "definitions/broken.sqlx",
        "config { type: \"table\"\nSELECT 1\n",
    ),
];

fn project() -> TempDir {
    let dir = TempDir::new().unwrap();
    for (relative, text) in FILES {
        write(dir.path(), relative, text);
    }
    dir
}

fn find<'r>(actions: &'r [ActionRecord], name: &str) -> &'r ActionRecord {
    actions
        .iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("no action {name}"))
}

fn target(database: &str, schema: &str, name: &str) -> ActionRef {
    ActionRef {
        database: database.into(),
        schema: schema.into(),
        name: name.into(),
    }
}

#[test]
fn records_refs_assertions_and_declarations() {
    let dir = project();
    let report = load_actions(dir.path()).unwrap();
    let actions = &report.actions;

    let mart = find(actions, "orders_mart");
    assert_eq!(mart.kind, "table");
    assert_eq!(
        (mart.database.as_str(), mart.schema.as_str()),
        ("acme", "marts")
    );
    assert_eq!(
        mart.file.as_deref(),
        Some("definitions/marts/orders_mart.sqlx")
    );
    assert_eq!(mart.tags, ["daily"]);
    assert_eq!(
        mart.refs,
        [
            target("acme", "staging", "stg_orders"),
            target("raw_db", "shop", "customers"),
        ]
    );
    assert_eq!(mart.unresolved_refs, ["missing_table", "other_ds.ghost"]);
    assert_eq!(mart.assertions.unique_key, [vec!["order_id".to_string()]]);
    assert_eq!(mart.assertions.non_null, ["amount", "order_id"]);
    assert_eq!(
        mart.assertions.row_conditions,
        ["amount >= 0", "status IN ('paid', 'open')"]
    );

    let staging = find(actions, "stg_orders");
    assert_eq!(staging.kind, "view");
    assert_eq!(staging.tags, ["daily", "hourly"]);
    assert_eq!(staging.refs, [target("raw_db", "shop", "orders")]);
    assert!(staging.unresolved_refs.is_empty());

    // the merge key of an incremental table is not an assertion
    let incremental = find(actions, "orders_inc");
    assert_eq!(incremental.kind, "incremental");
    assert!(incremental.assertions.unique_key.is_empty());

    let cleanup = find(actions, "cleanup");
    assert_eq!(cleanup.kind, "operations");
    assert!(cleanup.disabled);

    let orders = find(actions, "orders");
    assert_eq!(orders.kind, "declaration");
    assert_eq!(
        orders.file.as_deref(),
        Some("definitions/sources/raw_orders.sqlx")
    );
    assert_eq!(orders.assertions.unique_key, [vec!["id".to_string()]]);
    let customers = find(actions, "customers");
    assert_eq!(customers.kind, "declaration");
    assert_eq!(customers.file.as_deref(), Some("definitions/sources.js"));

    // ordered by schema, then name
    let order: Vec<(&str, &str)> = actions
        .iter()
        .map(|a| (a.schema.as_str(), a.name.as_str()))
        .collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
}

#[test]
fn unreadable_files_and_computed_assertions_are_unknown() {
    let dir = project();
    let report = load_actions(dir.path()).unwrap();
    assert!(
        report
            .unknown
            .iter()
            .any(|u| u.file == "definitions/broken.sqlx"),
        "{:?}",
        report.unknown
    );
    let computed = report
        .unknown
        .iter()
        .find(|u| u.file == "definitions/marts/computed.sqlx" && u.code == "computed_assertions")
        .expect("computed assertions are listed");
    assert!(computed.reason.contains("assertions"));
    // nothing of the file's text is echoed
    for u in &report.unknown {
        assert!(!u.reason.contains("SELECT"), "{u:?}");
    }
}

#[test]
fn json_shape_and_determinism() {
    let dir = project();
    let first = load_actions(dir.path()).unwrap();
    let second = load_actions(dir.path()).unwrap();
    assert_eq!(first, second);
    let json = serde_json::to_value(&first).unwrap();
    let keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["actions", "resolution", "unknown"]);
    let mart = json["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "orders_mart")
        .unwrap();
    assert_eq!(mart["type"], "table");
    assert_eq!(mart["assertions"]["unique_key"][0][0], "order_id");
    assert_eq!(mart["refs"][0]["schema"], "staging");
    let back: kumosql_pipeline::ActionsReport = serde_json::from_value(json).unwrap();
    assert_eq!(back, first);

    // the same project loaded from memory
    let files: BTreeMap<String, String> = FILES
        .iter()
        .rev()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();
    let pipeline = load_from_files(&files, None).unwrap();
    assert_eq!(action_records(&pipeline), first);
}

#[test]
fn text_beyond_ascii_is_read_without_a_panic() {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "definitions/src.sqlx",
        r#"config { type: "declaration", name: "src" }"#,
    );
    let path = dir.path().join("definitions/latin.sqlx");
    fs::write(
        &path,
        b"config { type: \"table\" }\nSELECT \xff\xfe caf\xe9 FROM ${ref(\"src\")}\n",
    )
    .unwrap();
    write(
        dir.path(),
        "definitions/labels.sqlx",
        "config { type: \"view\" }\nSELECT 'caf\u{e9} \u{65e5}\u{672c}' AS label, x FROM ${ref(\"src\")} -- \u{fc}\n",
    );
    let report = load_actions(dir.path()).unwrap();
    for name in ["latin", "labels"] {
        let action = report.actions.iter().find(|a| a.name == name);
        assert_eq!(action.map(|a| a.refs.len()), Some(1), "{name}: {report:?}");
    }
}
