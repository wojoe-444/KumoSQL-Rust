//! A synthetic Dataform project on disk, loaded end to end.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use kumosql_pipeline::*;
use tempfile::TempDir;

fn write(root: &Path, relative: &str, text: &[u8]) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn project() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "workflow_settings.yaml",
        b"defaultProject: acme\ndefaultDataset: core\ndefaultAssertionDataset: checks\ndefaultLocation: EU\nvars:\n  env: prod\n",
    );
    write(
        root,
        "definitions/sources/raw.sqlx",
        br#"config { type: "declaration", database: "raw_db", schema: "shop", name: "orders",
  columns: { id: "Order id", created_at: { description: "When", timezone: "UTC" } } }"#,
    );
    write(
        root,
        "definitions/sources/customers.sqlx",
        br#"config { type: "declaration", database: "raw_db", schema: "shop", name: "customers" }"#,
    );
    // a byte-order mark must not hide the config block
    write(
        root,
        "definitions/staging/stg_orders.sqlx",
        "\u{feff}config { type: \"view\", schema: \"staging\", tags: [\"daily\"] }\nSELECT id AS order_id, customer_id, amount, status, created_at FROM ${ref(\"orders\")}\n".as_bytes(),
    );
    // Windows-1252: an e-acute in a comment (0xE9) is not UTF-8
    let mut cp1252 = b"config { type: \"table\" }\n-- caf".to_vec();
    cp1252.push(0xE9);
    cp1252.extend_from_slice(
        b"\nSELECT id AS customer_id, name, region FROM ${ref(\"shop\", \"customers\")}\n",
    );
    write(root, "definitions/staging/stg_customers.sqlx", &cp1252);
    write(
        root,
        "definitions/marts/orders_enriched.sqlx",
        br#"config { type: "incremental", uniqueKey: ["order_id"], bigquery: { partitionBy: "DATE(created_at)" } }
pre_operations { DECLARE cutoff DEFAULT (SELECT MAX(created_at) FROM ${self()}) }
WITH paid AS (
  SELECT * FROM ${ref("stg_orders")} WHERE status = 'paid'
)
SELECT p.order_id, p.amount, c.region, p.created_at
FROM paid AS p
JOIN ${ref("stg_customers")} AS c ON c.customer_id = p.customer_id
${when(incremental(), `WHERE p.created_at > (SELECT MAX(created_at) FROM ${self()})`)}
"#,
    );
    write(
        root,
        "definitions/marts/region_totals.sqlx",
        br#"config { type: "table" }
SELECT region, SUM(amount) AS total FROM ${ref("orders_enriched")} GROUP BY region
"#,
    );
    write(
        root,
        "definitions/assertions/positive_amount.sqlx",
        br#"config { type: "assertion" }
SELECT * FROM ${ref("orders_enriched")} WHERE amount < 0
"#,
    );
    write(
        root,
        "includes/constants.js",
        b"const REGION = \"eu\";\nmodule.exports = { REGION };\n",
    );
    write(
        root,
        "definitions/js_actions.js",
        br#"declare({ database: "raw_db", schema: "ref", name: "fx_rates" });
publish("fx_summary", { type: "view", schema: "reporting" })
  .query(ctx => `SELECT currency, AVG(rate) AS avg_rate FROM ${ctx.ref("fx_rates")} GROUP BY currency`);
"#,
    );
    // node_modules and nested copies of the project are not part of it
    write(
        root,
        "node_modules/pkg/definitions/x.sqlx",
        b"SELECT 1 AS x",
    );
    write(
        root,
        "definitions/backup/workflow_settings.yaml",
        b"defaultProject: other\n",
    );
    write(
        root,
        "definitions/backup/copy.sqlx",
        b"config { type: \"table\" }\nSELECT 1 AS x\n",
    );
    dir
}

fn schema() -> SourceSchema {
    let mut s = SourceSchema::new();
    s.insert(
        "raw_db.shop.orders".into(),
        [
            "id",
            "customer_id",
            "amount",
            "status",
            "created_at",
            "unused_col",
        ]
        .iter()
        .map(|c| (c.to_string(), String::new()))
        .collect(),
    );
    s.insert(
        "raw_db.shop.customers".into(),
        ["id", "name", "region"]
            .iter()
            .map(|c| (c.to_string(), String::new()))
            .collect(),
    );
    s.insert(
        "raw_db.ref.fx_rates".into(),
        ["currency", "rate"]
            .iter()
            .map(|c| (c.to_string(), String::new()))
            .collect(),
    );
    s
}

#[test]
fn loads_targets_defaults_and_kinds() {
    let dir = project();
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    assert_eq!(p.default_project, "acme");
    assert_eq!(p.default_dataset, "core");
    assert_eq!(p.default_location, "EU");
    assert_eq!(p.vars["env"], "prod");
    let keys: BTreeSet<&str> = p.models.keys().map(String::as_str).collect();
    for key in [
        "acme.staging.stg_orders",
        "acme.core.stg_customers",
        "acme.core.orders_enriched",
        "acme.core.region_totals",
        "acme.checks.positive_amount",
        "acme.reporting.fx_summary",
    ] {
        assert!(keys.contains(key), "missing {key} in {keys:?}");
    }
    assert!(
        !keys.iter().any(|k| k.contains("copy")),
        "nested project was read: {keys:?}"
    );
    assert_eq!(
        p.models["acme.checks.positive_amount"].kind,
        ModelKind::Assertion
    );
    assert_eq!(
        p.models["acme.core.orders_enriched"].kind,
        ModelKind::Incremental
    );
    assert_eq!(p.models["acme.staging.stg_orders"].tags, ["daily"]);
    assert!(p.sources.contains_key("raw_db.shop.orders"));
    assert!(p.sources.contains_key("raw_db.ref.fx_rates"));
    assert_eq!(
        p.column_docs["raw_db.shop.orders"]["created_at"]["timezone"],
        "UTC"
    );
    let enriched = &p.models["acme.core.orders_enriched"];
    assert_eq!(enriched.unique_keys, vec![vec!["order_id".to_string()]]);
    assert!(enriched.config_reads.contains(&"created_at".to_string()));
    assert_eq!(enriched.pre_operations.len(), 1);
    assert!(enriched.pre_operations[0].contains("`acme.core.orders_enriched`"));
    assert!(enriched
        .incremental_query
        .as_deref()
        .unwrap()
        .contains("p.created_at >"));
    assert!(
        !enriched.sql.contains("${"),
        "the full-refresh query has no template: {}",
        enriched.sql
    );
    // the Windows-1252 file was read, not dropped
    assert!(p.models["acme.core.stg_customers"]
        .raw_text
        .contains("café"));
}

fn operation_project(model: &str) -> Pipeline {
    let files = [
        (
            "workflow_settings.yaml".into(),
            "defaultProject: p\ndefaultDataset: d\ndefaultLocation: US\n".into(),
        ),
        (
            "definitions/archive.sqlx".into(),
            "config {type:'table'}\nSELECT 1 AS id".into(),
        ),
        (
            "definitions/changes.sqlx".into(),
            "config {type:'table'}\nSELECT 2 AS id".into(),
        ),
        ("definitions/report.sqlx".into(), model.into()),
    ]
    .into();
    load_from_files(&files, None).unwrap()
}

/// A dependency only orders execution. ref() and resolve() read output, so they need it.
#[test]
fn operations_without_output_allow_ordering_but_not_reads() {
    let load = |delta: &str, model: &str| {
        let files = [
            (
                "workflow_settings.yaml".into(),
                "defaultProject: p\ndefaultDataset: d\ndefaultLocation: US\n".into(),
            ),
            ("definitions/delta.sqlx".into(), delta.into()),
            ("definitions/m.sqlx".into(), model.into()),
        ]
        .into();
        load_from_files(&files, None).unwrap()
    };
    let no_output = "config {type:'operations'}\nSELECT 1 AS id";
    let with_output =
        "config {type:'operations', hasOutput: true}\nCREATE TABLE ${self()} AS SELECT 1 AS id";
    let cases = [
        (
            r#"config {type:"view", dependencies:["delta"]}
SELECT 1 AS id"#,
            true,
            None,
        ),
        (
            r#"config {type:"view"}
SELECT * FROM ${resolve("delta")}"#,
            false,
            Some("resolve()"),
        ),
        (
            r#"config {type:"view"}
SELECT * FROM ${ref("delta")}"#,
            true,
            Some("ref()"),
        ),
        (
            r#"config {type:"incremental"}
pre_operations {
  ${when(incremental(), `DELETE FROM ${self()} WHERE id IN (SELECT id FROM ${resolve("delta")})`, "")}
}
SELECT 1 AS id"#,
            false,
            Some("resolve()"),
        ),
    ];
    for (model, edge, error) in cases {
        let p = load(no_output, model);
        let deps: Vec<String> = p.models["p.d.m"]
            .dependencies
            .iter()
            .map(Target::key)
            .collect();
        assert_eq!(deps.contains(&"p.d.delta".to_string()), edge, "{model}");
        let codes: Vec<(&str, &str)> = p
            .diagnostics
            .iter()
            .map(|d| (d.code.as_str(), d.message.as_str()))
            .collect();
        match error {
            None => assert!(p.diagnostics.is_empty(), "{model}: {codes:?}"),
            Some(function) => {
                assert_eq!(codes.len(), 1, "{model}: {codes:?}");
                assert_eq!(codes[0].0, "ref_to_operation_without_output");
                assert!(codes[0].1.starts_with(function), "{codes:?}");
                assert_eq!(p.diagnostics[0].model, "p.d.m");
            }
        }
        // The control: an operation with output may be read and ordered alike.
        let p = load(with_output, model);
        assert!(p.diagnostics.is_empty(), "{model}: {:?}", p.diagnostics);
        let deps = &p.models["p.d.m"].dependencies;
        assert_eq!(deps.iter().any(|t| t.key() == "p.d.delta"), edge);
    }
}

#[test]
fn incremental_pre_operations_keep_both_branches_without_a_query_condition() {
    let p = operation_project(
        r#"config {type: "incremental", dependencies: ["archive"]}
pre_operations {
  ${when(incremental(), `SELECT id FROM ${ref("changes")} WHERE id > 0`, `SELECT id FROM ${ref("archive")}`)}
}
SELECT 1 AS id"#,
    );
    let model = &p.models["p.d.report"];
    assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
    assert_eq!(model.incremental_query, None);
    assert!(model.incremental_conditions.is_empty());
    assert_eq!(
        model.pre_operations[0].trim(),
        "SELECT id FROM `p.d.archive`"
    );
    assert_eq!(
        model.incremental_pre_operations.as_ref().unwrap()[0].trim(),
        "SELECT id FROM `p.d.changes` WHERE id > 0"
    );
    assert_eq!(model.incremental_post_operations, None);
    // A filter in a side statement does not filter the model's output.
    assert!(p.model_filters("p.d.report").unwrap().rows.is_empty());
    assert_eq!(
        model
            .dependencies
            .iter()
            .map(Target::key)
            .collect::<Vec<_>>(),
        ["p.d.archive", "p.d.changes"]
    );
    assert_eq!(
        p.upstream()["p.d.report"],
        BTreeSet::from(["p.d.archive".into(), "p.d.changes".into()])
    );
}

#[test]
fn incremental_post_operations_include_incremental_only_reads() {
    let p = operation_project(
        r#"config {type: "incremental"}
SELECT 1 AS id
post_operations {
  ${when(incremental(), `SELECT id FROM ${ref("changes")} JOIN ${resolve("archive")} USING (id)`)}
}"#,
    );
    let model = &p.models["p.d.report"];
    assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
    assert!(model.post_operations.is_empty());
    assert_eq!(model.incremental_pre_operations, None);
    assert_eq!(model.incremental_query, None);
    assert_eq!(
        model.incremental_post_operations.as_ref().unwrap()[0].trim(),
        "SELECT id FROM `p.d.changes` JOIN `p.d.archive` USING (id)"
    );
    assert_eq!(model.dependencies, [p.models["p.d.changes"].target.clone()]);
    assert!(p.table_reads()["p.d.report"].contains("p.d.archive"));
}

#[test]
fn incremental_operations_deduplicate_refs_and_report_missing_targets_once() {
    let p = operation_project(
        r#"config {type: "incremental"}
pre_operations {
  ${when(incremental(), `SELECT id FROM ${ref("absent")}`, `SELECT id FROM ${ref("changes")}`)}
}
SELECT id FROM ${ref("changes")}
post_operations {
  ${when(incremental(), `SELECT id FROM ${ref("absent")}`)}
}"#,
    );
    let model = &p.models["p.d.report"];
    assert_eq!(
        model
            .dependencies
            .iter()
            .map(Target::key)
            .collect::<Vec<_>>(),
        ["p.d.changes", "p.d.absent"]
    );
    let missing: Vec<_> = p
        .diagnostics
        .iter()
        .filter(|d| d.code == "missing_ref")
        .collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].model, "p.d.report");
    assert!(missing[0].message.contains("absent"));
}

#[test]
fn incremental_operations_distinguish_skipped_from_unchanged_blocks() {
    let p = operation_project(
        r#"config {type: "incremental"}
pre_operations { ${when(!incremental(), `SELECT id FROM ${ref("archive")}`)} }
SELECT 1 AS id
post_operations { SELECT id FROM ${ref("changes")} }"#,
    );
    let model = &p.models["p.d.report"];
    assert_eq!(model.pre_operations.len(), 1);
    assert_eq!(model.incremental_pre_operations, Some(vec![]));
    assert_eq!(model.post_operations.len(), 1);
    assert_eq!(model.incremental_post_operations, None);
    assert_eq!(model.scripts().count(), 2);
}

#[test]
fn incremental_operations_ignore_unreachable_branches_on_regular_tables() {
    let p = operation_project(
        r#"config {type: "table"}
pre_operations { ${when(incremental(), `SELECT id FROM ${ref("absent")}`)} }
SELECT 1 AS id"#,
    );
    let model = &p.models["p.d.report"];
    assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
    assert!(model.dependencies.is_empty());
    assert_eq!(model.incremental_pre_operations, None);
    assert_eq!(model.scripts().count(), 0);
}

#[test]
fn graph_order_and_lineage() {
    let dir = project();
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    let up = p.upstream();
    assert_eq!(
        up["acme.core.orders_enriched"],
        BTreeSet::from([
            "acme.staging.stg_orders".to_string(),
            "acme.core.stg_customers".to_string()
        ])
    );
    let order = p.topological_order();
    let pos = |k: &str| order.iter().position(|o| o == k).unwrap();
    assert!(pos("acme.staging.stg_orders") < pos("acme.core.orders_enriched"));
    assert!(pos("acme.core.orders_enriched") < pos("acme.core.region_totals"));
    assert!(p.cyclic_models().is_empty());

    let region = ColumnRef::new("acme.core.orders_enriched", "region");
    let trace = p.trace_column(&region);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert!(trace
        .sources
        .contains(&ColumnRef::new("raw_db.shop.customers", "region")));
    let total = ColumnRef::new("acme.core.region_totals", "total");
    let record = &p.explain_lineage()[&total];
    assert_eq!(record.transform, Transform::Aggregated);
    let upstream = p.upstream_columns(&total);
    assert!(upstream.contains(&ColumnRef::new("raw_db.shop.orders", "amount")));
    let downstream = p.downstream_columns(&ColumnRef::new("raw_db.shop.orders", "amount"));
    assert!(downstream.contains(&total));
    let fx = ColumnRef::new("acme.reporting.fx_summary", "avg_rate");
    assert_eq!(
        p.explain_lineage()[&fx].sources,
        BTreeSet::from([ColumnRef::new("raw_db.ref.fx_rates", "rate")])
    );
}

#[test]
fn filters_and_incremental_only() {
    let dir = project();
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    let record = &p.explain_lineage()[&ColumnRef::new("acme.core.orders_enriched", "amount")];
    let filters = record.filters.as_ref().expect("filters known");
    let status = filters
        .iter()
        .find(|f| f.condition.contains("status"))
        .expect("the CTE filter");
    assert_eq!(status.scope, "paid");
    assert_eq!(status.effect, FilterEffect::LimitsRows);
    assert!(!status.incremental_only);
    let join = filters.iter().find(|f| f.kind == FilterKind::Join).unwrap();
    assert_eq!(join.effect, FilterEffect::LimitsRows);
    assert_eq!(join.touches, FilterTouch::JoinedColumn);
    let incremental = filters
        .iter()
        .find(|f| f.incremental_only)
        .expect("the incremental-only filter");
    assert!(incremental.condition.contains("created_at"));
}

#[test]
fn dead_columns_skip_assertions_and_respect_config() {
    let dir = project();
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    let dead = p.dead_columns();
    assert!(!dead.contains_key("acme.checks.positive_amount"));
    // created_at is read by the partitioning config; order_id by uniqueKey of the reader... order_id is dead in region_totals' view
    let enriched = dead
        .get("acme.core.orders_enriched")
        .cloned()
        .unwrap_or_default();
    assert!(
        !enriched.contains(&"created_at".to_string()),
        "{enriched:?}"
    );
    assert!(!enriched.contains(&"region".to_string()));
    let stg = dead
        .get("acme.staging.stg_orders")
        .cloned()
        .unwrap_or_default();
    assert!(
        !stg.contains(&"status".to_string()),
        "a filter column is used: {stg:?}"
    );
}

#[test]
fn completeness_and_report() {
    let dir = project();
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    let report = p.report(&ReportOptions::default());
    assert_eq!(report["models"], 6);
    assert!(report["graph"]["edges"].as_array().unwrap().len() >= 6);
    assert!(report["coverage"]["statements_total"].as_u64().unwrap() >= 6);
    let completeness = p.completeness();
    let blocking: Vec<_> = completeness.blocking().collect();
    assert!(
        blocking.is_empty(),
        "unexpected blocking gaps: {blocking:?}"
    );
    assert!(completeness.complete);
}

#[test]
fn missing_refs_and_dynamic_configs_are_diagnostics() {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "workflow_settings.yaml",
        b"defaultProject: p\ndefaultDataset: d\n",
    );
    write(
        dir.path(),
        "definitions/a.sqlx",
        b"config { type: \"table\" }\nSELECT x FROM ${ref(\"Nope\")}\n",
    );
    write(
        dir.path(),
        "definitions/b.sqlx",
        b"config { type: \"table\", schema: someVar }\nSELECT 1 AS x\n",
    );
    write(
        dir.path(),
        "definitions/c.sqlx",
        b"config { type: \"table\", bogusKey: 1 }\nSELECT 1 AS x\n",
    );
    let p = load_sqlx_project(dir.path(), None).unwrap();
    let codes: BTreeSet<String> = p.all_diagnostics().iter().map(|d| d.code.clone()).collect();
    assert!(codes.contains("missing_ref"), "{codes:?}");
    assert!(codes.contains("dynamic_config"), "{codes:?}");
    assert!(codes.contains("invalid_config"), "{codes:?}");
}

#[test]
fn settings_unreadable_is_a_gap() {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "workflow_settings.yaml",
        b"defaultProject: [unclosed\n",
    );
    write(dir.path(), "definitions/a.sqlx", b"SELECT 1 AS x\n");
    let p = load_sqlx_project(dir.path(), None).unwrap();
    assert!(p
        .diagnostics
        .iter()
        .any(|d| d.code == "settings_unreadable"));
    assert!(!p.completeness().complete);
}

#[test]
fn missing_root_is_an_error() {
    let dir = TempDir::new().unwrap();
    assert!(load_sqlx_project(&dir.path().join("nope"), None).is_err());
}

#[cfg(windows)]
#[test]
fn junctions_are_not_followed() {
    let dir = project();
    let outside = TempDir::new().unwrap();
    write(
        outside.path(),
        "evil.sqlx",
        b"config { type: \"table\" }\nSELECT 1 AS leaked\n",
    );
    let link = dir.path().join("definitions").join("linked");
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(outside.path())
        .output();
    if !made.map(|o| o.status.success()).unwrap_or(false) {
        eprintln!("junctions cannot be created here; skipped");
        return;
    }
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    assert!(
        !p.models.keys().any(|k| k.ends_with("evil")),
        "a junction was followed"
    );
    assert!(
        p.diagnostics.iter().any(|d| d.code == "linked_path"),
        "{:?}",
        p.diagnostics
    );
    assert!(!p.completeness().complete);
}

#[cfg(windows)]
#[test]
fn long_paths_load() {
    let dir = project();
    let mut relative = String::from("definitions");
    while relative.len() < 280 {
        relative.push_str("/a_rather_long_folder_name_for_testing");
    }
    relative.push_str("/deep_model.sqlx");
    let full = format!(
        r"\\?\{}\{}",
        dir.path().display(),
        relative.replace('/', "\\")
    );
    let full = std::path::PathBuf::from(full);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(
        &full,
        b"config { type: \"table\" }\nSELECT order_id FROM ${ref(\"stg_orders\")}\n",
    )
    .unwrap();
    assert!(dir.path().join(&relative).to_string_lossy().len() > 260);
    let p = load_sqlx_project(dir.path(), Some(schema())).unwrap();
    let model = p
        .models
        .get("acme.core.deep_model")
        .expect("the deep model loads");
    assert!(model.path.as_deref().unwrap().len() > 260);
    assert_eq!(
        p.upstream()["acme.core.deep_model"],
        BTreeSet::from(["acme.staging.stg_orders".to_string()])
    );
}

#[cfg(unix)]
#[test]
fn symlinks_are_not_followed() {
    let dir = project();
    let outside = TempDir::new().unwrap();
    write(outside.path(), "evil.sqlx", b"SELECT 1 AS leaked\n");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("definitions/linked")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("evil.sqlx"),
        dir.path().join("definitions/evil_link.sqlx"),
    )
    .unwrap();
    let p = load_sqlx_project(dir.path(), None).unwrap();
    assert!(!p.models.keys().any(|k| k.contains("evil")));
    assert_eq!(
        p.diagnostics
            .iter()
            .filter(|d| d.code == "linked_path")
            .count(),
        2
    );
}
