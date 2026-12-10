//! Integration tests for flexible in-memory inputs in `kumosql-assets`.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;
use kumosql_assets::answer::{render, DEFAULT_BYTES};
use kumosql_assets::asset_index::references::{NameBook, Target, MAX_FILE_BYTES};
use kumosql_assets::asset_index::{sources_report, Asker};
use kumosql_assets::{
    ingest_queries, ingest_sql, rescan_references_in_memory, scan_files_in_memory, AssetIndex,
};
use kumosql_pipeline::{SchemaFile, SourceSchema};
use serde_json::Value;

#[test]
fn scan_files_in_memory_filters_normalizes_and_finds_references() {
    let mut target = Target::new("acme.sales.orders", &["acme", "sales", "orders"]);
    target.ref_names.insert("orders".into());
    let book = NameBook::new([&target]);

    let files = BTreeMap::from([
        (
            "./definitions\\orders.sqlx".to_string(),
            "\u{feff}config { type: \"table\", name: \"orders\" }\nSELECT * FROM acme.sales.orders\n"
                .to_string(),
        ),
        (
            "/docs/guide.md".to_string(),
            "# Orders\n\n## orders\n\nSee `orders` or sales.orders.\n".to_string(),
        ),
        (
            "target/compiled/orders.sql".to_string(),
            "SELECT * FROM `acme.sales.orders`;\n".to_string(),
        ),
        (
            ".git/HEAD".to_string(),
            "ref: refs/heads/main\n".to_string(),
        ),
        (
            "node_modules/pkg/orders.sql".to_string(),
            "SELECT * FROM acme.sales.orders;\n".to_string(),
        ),
        ("logo.png".to_string(), "binary".to_string()),
        (
            "workbooks/sales.twb".to_string(),
            "<workbook>acme.sales.orders</workbook>".to_string(),
        ),
        (
            "huge.sql".to_string(),
            "x".repeat((MAX_FILE_BYTES as usize) + 1),
        ),
    ]);

    let mut budget = 10_000_000;
    let walk = scan_files_in_memory(&files, &book, "", &mut budget);

    let seen_paths: Vec<&str> = walk.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        seen_paths,
        [
            "definitions/orders.sqlx",
            "docs/guide.md",
            "huge.sql",
            "target/compiled/orders.sql",
            "workbooks/sales.twb",
        ]
    );
    assert_eq!(walk.too_large, ["huge.sql"]);
    assert!(!walk.truncated);
    assert!(walk
        .files
        .iter()
        .find(|f| f.path == "huge.sql")
        .is_some_and(|f| !f.scanned));
    assert!(walk
        .files
        .iter()
        .find(|f| f.path == "target/compiled/orders.sql")
        .is_some_and(|f| f.generated && f.scanned));

    // Workbook XML text is not scanned for references
    assert!(!walk
        .references
        .iter()
        .any(|r| r.path == "workbooks/sales.twb"));

    let ref_kinds: BTreeSet<(&str, &str)> = walk
        .references
        .iter()
        .map(|r| (r.path.as_str(), r.kind.as_str()))
        .collect();
    assert!(ref_kinds.contains(&("definitions/orders.sqlx", "config_name")));
    assert!(ref_kinds.contains(&("definitions/orders.sqlx", "qualified_name")));
    assert!(ref_kinds.contains(&("definitions/orders.sqlx", "file_name")));
    assert!(ref_kinds.contains(&("docs/guide.md", "markdown_heading")));
    assert!(ref_kinds.contains(&("docs/guide.md", "markdown_code")));
    assert!(ref_kinds.contains(&("docs/guide.md", "partial_name")));
    assert!(ref_kinds.contains(&("target/compiled/orders.sql", "qualified_name")));

    // Budget exhaustion truncates cleanly
    let mut small_budget = 1;
    let truncated = scan_files_in_memory(&files, &book, "repo/", &mut small_budget);
    assert!(truncated.truncated);
    assert_eq!(truncated.files.len(), 1);
    assert_eq!(truncated.files[0].path, "repo/definitions/orders.sqlx");
}

#[test]
fn ingest_sql_populates_assets_edges_and_columns_without_disk() {
    let mut index = AssetIndex::in_memory();
    let schema = SchemaFile::parse_ddl(
        "CREATE TABLE acme.raw.orders_raw (order_id INT64, customer_id INT64, amount NUMERIC);",
    )
    .unwrap();

    let script = r#"
        CREATE TABLE acme.sales.stg_orders AS
            SELECT order_id, customer_id, amount * 1.1 AS amount_eur FROM acme.raw.orders_raw;
        CREATE VIEW acme.sales.customer_totals AS
            SELECT customer_id, SUM(amount_eur) AS total FROM acme.sales.stg_orders GROUP BY customer_id;
        SELECT customer_id, total FROM acme.sales.customer_totals WHERE total > 10;
    "#;

    let summary = ingest_sql(&mut index, script, Some(&schema), "sales_script").unwrap();
    assert_eq!(summary["models"], 3);

    let asker = Asker::new(&index, "show", None);

    let writers = render(
        &asker.writers("acme.sales.stg_orders", 0).unwrap(),
        DEFAULT_BYTES,
    );
    assert_eq!(writers["code_writers"][0]["actor"], "acme.sales.stg_orders");
    assert_eq!(writers["code_writers"][0]["kind"], "model");

    let readers = render(
        &asker
            .readers("acme.sales.customer_totals", None, true, true, 0)
            .unwrap(),
        DEFAULT_BYTES,
    );
    let reader_actors: BTreeSet<&str> = readers["code_readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["actor"].as_str().unwrap())
        .collect();
    assert!(reader_actors.contains("query"), "{readers}");

    let defined = render(
        &asker.where_defined("amount_eur", None, 0).unwrap(),
        DEFAULT_BYTES,
    );
    let tables: BTreeSet<&str> = defined["computed_in"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["table"].as_str().unwrap())
        .collect();
    assert!(tables.contains("acme.sales.stg_orders"), "{defined}");

    // Re-ingesting the same source_name replaces its own rows without leaving stale models
    ingest_sql(
        &mut index,
        "CREATE TABLE acme.sales.only_one AS SELECT 1 AS id;",
        None,
        "sales_script",
    )
    .unwrap();
    let asker = Asker::new(&index, "show", None);
    let old_writers = render(
        &asker.writers("acme.sales.stg_orders", 0).unwrap(),
        DEFAULT_BYTES,
    );
    assert!(old_writers.get("code_writers").is_none(), "{old_writers}");
    let new_writers = render(
        &asker.writers("acme.sales.only_one", 0).unwrap(),
        DEFAULT_BYTES,
    );
    assert_eq!(
        new_writers["code_writers"][0]["actor"],
        "acme.sales.only_one"
    );

    // A second distinct source_name coexists in the same index
    ingest_sql(
        &mut index,
        "CREATE TABLE acme.finance.ledger AS SELECT 1 AS entry_id;",
        None,
        "finance_script",
    )
    .unwrap();
    let report = sources_report(&index);
    assert_eq!(report["sources"].as_array().unwrap().len(), 2);
}

#[test]
fn ingest_queries_and_rescan_references_in_memory_end_to_end() {
    let mut index = AssetIndex::in_memory();

    let mut source_schema = SourceSchema::new();
    source_schema.insert(
        "acme.raw.events".to_string(),
        IndexMap::from([
            ("event_id".to_string(), "INT64".to_string()),
            ("user_id".to_string(), "INT64".to_string()),
        ]),
    );

    let summary = ingest_queries(
        &mut index,
        [
            (
                "acme.sales.stg_events",
                "SELECT event_id, user_id FROM acme.raw.events",
            ),
            (
                "acme.sales.mart_events",
                "SELECT * FROM acme.sales.stg_events",
            ),
        ],
        Some(source_schema),
        "events_queries",
    )
    .unwrap();
    assert_eq!(summary["models"], 2);

    let asker = Asker::new(&index, "show", None);
    let mart_writers = render(
        &asker.writers("acme.sales.mart_events", 0).unwrap(),
        DEFAULT_BYTES,
    );
    assert_eq!(
        mart_writers["code_writers"][0]["actor"],
        "acme.sales.mart_events"
    );

    let event_id_defs = render(
        &asker.where_defined("event_id", None, 0).unwrap(),
        DEFAULT_BYTES,
    );
    let declared_tables: BTreeSet<&str> = event_id_defs["declared_in"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["table"].as_str().unwrap())
        .collect();
    let passed_tables: BTreeSet<&str> = event_id_defs["passed_through"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["table"].as_str().unwrap())
        .collect();
    assert_eq!(
        declared_tables,
        BTreeSet::from(["acme.raw.events"]),
        "{event_id_defs}"
    );
    assert_eq!(
        passed_tables,
        BTreeSet::from(["acme.sales.mart_events", "acme.sales.stg_events"]),
        "{event_id_defs}"
    );

    // Scan an in-memory file tree against every asset ingested above
    let mut mem_files = BTreeMap::from([
        (
            "docs/events.md".to_string(),
            "## mart_events\n\nReads `stg_events` and `acme.sales.mart_events`.\n".to_string(),
        ),
        (
            "definitions/mart_events.sqlx".to_string(),
            "config { type: \"table\" }\nSELECT * FROM ${ref(\"stg_events\")}\n".to_string(),
        ),
        (
            "models/schema.yml".to_string(),
            "models:\n  - name: mart_events\n".to_string(),
        ),
    ]);

    let rescan_summary = rescan_references_in_memory(&mut index, &mem_files).unwrap();
    assert_eq!(rescan_summary["files"], 3);
    assert!(rescan_summary["references"].as_u64().unwrap() >= 4);

    let refs = render(
        &Asker::new(&index, "show", None)
            .references("acme.sales.mart_events", None, true, true, 0)
            .unwrap(),
        DEFAULT_BYTES,
    );
    let items = refs["references"].as_array().unwrap();
    let found: BTreeSet<(&str, &str)> = items
        .iter()
        .map(|r| (r["path"].as_str().unwrap(), r["kind"].as_str().unwrap()))
        .collect();
    assert!(found.contains(&("docs/events.md", "markdown_heading")));
    assert!(found.contains(&("docs/events.md", "qualified_name")));
    assert!(found.contains(&("definitions/mart_events.sqlx", "file_name")));
    assert!(found.contains(&("models/schema.yml", "yaml_name")));
    assert!(items
        .iter()
        .all(|r| r["file_sha256"].as_str().is_some_and(|s| !s.is_empty())));

    // Updating the in-memory file map replaces previous in-memory references cleanly
    mem_files.remove("models/schema.yml");
    let rescan_two = rescan_references_in_memory(&mut index, &mem_files).unwrap();
    assert_eq!(rescan_two["files"], 2);
    let refs_two = render(
        &Asker::new(&index, "show", None)
            .references("acme.sales.mart_events", None, true, false, 0)
            .unwrap(),
        DEFAULT_BYTES,
    );
    let paths_two: BTreeSet<&str> = refs_two["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert!(!paths_two.contains("models/schema.yml"));
    assert!(paths_two.contains("docs/events.md"));

    // Verify all sources (queries + in-memory files) appear in sources_report
    let report = sources_report(&index);
    let kinds: BTreeSet<&str> = report["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, BTreeSet::from(["queries", "files"]));
    let _check_value: &Value = &report["tables"];
}
