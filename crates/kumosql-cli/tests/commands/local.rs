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

#[test]
fn discovery_and_invocation_share_the_local_tool_set() {
    let discovery = report(&["mcp", "tools"], "mcp-tools");
    let tools = discovery["tools"].as_array().unwrap();
    let calls = [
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
            "rows_filtered",
            json!({"table":"summary", "column":"revenue"}),
        ),
    ];
    assert_eq!(tools.len(), calls.len());
    for (name, args) in calls {
        let definition = tools.iter().find(|t| t["name"] == name).unwrap();
        assert!(jsonschema::validator_for(&definition["inputSchema"])
            .unwrap()
            .is_valid(&args));
        let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mcp-arguments.json");
        std::fs::write(&path, args.to_string()).unwrap();
        let run = kumosql(&[
            "mcp",
            "call",
            &fixture("dataform"),
            name,
            "--arguments",
            &path.to_string_lossy(),
        ]);
        std::fs::remove_file(path).unwrap();
        compact(&run);
        let result = checked(&run, "mcp-call");
        assert_eq!(result["tool"], name);
        assert!(result["result"]["answer"].is_string());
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
