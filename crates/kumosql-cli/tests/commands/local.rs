use super::{checked, compact, fixture, input_error, kumosql, ok};
use serde_json::{json, Value};

fn report(args: &[&str], command: &str) -> Value {
    let run = kumosql(args);
    compact(&run);
    assert!(!run.stdout.contains("unused_private_text"));
    assert_eq!(run.stdout, kumosql(args).stdout);
    checked(&run, command)
}

#[test]
fn scans_tableau_relations_and_notebook_sql_cells() {
    let book = report(
        &["assets", "tableau", &fixture("local/sales.twb")],
        "assets",
    );
    assert_eq!(book["kind"], "tableau");
    assert_eq!(book["files"], 1);
    assert_eq!(book["references"][0]["table"], "demo.sales.orders");
    assert_eq!(book["references"][0]["relation"], "reads");
    assert_eq!(book["references"][0]["origin"], "declared");
    assert_eq!(book["unknown"], json!([]));

    let notebooks = report(
        &["assets", "notebook", &fixture("local"), "--offline"],
        "assets",
    );
    assert_eq!(notebooks["files"], 2);
    let refs = notebooks["references"].as_array().unwrap();
    for (table, relation, cell) in [
        ("demo.sales.orders", "reads", 2),
        ("demo.sales.summary", "writes", 2),
        ("demo.sales.regions", "reads", 3),
    ] {
        assert!(
            refs.iter().any(|r| r["table"] == table
                && r["relation"] == relation
                && r["actor"] == format!("sales.ipynb#cell{cell}")),
            "{refs:?}"
        );
    }
    assert_eq!(notebooks["unknown"][0]["file"], "invalid.ipynb");
}

#[test]
fn compares_both_snapshots_and_marks_incomplete_input() {
    let base = fixture("local/base");
    let head = fixture("local/head");
    let doc = report(&["change-report", &base, &head], "change-report");
    let orders = &doc["changes"][0];
    assert_eq!(orders["model"], "sales.orders");
    assert_eq!(orders["kind"], "modified");
    assert_eq!(orders["contract"]["columns_added"], json!(["label"]));
    assert_eq!(orders["consumers"]["models"], json!(["sales.summary"]));
    assert_eq!(doc["changes"][1]["kind"], "added");
    let reverse = report(&["change-report", &head, &base], "change-report");
    assert_eq!(reverse["changes"][1]["kind"], "removed");

    let project = fixture("dataform");
    let same = report(&["change-report", &project, &project], "change-report");
    assert_eq!(same["changes"], json!([]));
    assert!(same["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["snapshot"] == "head" && d["code"] == "sqlx_parse_error"));
}

#[test]
fn reports_incremental_only_edits_and_disablement_by_name() {
    let base = fixture("incremental/base");
    for (other, part) in [
        (fixture("incremental/head"), "incremental_query"),
        (fixture("incremental/disabled"), "disabled"),
    ] {
        for (from, to) in [(&base, &other), (&other, &base)] {
            let doc = report(&["change-report", from, to], "change-report");
            let changes = doc["changes"].as_array().unwrap();
            assert_eq!(changes.len(), 1, "{doc}");
            let ids = &changes[0];
            assert_eq!(ids["model"], "sales.ids");
            assert_eq!(ids["kind"], "modified");
            assert_eq!(ids["definition_changed"], json!([part]), "{doc}");
            let label = ids["verification"]["label"].as_str().unwrap();
            assert!(
                !matches!(label, "proven" | "planner_checked" | "unchanged"),
                "{label}"
            );
            let text = doc.to_string();
            assert!(!text.contains("1000") && !text.contains("WHERE"), "{text}");
        }
    }
    let same = report(&["change-report", &base, &base], "change-report");
    assert_eq!(same["changes"], json!([]));
}

/// A kumosql.yaml whose semantic paths are the shipped cube-plan example.
fn semantic_config() -> String {
    let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples");
    let slash = |name: &str| {
        docs.join(name)
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("//?/")
            .to_string()
    };
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mcp-semantic.yaml");
    std::fs::write(
        &path,
        format!(
            "semantic:\n  models: \"{}\"\n  output_specs: [\"{}\"]\n",
            slash("cube-plan-model"),
            slash("cube-plan-output-spec.yaml")
        ),
    )
    .unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn discovery_and_invocation_share_the_local_tool_set() {
    let discovery = report(&["mcp", "tools"], "mcp-tools");
    let tools = discovery["tools"].as_array().unwrap();
    let index = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mcp-call-index.json");
    let index = index.to_string_lossy().into_owned();
    let _ = std::fs::remove_file(&index);
    ok(&kumosql(&[
        "asset-index",
        "add",
        "--dataform",
        &fixture("dataform"),
        "--no-git",
        "--index",
        &index,
    ]));
    let saved = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mcp-call-data");
    let calls = [
        // a name that is found comes with the folders of the index, which are absolute paths
        ("references", json!({"name":"not_named_here"})),
        ("rules_list", json!({})),
        ("crosswalk_lookup", json!({})),
        ("list_tables", json!({})),
        ("describe_table", json!({"table":"summary"})),
        (
            "trace_column",
            json!({"table":"summary", "column":"revenue"}),
        ),
        ("impact", json!({"table":"orders"})),
        ("find_existing", json!({"table":"summary"})),
        ("find_tables", json!({"need":"revenue"})),
        (
            "compare_queries",
            json!({"left":"SELECT 1 AS a", "right":"SELECT 1 AS a"}),
        ),
        ("clean_query", json!({"sql":"SELECT 1 AS a WHERE 1 = 1"})),
        ("rewrite_query", json!({"sql":"SELECT 1 AS a WHERE 1 = 1"})),
        ("fix_query", json!({"sql":"SELECT 1 AS a"})),
        ("format_query", json!({"sql":"select 1 as a from items"})),
        (
            "convert_to_sqlx",
            json!({"sql":"CREATE OR REPLACE TABLE proj.ds.items AS SELECT 1 AS id"}),
        ),
        ("project_checks", json!({})),
        (
            "rows_filtered",
            json!({"table":"summary", "column":"revenue"}),
        ),
        ("deployed_status", json!({"table":"summary"})),
        ("check_query", json!({"sql":"SELECT 1 AS a"})),
        (
            "profile_table",
            json!({"table":"t", "data":"a\n1\n", "format":"csv"}),
        ),
        (
            "join_profile",
            json!({"keys":"id", "left_rows":[{"id":1}], "right_rows":[{"id":1}]}),
        ),
        ("writers", json!({"table":"summary"})),
        ("readers", json!({"table":"orders"})),
        ("freshness", json!({"table":"summary"})),
        ("owner", json!({"table":"summary"})),
        ("where_defined", json!({"column":"revenue"})),
        (
            "reconcile_summary",
            json!({"result":{"matched_rows":1, "unexplained_rows":0, "keys_both":1}}),
        ),
        (
            "check_malloy",
            json!({"text":"source: items is proj.ds.items { primary_key: id }"}),
        ),
        (
            "metric_consistency",
            json!({"table":"summary", "column":"revenue"}),
        ),
        (
            "check_fd_contracts",
            json!({"text":"schema: kumosql/fd-contract/v1\nid: order_region\ntable: shop.orders\nkind: entity\ndeterminant: [order_id]\ndependents: [region]\n"}),
        ),
        (
            "check_stand_ins",
            json!({"text":"schema: kumosql/stand-in/v1\nid: orders_stand_in\nstand_in: shop.orders_v1\ncanonical: shop.orders_v2\nmode: equivalent\nkey_coverage: exact\nkeys: [order_id]\ncolumn_map:\n  - stand_in: amount\n    canonical: total_amount\n"}),
        ),
        (
            "semantic_coverage",
            json!({"malloy_text":"source: orders is shop.orders extend { measure: revenue is amount.sum() }"}),
        ),
        ("cube_plan", json!({"policy": "contractual"})),
    ];
    assert_eq!(tools.len(), calls.len());
    for (name, args) in calls {
        let definition = tools.iter().find(|t| t["name"] == name).unwrap();
        assert!(jsonschema::validator_for(&definition["inputSchema"])
            .unwrap()
            .is_valid(&args));
        let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mcp-arguments.json");
        std::fs::write(&path, args.to_string()).unwrap();
        // cube_plan reads its output specs and model from the configured semantic paths.
        let config = semantic_config();
        let mut argv = vec![
            "mcp".to_string(),
            "call".to_string(),
            fixture("dataform"),
            name.to_string(),
            "--arguments".to_string(),
            path.to_string_lossy().into_owned(),
        ];
        if name == "cube_plan" {
            argv.splice(0..0, ["--config".to_string(), config.clone()]);
        }
        // two tools answer from a file or folder the caller names
        match name {
            "references" => argv.extend(["--asset-index".to_string(), index.clone()]),
            "crosswalk_lookup" => argv.extend([
                "--data-dir".to_string(),
                saved.to_string_lossy().into_owned(),
            ]),
            _ => {}
        }
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let run = kumosql(&argv);
        std::fs::remove_file(path).unwrap();
        compact(&run);
        let result = checked(&run, "mcp-call");
        assert_eq!(result["tool"], name);
        assert!(result["result"]["answer"].is_string());
        if matches!(name, "describe_table" | "trace_column" | "impact") {
            let refs = result["result"]["references"].as_array().unwrap();
            assert!(!refs.is_empty(), "{name} missing references: {result}");
        }
    }
    let listing = report(
        &["mcp", "call", &fixture("dataform"), "list_tables"],
        "mcp-call",
    );
    assert!(listing["result"]["counts"]["models"].as_u64().unwrap() > 0);
    let run = kumosql(&[
        "mcp",
        "call",
        &fixture("dataform"),
        "describe_table",
        "--arguments",
        &fixture("local/describe.json"),
        "--pretty",
        "--offline",
    ]);
    ok(&run);
    let doc = checked(&run, "mcp-call");
    assert_eq!(doc["tool"], "describe_table");
    assert!(doc["result"]["answer"]
        .as_str()
        .unwrap()
        .contains("summary"));
    assert!(doc["result"].to_string().len() <= 1000);
    assert!(!doc["result"].to_string().contains("profile_table"));
    assert!(!doc["result"].to_string().contains("--source-schema"));
}

#[test]
fn mcp_call_cursor_round_trip_bom_and_table_level_rows_filtered() {
    let tmp = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let paged_proj = tmp.join(format!("mcp-paged-proj-{}", std::process::id()));
    let defs = paged_proj.join("definitions");
    let _ = std::fs::remove_dir_all(&paged_proj);
    std::fs::create_dir_all(&defs).unwrap();
    std::fs::write(
        paged_proj.join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: ds\n",
    )
    .unwrap();
    for i in 0..25 {
        std::fs::write(
            defs.join(format!("orders_{i:02}.sqlx")),
            format!(
                "config {{ type: \"table\" }}\nSELECT {i} AS order_id, 'open' AS status, {i} * 10 AS amount\n"
            ),
        )
        .unwrap();
    }

    let page1_args = tmp.join("mcp-bom-page1.json");
    let mut bom_json = vec![0xEF, 0xBB, 0xBF];
    bom_json.extend_from_slice(br#"{"max_bytes":1000}"#);
    std::fs::write(&page1_args, bom_json).unwrap();
    let run1 = kumosql(&[
        "mcp",
        "call",
        &paged_proj.to_string_lossy(),
        "list_tables",
        "--arguments",
        &page1_args.to_string_lossy(),
    ]);
    std::fs::remove_file(&page1_args).unwrap();
    compact(&run1);
    let doc1 = checked(&run1, "mcp-call");
    assert_eq!(doc1["result"]["truncated"], json!(true), "{doc1}");
    let cursor = doc1["result"]["cursor"].as_str().expect("page 1 cursor");
    assert!(!cursor.is_empty(), "{doc1}");

    let page2_args = tmp.join("mcp-page2.json");
    std::fs::write(
        &page2_args,
        json!({"cursor": cursor, "max_bytes": 1000}).to_string(),
    )
    .unwrap();
    let run2 = kumosql(&[
        "mcp",
        "call",
        &paged_proj.to_string_lossy(),
        "list_tables",
        "--arguments",
        &page2_args.to_string_lossy(),
    ]);
    std::fs::remove_file(&page2_args).unwrap();
    compact(&run2);
    let doc2 = checked(&run2, "mcp-call");
    assert_eq!(doc2["tool"], "list_tables");
    assert!(doc2["result"]["answer"].is_string());
    let page1_tables = doc1["result"]["tables"].as_array().unwrap();
    let page2_tables = doc2["result"]["tables"].as_array().unwrap();
    assert!(!page2_tables.is_empty(), "{doc2}");
    assert_ne!(page1_tables[0], page2_tables[0], "{doc1}\n{doc2}");

    // Passing list_tables' cursor to describe_table must fail with a structural error.
    let bad_cursor = tmp.join("mcp-bad-cursor.json");
    std::fs::write(
        &bad_cursor,
        json!({"table": "orders_00", "cursor": cursor}).to_string(),
    )
    .unwrap();
    let mismatch = kumosql(&[
        "mcp",
        "call",
        &paged_proj.to_string_lossy(),
        "describe_table",
        "--arguments",
        &bad_cursor.to_string_lossy(),
    ]);
    std::fs::remove_file(&bad_cursor).unwrap();
    let err = input_error(&mismatch, "bad_arguments");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cursor is not one that describe_table gave"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&paged_proj);

    // Table-level rows_filtered works without column or predicate.
    let table_rf = tmp.join("mcp-rows-filtered-table.json");
    std::fs::write(&table_rf, json!({"table": "summary"}).to_string()).unwrap();
    let run_rf = kumosql(&[
        "mcp",
        "call",
        &fixture("dataform"),
        "rows_filtered",
        "--arguments",
        &table_rf.to_string_lossy(),
    ]);
    std::fs::remove_file(&table_rf).unwrap();
    compact(&run_rf);
    let doc_rf = checked(&run_rf, "mcp-call");
    assert_eq!(doc_rf["tool"], "rows_filtered");
    assert!(doc_rf["result"]["answer"].is_string());
    assert!(!doc_rf["result"].to_string().contains("profile_table"));

    // find_existing term not found suggests `find_tables need=...` (not `query=...`).
    let fe_args = tmp.join("mcp-find-existing.json");
    std::fs::write(&fe_args, json!({"term": "no_such_metric_xyz"}).to_string()).unwrap();
    let run_fe = kumosql(&[
        "mcp",
        "call",
        &fixture("dataform"),
        "find_existing",
        "--arguments",
        &fe_args.to_string_lossy(),
    ]);
    std::fs::remove_file(&fe_args).unwrap();
    compact(&run_fe);
    let doc_fe = checked(&run_fe, "mcp-call");
    let next_text = doc_fe["result"]["next"].to_string();
    assert!(next_text.contains("find_tables need="), "{next_text}");
    assert!(!next_text.contains("find_tables query="), "{next_text}");

    // Structural errors without echoing private identifiers.
    let cases = [
        (
            "describe_table",
            json!({"unused_private_text": 1}),
            "unknown argument; allowed arguments for describe_table:",
        ),
        (
            "describe_table",
            json!({}),
            "missing required argument: table",
        ),
        (
            "list_tables",
            json!({"cursor": "abc", "offset": 1}),
            "pass cursor or offset, not both",
        ),
        (
            "describe_table",
            json!({"table": "unused_private_text"}),
            "table not found in this project",
        ),
        (
            "check_malloy",
            json!({"path": "unused_private_text.malloy"}),
            "file paths are not available in offline mode",
        ),
    ];
    for (tool, args, expected) in cases {
        let path = tmp.join("mcp-err-args.json");
        std::fs::write(&path, args.to_string()).unwrap();
        let run = kumosql(&[
            "mcp",
            "call",
            &fixture("dataform"),
            tool,
            "--arguments",
            &path.to_string_lossy(),
        ]);
        std::fs::remove_file(&path).unwrap();
        let err = input_error(&run, "bad_arguments");
        assert!(
            err["error"]["message"].as_str().unwrap().contains(expected),
            "{tool} {args}: {err}"
        );
        assert!(!run.stdout.contains("unused_private_text"));
        assert!(!run.stderr.contains("unused_private_text"));
    }
}

#[test]
fn disallows_other_tools_and_keeps_input_out_of_errors() {
    for name in [
        "check_query",
        "profile_table",
        "join_profile",
        "crosswalk_lookup",
        "unused_private_text",
    ] {
        let run = kumosql(&["mcp", "call", &fixture("dataform"), name]);
        input_error(&run, "bad_arguments");
        assert!(!run.stdout.contains("unused_private_text"));
        assert!(!run.stderr.contains("unused_private_text"));
    }
    for (file, kind) in [
        ("local/unsafe.json", "bad_arguments"),
        ("local/invalid.ipynb", "bad_input"),
        ("missing.json", "not_found"),
    ] {
        let run = kumosql(&[
            "mcp",
            "call",
            &fixture("dataform"),
            "list_tables",
            "--arguments",
            &fixture(file),
        ]);
        input_error(&run, kind);
        assert!(!run.stdout.contains("unused_private_text"));
        assert!(!run.stderr.contains("unused_private_text"));
    }
    input_error(
        &kumosql(&["assets", "notebook", &fixture("local/sales.twb")]),
        "bad_input",
    );
    input_error(
        &kumosql(&["change-report", &fixture("local/base"), &fixture("missing")]),
        "not_found",
    );
}
