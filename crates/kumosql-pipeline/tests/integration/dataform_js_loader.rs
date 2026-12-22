//! The Dataform JavaScript loader on a synthetic project (`tests/fixtures/dataform_js_helpers`):
//! external-source `declare()` calls with benign extra properties (`primaryKey`), and `includes/`
//! helpers with escaped quotes, a regular expression, `Number(...)` and `throw` guards. Offline.

use std::collections::BTreeMap;
use std::path::PathBuf;

use kumosql_pipeline::actions::{action_records, load_actions};
use kumosql_pipeline::loader::{load_from_files_with, load_sqlx_project};
use kumosql_pipeline::LoadOptions;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dataform_js_helpers")
}

#[test]
fn benign_declare_properties_are_ignored_and_helpers_are_evaluated() {
    let report = load_actions(&fixture()).unwrap();
    let names: Vec<(&str, &str)> = report
        .actions
        .iter()
        .map(|a| (a.name.as_str(), a.kind.as_str()))
        .collect();
    for expected in [
        ("orders", "declaration"),
        ("customers", "declaration"),
        ("orders_labeled", "table"),
        ("orders_quoted", "view"),
        ("orders_unquoted", "view"),
    ] {
        assert!(names.contains(&expected), "{expected:?} in {names:?}");
    }
    // `primaryKey` (and a team's own `owner`) on a declare() is not a config problem
    assert!(
        report.unknown.iter().all(|u| u.code != "invalid_config"),
        "{:?}",
        report.unknown
    );
    // the only helper left unevaluated is the reached throw, with a precise typed reason
    let gaps: Vec<&str> = report
        .unknown
        .iter()
        .filter(|u| u.code == "include_helper_unevaluated")
        .map(|u| u.reason.as_str())
        .collect();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(
        gaps.iter()
            .any(|r| r.contains("quoted was not evaluated (throws:")),
        "{gaps:?}"
    );
    assert!(
        report
            .unknown
            .iter()
            .filter(|u| u.code == "include_helper_unevaluated")
            .all(|u| u.file == "definitions/marts/orders_unquoted.sqlx"),
        "{:?}",
        report.unknown
    );
}

#[test]
fn helper_values_with_quotes_numbers_and_guards_reach_the_sql() {
    let pipeline = load_sqlx_project(&fixture(), None).unwrap();
    let labeled = &pipeline.models["acme.analytics.orders_labeled"];
    assert!(labeled.masked_expressions.is_empty(), "{labeled:?}");
    assert!(
        labeled.sql.contains(r#"'North "America"' AS label"#),
        "{}",
        labeled.sql
    );
    assert!(labeled.sql.contains("7 AS days"), "{}", labeled.sql);
    assert!(labeled.sql.contains("LIMIT 10"), "{}", labeled.sql);
    let quoted = &pipeline.models["acme.analytics.orders_quoted"];
    assert!(quoted.masked_expressions.is_empty(), "{quoted:?}");
    assert!(
        quoted.sql.contains(r#""order_id" AS quoted_id"#),
        "{}",
        quoted.sql
    );
    assert!(
        quoted.sql.contains("'region's' AS apostrophe"),
        "{}",
        quoted.sql
    );
    // a reached throw stays masked: never a silently wrong value
    let unquoted = &pipeline.models["acme.analytics.orders_unquoted"];
    assert_eq!(
        unquoted.masked_expressions,
        vec![r#"${text.quoted("")}"#.to_string()]
    );
    assert!(unquoted.sql.contains("x AS escaped"), "{}", unquoted.sql);
}

fn project(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files: BTreeMap<String, String> = [(
        "workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: core\n",
    )]
    .into_iter()
    .map(|(p, t)| (p.to_string(), t.to_string()))
    .collect();
    for (path, text) in extra {
        files.insert((*path).to_string(), (*text).to_string());
    }
    files
}

fn invalid_config(files: &BTreeMap<String, String>) -> Vec<String> {
    let pipeline = load_from_files_with(files, &LoadOptions::default()).unwrap();
    action_records(&pipeline)
        .unknown
        .into_iter()
        .filter(|u| u.code == "invalid_config")
        .map(|u| u.reason)
        .collect()
}

#[test]
fn truly_invalid_declarations_still_error() {
    // a key of another action type still changes what the declaration means
    let other_type = project(&[(
        "definitions/sources.js",
        r#"declare({ schema: "raw", name: "orders", uniqueKey: ["order_id"], primaryKey: ["order_id"] });"#,
    )]);
    let problems = invalid_config(&other_type);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("'uniqueKey' is not accepted for type 'declaration'"),
        "{problems:?}"
    );
    assert!(!problems[0].contains("primaryKey"), "{problems:?}");
    // so does a non-empty assertions block
    let assertions = project(&[(
        "definitions/sources.js",
        r#"declare({ schema: "raw", name: "orders", assertions: { nonNull: ["order_id"] } });"#,
    )]);
    assert_eq!(invalid_config(&assertions).len(), 1);
    // a SQLX declaration is still checked strictly, as Dataform checks a config block
    let sqlx = project(&[(
        "definitions/orders.sqlx",
        r#"config { type: "declaration", schema: "raw", name: "orders", primaryKey: ["order_id"] }"#,
    )]);
    let problems = invalid_config(&sqlx);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("'primaryKey' is not accepted for type 'declaration'")),
        "{problems:?}"
    );
    // and the benign key alone is fine
    let benign = project(&[(
        "definitions/sources.js",
        r#"declare({ schema: "raw", name: "orders", primaryKey: ["order_id"] });"#,
    )]);
    assert!(invalid_config(&benign).is_empty());
}

#[test]
fn a_ref_passed_to_a_helper_is_resolved_and_read() {
    let files = project(&[
        (
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id\n",
        ),
        (
            "definitions/users.sqlx",
            "config { type: \"table\" }\nSELECT 2 AS id\n",
        ),
        (
            "definitions/report.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${helpers.source(ref)}\n\
             UNION ALL ${helpers.both({ ref })}\n",
        ),
        (
            "includes/helpers.js",
            "function source(ref) { return ref(\"orders\"); }\n\
             function both({ ref }) { return `SELECT id FROM ${ref(\"core\", \"users\")}`; }\n\
             module.exports = { source, both };\n",
        ),
    ]);
    let pipeline = load_from_files_with(&files, &LoadOptions::default()).unwrap();
    let report = &pipeline.models["acme.core.report"];
    assert!(report.masked_expressions.is_empty(), "{report:?}");
    assert!(
        report.sql.contains("FROM `acme.core.orders`"),
        "{}",
        report.sql
    );
    assert!(
        report.sql.contains("FROM `acme.core.users`"),
        "{}",
        report.sql
    );
    let mut reads: Vec<String> = report.dependencies.iter().map(|t| t.key()).collect();
    reads.sort();
    assert_eq!(reads, ["acme.core.orders", "acme.core.users"]);
}

#[test]
fn a_ref_a_helper_cannot_resolve_stays_masked_and_is_reported() {
    let files = project(&[
        (
            "definitions/report.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${helpers.source(ref)}\n",
        ),
        (
            "definitions/own.sqlx",
            "config { type: \"table\" }\njs { const ref = (x) => x; }\n\
             SELECT id FROM ${helpers.source(ref)}\n",
        ),
        (
            "includes/helpers.js",
            "function source(ref) { return ref({ name: \"orders\", tag: \"x\" }); }\n\
             module.exports = { source };\n",
        ),
    ]);
    let pipeline = load_from_files_with(&files, &LoadOptions::default()).unwrap();
    for name in ["acme.core.report", "acme.core.own"] {
        let model = &pipeline.models[name];
        assert_eq!(
            model.masked_expressions,
            ["${helpers.source(ref)}"],
            "{name}"
        );
        assert!(model.dependencies.is_empty(), "{name}: {model:?}");
    }
}

#[test]
fn the_builder_methods_set_the_config() {
    let files = project(&[(
        "definitions/daily.js",
        r#"publish("daily", { type: "incremental" })
  .query("SELECT id, day FROM raw.orders")
  .uniqueKey(["id"])
  .assertions({ nonNull: ["day"] })
  .bigquery({ partitionBy: "day", clusterBy: ["id"] });"#,
    )]);
    let pipeline = load_from_files_with(&files, &LoadOptions::default()).unwrap();
    let daily = &pipeline.models["acme.core.daily"];
    assert_eq!(daily.unique_keys, [["id"]], "{daily:?}");
    assert_eq!(daily.non_null, ["day"]);
    assert_eq!(daily.partition_by.as_deref(), Some("day"));
    assert_eq!(daily.cluster_by, ["id"]);
}
