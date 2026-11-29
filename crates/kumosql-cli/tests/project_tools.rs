//! End-to-end tests of the project tools (sqlx-config, check-malloy, definition-conflicts,
//! key-check) and of the flags newly wired into existing commands: pipeline-report --job-sql and
//! --boundary, equivalence suggest, incremental-report --advise, compare-outputs summarize
//! --previous, reconcile --map saved, mcp --job-sql/--no-cache/--asset-index/--rules/
//! --reconcile-results and ui --job-sql. Everything runs offline.

mod common;

use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{mcp_session, Env};
use serde_json::{json, Value};

/// A job folder whose one scheduled job writes the fixture's declared source `p.raw.orders`.
fn jobs(env: &Env) -> String {
    env.write(
        "jobs/jobs.yaml",
        "defaults:\n  project: p\n  dataset: raw\njobs:\n  - job_id: load_orders\n    script: load_orders.sql\n    steps:\n      - step: 1\n        destination: raw.orders\n",
    );
    env.write(
        "jobs/load_orders.sql",
        "CREATE OR REPLACE TABLE raw.orders AS\nSELECT id, amount, status FROM landing.orders_feed WHERE id IS NOT NULL;\n",
    );
    env.path("jobs").display().to_string()
}

// ---------------------------------------------------------------------------------- sqlx-config

#[test]
fn sqlx_config_shows_previews_saves_and_applies_edits() {
    let env = Env::new();
    env.project("proj");
    let before = env.snapshot("proj");

    let show = env.run(&[
        "sqlx-config",
        "show",
        "proj",
        "type, tags where type in (table, view)",
    ]);
    show.expect(0);
    assert!(
        show.stdout
            .contains("definitions/order_totals.sqlx  type=\"table\"  tags=-"),
        "{}",
        show.stdout
    );
    assert!(
        show.stdout.trim_end().ends_with("3 of 4 files selected"),
        "{}",
        show.stdout
    );
    let json = env.run(&["sqlx-config", "show", "proj", "--json"]);
    json.expect(0);
    assert_eq!(json.json()["files_read"], 4);

    let edit = [
        "sqlx-config",
        "edit",
        "proj",
        "tags += \"finance\" where type in (table)",
    ];
    let preview = env.run(&edit);
    preview.expect(0);
    assert!(
        preview
            .stdout
            .contains("+config { type: \"table\", tags: [\"finance\"] }"),
        "{}",
        preview.stdout
    );
    assert!(preview.stdout.contains("PREVIEW: nothing was written."));
    let stat = env.run(&[&edit[..], &["--stat"]].concat());
    assert!(
        stat.stdout.contains("definitions/order_totals.sqlx  +1 -1"),
        "{}",
        stat.stdout
    );
    let saved = env.run(&[&edit[..], &["--plan", "plan.json"]].concat());
    saved.expect(0);
    assert!(saved.stdout.contains("The plan is saved"));
    assert_eq!(
        env.snapshot("proj"),
        before,
        "previews and plans write nothing"
    );

    // the command from a file (no shell quoting), and a command that differs from the plan's
    env.write(
        "cmd.txt",
        "\u{feff}tags += \"finance\" where type in (table)",
    );
    env.run(&["sqlx-config", "edit", "proj", "--command-file", "cmd.txt"])
        .expect(0);
    env.run(&[
        "sqlx-config",
        "edit",
        "proj",
        "tags += \"other\"",
        "--apply",
        "--plan",
        "plan.json",
    ])
    .expect(2);
    let applied = env.run(&[
        "sqlx-config",
        "edit",
        "proj",
        "--apply",
        "--plan",
        "plan.json",
    ]);
    applied.expect(0);
    assert!(
        applied.stdout.contains("2 of 2 planned files written"),
        "{}",
        applied.stdout
    );
    assert!(env
        .read("proj/definitions/order_totals.sqlx")
        .starts_with("config { type: \"table\", tags: [\"finance\"] }"));
    // applying the same plan again: the files changed since, so each is refused (exit 3)
    env.run(&[
        "sqlx-config",
        "edit",
        "proj",
        "--apply",
        "--plan",
        "plan.json",
    ])
    .expect(3);

    // --apply without a plan, from standard input, with --json
    let piped = env.run_with_stdin(
        &[
            "sqlx-config",
            "edit",
            "proj",
            "--command-file",
            "-",
            "--apply",
            "--json",
        ],
        "labels.team = \"finance\" where type in (view)",
    );
    piped.expect(0);
    assert_eq!(piped.json()["applied"][0]["ok"], true);
    assert!(env
        .read("proj/definitions/stg_orders.sqlx")
        .contains("team: \"finance\""));

    // a command that does not parse points at the place
    let bad = env.run(&["sqlx-config", "edit", "proj", "tags +== bad"]);
    bad.expect(2);
    assert!(bad.stderr.contains('^'), "{}", bad.stderr);
    env.run(&["sqlx-config", "edit", "proj"]).expect(2);
    env.run(&["sqlx-config", "show", "no-such-folder"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- check-malloy

#[test]
fn check_malloy_weighs_keys_and_columns_against_the_project() {
    let env = Env::new();
    env.project("proj");
    env.write(
        "malloy/model.malloy",
        "source: totals is duckdb.table(\"p.analytics.order_totals\") extend {\n  primary_key: status\n  measure: total_sum is sum(total)\n}\n\nsource: copy is duckdb.table(\"p.analytics.order_totals_copy\") extend {\n  primary_key: total\n}\n",
    );
    let run = env.run(&["check-malloy", "malloy", "--project", "proj"]);
    run.expect(0);
    assert!(
        run.stdout
            .starts_with("check-malloy: 0 contradicted, 1 unconfirmed"),
        "{}",
        run.stdout
    );
    assert!(run
        .stdout
        .contains("confirmed by the query of model order_totals, whose grain is (status)"));
    assert!(run
        .stdout
        .contains("kumosql key-check p.analytics.order_totals_copy --key total"));
    let json = env.run(&["check-malloy", "malloy", "--project", "proj", "--json"]);
    json.expect(0);
    let report = json.json();
    assert_eq!(report["counts"]["contradicted"], 0);
    assert!(
        report["counts"]["confirmed"].as_u64().unwrap() >= 2,
        "{report}"
    );

    // a column the model does not have: contradicted, exit 3
    env.write(
        "bad/model.malloy",
        "source: totals is duckdb.table(\"p.analytics.order_totals\") extend {\n  primary_key: status\n  dimension: region_name is region\n}\n",
    );
    let bad = env.run(&["check-malloy", "bad/model.malloy", "--project", "proj"]);
    bad.expect(3);
    assert!(
        bad.stdout.contains("CONTRADICTED missing_column"),
        "{}",
        bad.stdout
    );

    // without a project: structural checks, and grains only as declared
    let alone = env.run(&[
        "check-malloy",
        "malloy",
        "--assume-grain",
        "p.analytics.order_totals=status",
    ]);
    alone.expect(0);
    assert!(alone.stdout.contains("--assume-grain"), "{}", alone.stdout);
    env.run(&["check-malloy", "malloy", "--docs", "docs"])
        .expect(2);
    env.run(&["check-malloy", "missing-folder"]).expect(2);
    env.run(&["check-malloy", "malloy", "--assume-grain", "bad"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- definition-conflicts

#[test]
fn definition_conflicts_lists_terms_defined_several_ways() {
    let env = Env::new();
    env.project("proj");
    // the copy keeps only open orders: the same name, a different number
    env.write(
        "proj/definitions/order_totals_copy.sqlx",
        "config { type: \"table\" }\nSELECT status, SUM(amount) AS total FROM ${ref(\"stg_orders\")} WHERE status = 'open' GROUP BY status\n",
    );
    let run = env.run(&["definition-conflicts", "--project", "proj"]);
    run.expect(0);
    assert!(
        run.stdout.starts_with("1 term with several definitions"),
        "{}",
        run.stdout
    );
    assert!(run
        .stdout
        .contains("1. total: 2 definitions in 2 tables (computed)"));
    assert!(
        run.stdout.contains("differ only in WHERE"),
        "{}",
        run.stdout
    );
    let json = env.run(&["definition-conflicts", "--project", "proj", "--json"]);
    json.expect(0);
    let report = json.json();
    assert_eq!(report["format"], "definition-conflicts-1");
    assert_eq!(report["counts"]["conflicts"], 1);
    let term = env.run(&[
        "definition-conflicts",
        "--project",
        "proj",
        "--term",
        "status",
        "--json",
    ]);
    assert_eq!(term.json()["terms"][0]["term"], "status");
    let none = env.run(&[
        "definition-conflicts",
        "--project",
        "proj",
        "--term",
        "nothing_like_it",
    ]);
    assert!(none
        .stdout
        .contains("No model or Malloy field has that name."));

    // saved equivalences are shown on the conflict they name
    env.write(
        "eq.json",
        r#"[{"left": "p.analytics.order_totals", "right": "p.analytics.order_totals_copy", "columns": [["total", "total"]], "whole": false, "status": "differs", "explanation": "open_only"}]"#,
    );
    let saved = env.run(&[
        "definition-conflicts",
        "--project",
        "proj",
        "--equivalences",
        "eq.json",
    ]);
    saved.expect(0);
    assert!(saved.stdout.contains("saved:"), "{}", saved.stdout);
    env.write("bad.json", "{\"not\": \"a list\"}");
    env.run(&[
        "definition-conflicts",
        "--project",
        "proj",
        "--equivalences",
        "bad.json",
    ])
    .expect(2);
    env.run(&["definition-conflicts", "--project", "missing"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- key-check

#[test]
fn key_check_finds_repeats_nulls_and_join_fan_out() {
    let env = Env::new();
    let orders = env.write(
        "orders.csv",
        "id,amount,status\n1,2.5,open\n2,,closed\n3,4,open\n3,5,open\n",
    );
    let regions = env.write("regions.csv", "id,region\n1,eu\n2,us\n");
    let table = format!("orders={}", orders.display());
    let other = format!("regions={}", regions.display());

    let unique = env.run(&["key-check", "regions", "--key", "id", "--file", &other]);
    unique.expect(0);
    assert_eq!(unique.json()["ok"], true);
    let repeated = env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--file",
        &table,
        "-o",
        "key.json",
    ]);
    repeated.expect(3);
    let result = repeated.json();
    assert_eq!(result["duplicates"]["groups"], 1);
    assert_eq!(result["problems"][0], "duplicate_keys");
    assert!(
        result["duplicates"]["largest_groups"][0]
            .get("key")
            .is_none(),
        "no key values without --include-samples"
    );
    assert_eq!(env.read("key.json"), repeated.stdout);
    let samples = env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--file",
        &table,
        "--include-samples",
    ]);
    assert!(
        samples.stdout.contains("\"3\"") || samples.stdout.contains(": 3"),
        "{}",
        samples.stdout
    );
    // NULLs in a key column
    let nulls = env.run(&["key-check", "orders", "--key", "amount", "--file", &table]);
    nulls.expect(3);
    assert_eq!(nulls.json()["nulls"]["rows"], 1);

    // a proposed join: how it fans out and what it leaves unmatched
    let join = env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--join",
        "regions",
        "--file",
        &table,
        "--file",
        &other,
    ]);
    join.expect(3);
    assert!(join.json()["join"].is_object(), "{}", join.stdout);
    let sql = env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--file",
        &table,
        "--sql-only",
    ]);
    sql.expect(0);
    assert!(sql.stdout.contains("GROUP BY"), "{}", sql.stdout);
    let dry = env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--file",
        &table,
        "--dry-run",
    ]);
    assert!(dry.stdout.contains("local evaluator: nothing was run"));

    // BigQuery only with --project; bad options are usage errors
    let none = env.run(&["key-check", "p.d.t", "--key", "id"]);
    none.expect(2);
    assert!(none.stderr.contains("--project"), "{}", none.stderr);
    env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--file",
        &table,
        "--top",
        "0",
    ])
    .expect(2);
    env.run(&[
        "key-check",
        "orders",
        "--key",
        "id",
        "--on",
        "id=id",
        "--file",
        &table,
    ])
    .expect(2);
    env.run(&[
        "key-check",
        "orders",
        "--key",
        "no_such_column",
        "--file",
        &table,
    ])
    .expect(2);
}

// ---------------------------------------------------------------------------------- reconcile --map saved

#[test]
fn reconcile_maps_columns_with_the_saved_crosswalk() {
    let env = Env::new();
    let left = env.write(
        "l.csv",
        "id,amount,status\n1,2.5,open\n2,,closed\n3,4,open\n",
    );
    let right = env.write(
        "r.csv",
        "id,amount_usd,status\n1,2.5,open\n2,,closed\n3,4.5,open\n",
    );
    env.run(&[
        "equivalence",
        "add",
        "p.d.l",
        "p.d.r",
        "id=id",
        "amount=amount_usd",
        "status=status",
    ])
    .expect(0);
    let sides = [
        "reconcile",
        "--left",
        "l",
        "--right",
        "r",
        "--key",
        "id",
        "--map",
        "saved",
        "--file",
        &format!("l={}", left.display()),
        "--file",
        &format!("r={}", right.display()),
    ];
    let run = env.run(&sides);
    run.expect(3);
    let result = run.json();
    assert_eq!(result["crosswalk"], "saved");
    assert_eq!(result["column_map"], json!({"amount": "amount_usd"}));
    assert_eq!(result["column_mismatches"]["amount"], 1);
    assert!(result["audit_column_suggestions"].is_array());
    // a float tolerance wide enough explains the half unit
    let wide = env.run(&[&sides[..], &["--float-tolerance", "0.5"]].concat());
    wide.expect(0);
    let per_column = env.run(&[&sides[..], &["--tolerance", "amount=0.5"]].concat());
    per_column.expect(0);
    env.run(&[&sides[..], &["--tolerance", "amount=exact"]].concat())
        .expect(3);
    // a crosswalk file that is not one
    env.write("map.txt", "x");
    let bad: Vec<&str> = sides
        .iter()
        .map(|a| if *a == "saved" { "map.txt" } else { a })
        .collect();
    env.run(&bad).expect(2);
}

// ---------------------------------------------------------------------------------- equivalence suggest

#[test]
fn equivalence_suggest_proposes_pairs_and_saves_nothing() {
    let env = Env::new();
    env.project("proj");
    let run = env.run(&[
        "equivalence",
        "suggest",
        "--project",
        "proj",
        "--left",
        "order_totals",
        "--right",
        "order_totals_copy",
    ]);
    run.expect(0);
    let result = run.json();
    assert_eq!(result["left_tables"], json!(["p.analytics.order_totals"]));
    assert_eq!(result["selection"]["right"][0]["matched_by"], "table");
    assert!(
        !result["suggestions"].as_array().unwrap().is_empty(),
        "{result}"
    );
    assert!(result["note"]
        .as_str()
        .unwrap()
        .contains("nothing was saved"));
    // nothing was saved
    assert_eq!(env.run(&["equivalence", "list"]).json(), json!([]));
    let top = env.run(&[
        "equivalence",
        "suggest",
        "--project",
        "proj",
        "--left",
        "analytics",
        "--right",
        "staging",
        "--top",
        "1",
        "--min-score",
        "0",
    ]);
    top.expect(0);
    assert!(top.json()["suggestions"].as_array().unwrap().len() <= 1);
    env.run(&[
        "equivalence",
        "suggest",
        "--project",
        "proj",
        "--left",
        "nothing_matches_this",
        "--right",
        "order_totals",
    ])
    .expect(2);
    env.run(&[
        "equivalence",
        "suggest",
        "--project",
        "proj",
        "--left",
        "order_totals",
    ])
    .expect(2);

    // the crosswalk records keep their status, explanation, evidence and date
    env.run(&[
        "equivalence",
        "add",
        "p.a.l",
        "-",
        "--status",
        "missing",
        "--explanation",
        "retired",
        "--evidence",
        "SELECT 1",
        "--verified-at",
        "2026-11-01",
    ])
    .expect(0);
    let listed = env.run(&["equivalence", "list", "--status", "missing"]);
    assert_eq!(listed.json()[0]["explanation"], "retired");
    assert_eq!(listed.json()[0]["verified_at"], "2026-11-01");
    let removed = env.run(&["equivalence", "remove", "p.a.l", "--status", "missing"]);
    assert_eq!(removed.stdout, "removed\n");
}

// ---------------------------------------------------------------------------------- incremental-report --advise

#[test]
fn incremental_report_advises_which_tables_could_be_incremental() {
    let env = Env::new();
    env.project("proj");
    let text = env.run(&["incremental-report", "proj", "--advise"]);
    text.expect(0);
    assert!(
        text.stdout.starts_with("2 full-refresh tables:"),
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("Suggestions only"));
    env.write("bytes.json", "{\"order_totals\": 5e11}");
    let json = env.run(&[
        "incremental-report",
        "proj",
        "--advise",
        "--json",
        "--table-bytes",
        "bytes.json",
        "--changed-fraction",
        "0.01",
        "--limit",
        "1",
    ]);
    json.expect(0);
    let report = json.json();
    assert_eq!(report["models"].as_array().unwrap().len(), 1);
    assert!(report["summary"].is_object());
    assert!(report["notice"]
        .as_str()
        .unwrap()
        .contains("Suggestions only"));
    env.write("bad-bytes.json", "{\"order_totals\": -1}");
    env.run(&[
        "incremental-report",
        "proj",
        "--advise",
        "--table-bytes",
        "bad-bytes.json",
    ])
    .expect(2);
    env.run(&[
        "incremental-report",
        "proj",
        "--advise",
        "--changed-fraction",
        "2",
    ])
    .expect(2);
    env.run(&["incremental-report", "proj", "--changed-fraction", "0.5"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- compare-outputs summarize --previous

#[test]
fn compare_outputs_summarize_suggests_audit_columns_and_previous_confirms() {
    let env = Env::new();
    let rows = json!([
        {"model": "orders", "column_name": "*", "before_rows": 5, "after_rows": 5, "before_checksum": "a", "after_checksum": "b", "matches": false},
        {"model": "orders", "column_name": "id", "before_checksum": "1", "after_checksum": "1", "matches": true},
        {"model": "orders", "column_name": "_loaded_at", "before_checksum": "x", "after_checksum": "y", "matches": false},
    ]);
    let results = env.write("results.json", &rows.to_string());
    let earlier = env.write("earlier.json", &rows.to_string());
    let run = env.run(&["compare-outputs", "summarize", results.to_str().unwrap()]);
    run.expect(3);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert!(lines[0].starts_with("orders: mismatch"), "{}", run.stdout);
    assert!(lines[1].starts_with("suggestion: orders: _loaded_at looks like an audit column (low confidence, one run; --previous can confirm it)"), "{}", run.stdout);
    assert!(lines[1]
        .ends_with("To skip it, rerun with --ignore-column _loaded_at. Nothing was applied."));
    let confirmed = env.run(&[
        "compare-outputs",
        "summarize",
        results.to_str().unwrap(),
        "--previous",
        earlier.to_str().unwrap(),
    ]);
    confirmed.expect(3);
    assert!(
        confirmed
            .stdout
            .contains("(high confidence, two runs agree)"),
        "{}",
        confirmed.stdout
    );
    env.run(&[
        "compare-outputs",
        "summarize",
        results.to_str().unwrap(),
        "--previous",
        "missing.json",
    ])
    .expect(2);
}

// ---------------------------------------------------------------------------------- pipeline-report

#[test]
fn pipeline_report_loads_job_sql_and_a_boundary_file() {
    let env = Env::new();
    env.project("proj");
    let jobs = jobs(&env);
    let plain = env.run(&["pipeline-report", "proj"]);
    plain.expect(0);
    assert!(!plain.stdout.contains("load_orders"));
    let with_jobs = env.run(&["pipeline-report", "proj", "--job-sql", &jobs]);
    with_jobs.expect(0);
    assert!(
        with_jobs.stdout.contains("load_orders"),
        "the job step is a model"
    );
    assert!(
        with_jobs.stdout.contains("landing.orders_feed"),
        "lineage continues into the job"
    );
    let bad = env.run(&["pipeline-report", "proj", "--job-sql", "missing-folder"]);
    bad.expect(2);
    assert!(bad.stderr.contains("--job-sql"), "{}", bad.stderr);

    env.write(
        "dash.sql",
        "SELECT status, total FROM p.analytics.order_totals\n",
    );
    env.write(
        "boundary.yml",
        "producers:\n  - table: p.raw.orders\n    by: {kind: scheduled_query, id: \"1234\"}\n    sql_unavailable: not exported\nconsumers:\n  - {name: weekly_dashboard, kind: dashboard, sql: dash.sql}\n",
    );
    let report = env.run(&["pipeline-report", "proj", "--boundary", "boundary.yml"]);
    report.expect(0);
    let boundary = &report.json()["boundary"];
    assert_eq!(
        boundary["consumers"][0]["reads"],
        json!(["p.analytics.order_totals"])
    );
    assert_eq!(boundary["producers"][0]["by"]["id"], "1234");
    let assess = env.run(&[
        "pipeline-report",
        "proj",
        "--boundary",
        "boundary.yml",
        "--assess",
        "drop_column",
        "--target",
        "p.analytics.order_totals.total",
    ]);
    assess.expect(0);
    assert_eq!(
        assess.json()["boundary"]["readers"][0]["consumer"],
        "weekly_dashboard"
    );
    env.write(
        "bad-boundary.yml",
        "producers:\n  - table: p.analytics.order_totals\n",
    );
    env.run(&["pipeline-report", "proj", "--boundary", "bad-boundary.yml"])
        .expect(2);
    // the billed view lookup goes only with the opt-in schema lookup
    env.run(&["pipeline-report", "proj", "--fetch-views-billed"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- mcp

fn initialize() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
           "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "1"}}})
}

fn call(id: u64, tool: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": arguments}})
}

fn answer(reply: &Value) -> Value {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no answer text: {reply}"));
    serde_json::from_str(text).unwrap()
}

#[test]
fn mcp_boundary_traces_outside_producers_and_lists_consumers() {
    let env = Env::new();
    env.project("proj");
    env.write("schema.json", &json!({"p.raw.orders": {"id": "INT64", "amount": "FLOAT64", "status": "STRING"}, "p.landing.orders_feed": {"id": "INT64"}}).to_string());
    env.write(
        "proj/definitions/orders_feed.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"landing\", name: \"orders_feed\", columns: { id: \"key\" } }\n",
    );
    env.write(
        "load_orders.sql",
        "SELECT feed.id FROM p.landing.orders_feed AS feed\n",
    );
    env.write("load_feed.sql", "SELECT 7 AS id\n");
    env.write("dash.sql", "SELECT total FROM p.analytics.order_totals\n");
    env.write(
        "boundary.yml",
        "\
producers:
  - table: p.raw.orders
    by: {kind: scheduled_query, id: load_orders}
    sql: load_orders.sql
  - table: p.landing.orders_feed
    by: {kind: scheduled_query, id: load_feed}
    sql: load_feed.sql
consumers:
  - {name: weekly_dashboard, kind: dashboard, sql: dash.sql}
",
    );
    let (replies, run) = mcp_session(
        &env,
        &[
            "mcp",
            "proj",
            "--offline",
            "--warm-wait",
            "30",
            "--source-schema",
            "schema.json",
            "--boundary",
            "boundary.yml",
        ],
        &[
            initialize(),
            call(2, "describe_table", json!({"table": "p.raw.orders"})),
            call(
                3,
                "trace_column",
                json!({"table": "p.raw.orders", "column": "id"}),
            ),
            call(
                4,
                "impact",
                json!({"table": "p.analytics.order_totals", "column": "total"}),
            ),
            call(
                5,
                "impact",
                json!({"table": "p.landing.orders_feed", "column": "id"}),
            ),
        ],
    );
    run.expect(0);
    let table = answer(&replies[1]);
    assert_eq!(
        table["built_outside_the_project"],
        "scheduled_query load_orders"
    );
    let trace = answer(&replies[2]);
    assert_eq!(trace["counts"]["built_outside_the_project"], 2, "{trace}");
    assert_eq!(
        trace["outside_the_project"][1]["built_by"],
        "scheduled_query load_feed"
    );
    let impact = answer(&replies[3]);
    assert_eq!(impact["counts"]["outside_readers"], 1, "{impact}");
    assert_eq!(
        impact["readers_outside_project"][0]["name"],
        "weekly_dashboard"
    );
    assert!(impact["safe_to_delete"]
        .as_str()
        .unwrap()
        .starts_with("unknown"));
    let producer_impact = answer(&replies[4]);
    assert_eq!(
        producer_impact["counts"]["outside_readers"], 1,
        "{producer_impact}"
    );
    assert_eq!(
        producer_impact["readers_outside_project"][0]["name"],
        "scheduled_query load_orders"
    );

    env.run(&["mcp", "proj", "--offline", "--boundary", "missing.yml"])
        .expect(2);
}

#[test]
fn mcp_serves_job_sql_the_asset_index_rules_and_reconcile_results() {
    let env = Env::new();
    env.project("proj");
    let jobs = jobs(&env);
    let index = env.path("assets.json").display().to_string();
    env.run(&[
        "assets", "--index", &index, "ingest", "dataform", "proj", "--no-git",
    ])
    .expect(0);
    env.write("rules.yml", "rules:\n  - name: half_unit_rounding\n    predicate: \"ABS(l.amount - r.amount) <= 0.5\"\n    columns: [amount]\n    verified_at: \"2026-11-01\"\n    verified_count: 1\n");
    let (left, right) = env.order_files();
    let saved = env.run(&[
        "reconcile",
        "--left",
        "l",
        "--right",
        "r",
        "--key",
        "id",
        "-o",
        "result.json",
        "--file",
        &format!("l={}", left.display()),
        "--file",
        &format!("r={}", right.display()),
    ]);
    saved.expect(3);
    let cache = env.path("mcp-cache").display().to_string();
    let (answers, run) = mcp_session(
        &env,
        &[
            "mcp",
            "proj",
            "--offline",
            "--no-cache",
            "--cache-dir",
            &cache,
            "--job-sql",
            &jobs,
            "--asset-index",
            &index,
            "--principals",
            "hide",
            "--rules",
            "rules.yml",
            "--reconcile-results",
            "result.json",
        ],
        &[
            initialize(),
            call(
                2,
                "trace_column",
                json!({"table": "p.raw.orders", "column": "amount"}),
            ),
            call(3, "writers", json!({"table": "p.analytics.order_totals"})),
            call(4, "rules_list", json!({})),
            call(5, "reconcile_summary", json!({})),
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/list"}),
        ],
    );
    run.expect(0);
    let trace = answer(&answers[1]);
    assert!(
        trace["answer"]
            .as_str()
            .unwrap()
            .contains("scheduled job load_orders"),
        "{trace}"
    );
    assert_eq!(answer(&answers[2])["counts"]["code_writers"], 1);
    assert!(answer(&answers[3])
        .to_string()
        .contains("half_unit_rounding"));
    assert!(
        answer(&answers[4]).to_string().contains("unexplained"),
        "{}",
        answers[4]
    );
    assert_eq!(answers[5]["result"]["tools"].as_array().unwrap().len(), 24);
    // --no-cache: nothing is saved for the next start
    assert!(
        !env.path("mcp-cache").exists() || env.snapshot("mcp-cache").is_empty(),
        "--no-cache writes no analysed index"
    );

    // with only the asset index, the asset questions still answer
    let (answers, run) = mcp_session(
        &env,
        &["mcp", "--offline", "--asset-index", &index],
        &[
            initialize(),
            call(2, "writers", json!({"table": "order_totals"})),
        ],
    );
    run.expect(0);
    assert_eq!(answer(&answers[1])["counts"]["code_writers"], 1);

    // bad inputs fail at start
    env.run(&["mcp", "--job-sql", &jobs, "--offline"]).expect(2);
    env.run(&["mcp", "proj", "--job-sql", "missing", "--offline"])
        .expect(2);
    env.run(&["mcp", "proj", "--asset-index", "missing.json", "--offline"])
        .expect(2);
    env.run(&["mcp", "proj", "--rules", "missing.yml", "--offline"])
        .expect(2);
    env.run(&[
        "mcp",
        "proj",
        "--reconcile-results",
        "missing.json",
        "--offline",
    ])
    .expect(2);
    env.run(&["mcp", "proj", "--principals", "everyone", "--offline"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- ui --job-sql

#[test]
fn ui_loads_job_sql_beside_the_project() {
    let env = Env::new();
    env.project("proj");
    let jobs = jobs(&env);
    let needs = env.run(&["ui", "--job-sql", &jobs, "--no-browser", "--offline"]);
    needs.expect(2);
    assert!(
        needs.stderr.contains("--job-sql needs --project"),
        "{}",
        needs.stderr
    );
    env.run(&[
        "ui",
        "--project",
        "proj",
        "--job-sql",
        "missing",
        "--no-browser",
        "--offline",
    ])
    .expect(2);

    let home = env.path("ui-home");
    let mut child = env
        .command(&[
            "ui",
            "--port",
            "0",
            "--print-port",
            "--no-browser",
            "--exit-on-stdin-close",
            "--offline",
            "--home",
            home.to_str().unwrap(),
            "--project",
            "proj",
            "--job-sql",
            &jobs,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kumosql ui");
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert!(first.starts_with("PORT "), "{first:?}");
    drop(child.stdin.take());
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("the UI did not stop after its stdin closed");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0));
    assert!(
        !env.path("jobs/ui.log").exists(),
        "nothing is written beside the jobs"
    );
}
