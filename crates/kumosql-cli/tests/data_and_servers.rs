//! End-to-end tests of the data commands (profile-table, reconcile, rules) and the servers (mcp,
//! profile-mcp, ui, smoke). Everything runs offline: local files go through the pure-Rust
//! evaluator, and every BigQuery path is checked to refuse without an explicit `--project`.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{mcp_session, Env};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------------- profile-table

#[test]
fn profile_table_profiles_local_files_and_saves_them_for_agents() {
    let env = Env::new();
    let (left, _) = env.order_files();
    let run = env.run(&[
        "profile-table",
        "--file",
        left.to_str().unwrap(),
        "--name",
        "orders",
    ]);
    run.expect(0);
    assert!(
        run.stdout.starts_with("# Data profile: left"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("| id | INT64 |"));
    let saved = env.home.join("data-profiles").join("orders.json");
    assert!(saved.is_file(), "saved under KUMOSQL_HOME: {}", run.stderr);
    assert!(run.stderr.contains("saved:"));

    let json = env.run(&[
        "profile-table",
        "--file",
        left.to_str().unwrap(),
        "--format",
        "json",
        "--no-save",
        "--columns",
        "id,amount",
        "-o",
        "profile.json",
    ]);
    json.expect(0);
    let value = json.json();
    assert_eq!(value["row_count"], 3);
    assert_eq!(value["columns"].as_array().unwrap().len(), 2);
    assert_eq!(env.read("profile.json"), json.stdout);

    let plan = env.run(&[
        "profile-table",
        "--file",
        left.to_str().unwrap(),
        "--dry-run",
    ]);
    plan.expect(0);
    assert!(plan.stdout.starts_with("-- query 1 of"));
    assert!(plan.stdout.contains("nothing was run"));
}

#[test]
fn profile_table_never_reaches_bigquery_without_a_project() {
    let env = Env::new();
    let run = env.run(&["profile-table", "proj.dataset.table"]);
    run.expect(2);
    assert!(run.stderr.contains("--project"), "{}", run.stderr);
    env.run(&["profile-table"]).expect(2);
    env.run(&["profile-table", "--file", "missing.csv"])
        .expect(2);
    let bad = env.write("data.parquet", "x");
    env.run(&["profile-table", "--file", bad.to_str().unwrap()])
        .expect(2);
}

// ---------------------------------------------------------------------------------- reconcile / rules

fn sides(env: &Env) -> Vec<String> {
    let (left, right) = env.order_files();
    vec![
        "--file".into(),
        format!("l={}", left.display()),
        "--file".into(),
        format!("r={}", right.display()),
        "--left".into(),
        "l".into(),
        "--right".into(),
        "r".into(),
        "--key".into(),
        "id".into(),
    ]
}

fn with<'a>(head: &[&'a str], rest: &'a [String]) -> Vec<&'a str> {
    head.iter()
        .copied()
        .chain(rest.iter().map(String::as_str))
        .collect()
}

const RULES: &str = "rules:\n  - name: half_unit_rounding\n    predicate: \"ABS(l.amount - r.amount) <= 0.5\"\n    columns: [amount]\n    verified_at: \"2026-11-01\"\n    verified_count: 1\n";

#[test]
fn reconcile_compares_local_tables_by_key() {
    let env = Env::new();
    let sides = sides(&env);
    let run = env.run(&with(&["reconcile"], &sides));
    run.expect(3);
    let value = run.json();
    assert_eq!(value["ok"], false);
    assert_eq!(value["unexplained_rows"], 1);
    assert_eq!(value["column_mismatches"]["amount"], 1);
    assert_eq!(value["dialect"], "local");

    env.write("rules.yml", RULES);
    let explained = env.run(&with(
        &["reconcile", "--rules", "rules.yml", "-o", "result.json"],
        &sides,
    ));
    explained.expect(0);
    assert_eq!(explained.json()["explained_rows"], 1);
    assert_eq!(env.read("result.json"), explained.stdout);

    let ignored = env.run(&with(&["reconcile", "--ignore", "amount"], &sides));
    ignored.expect(0);

    let sql = env.run(&with(&["reconcile", "--sql-only"], &sides));
    sql.expect(0);
    assert!(sql.stdout.contains("FULL OUTER JOIN"));
    let dry = env.run(&with(&["reconcile", "--dry-run"], &sides));
    dry.expect(0);
    assert!(dry.stdout.contains("local evaluator: nothing was run"));
}

#[test]
fn reconcile_never_reaches_bigquery_without_a_project() {
    let env = Env::new();
    let run = env.run(&[
        "reconcile",
        "--left",
        "p.d.a",
        "--right",
        "p.d.b",
        "--key",
        "id",
    ]);
    run.expect(2);
    assert!(run.stderr.contains("--project"), "{}", run.stderr);
    // a side that is not a read-only query is refused before anything runs
    let sides = sides(&env);
    let mut args = with(&["reconcile"], &sides);
    let position = args.iter().position(|a| *a == "--left").unwrap();
    args[position + 1] = "SELECT 1; DROP TABLE x";
    env.run(&args).expect(2);
}

#[test]
fn a_byte_cap_of_zero_or_less_is_refused_by_every_data_command() {
    // KumoSQL #971: refused when the command line is read, even for local files, so it never
    // reaches BigQuery (no --project is needed to see it)
    let env = Env::new();
    let (left, _) = env.order_files();
    let left = left.to_str().unwrap();
    let sides = sides(&env);
    for bad in ["0", "-1", "-100"] {
        for args in [
            vec![
                "profile-table",
                "proj.ds.orders",
                "--project",
                "bill-proj",
                "--max-bytes",
                bad,
                "--no-save",
            ],
            vec![
                "profile-table",
                "--file",
                left,
                "--max-bytes",
                bad,
                "--no-save",
            ],
            with(&["reconcile", "--max-bytes", bad], &sides),
            with(
                &["rules", "check", "--rules", "rules.yml", "--max-bytes", bad],
                &sides,
            ),
            vec![
                "key-check",
                "l",
                "--key",
                "id",
                "--file",
                &sides[1],
                "--max-bytes",
                bad,
            ],
        ] {
            let run = env.run(&args);
            run.expect(2);
            assert!(run.stderr.contains("above 0"), "{args:?}: {}", run.stderr);
        }
    }
    // a cap above 0 is taken as given
    env.run(&[
        "profile-table",
        "--file",
        left,
        "--max-bytes",
        "1",
        "--no-save",
    ])
    .expect(0);
}

#[test]
fn rules_list_and_check() {
    let env = Env::new();
    env.write("rules.yml", RULES);
    let listed = env.run(&["rules", "list", "--rules", "rules.yml"]);
    listed.expect(0);
    assert_eq!(listed.json()["count"], 1);

    let sides_args = sides(&env);
    let ok = env.run(&with(
        &["rules", "check", "--rules", "rules.yml"],
        &sides_args,
    ));
    ok.expect(0);
    assert_eq!(ok.json()["rules"][0]["status"], "ok");

    // on identical data the rule explains nothing any more: flagged, exit 3
    let (left, _) = env.order_files();
    let stale_args = vec![
        "--file".to_string(),
        format!("l={}", left.display()),
        "--file".into(),
        format!("r={}", left.display()),
        "--left".into(),
        "l".into(),
        "--right".into(),
        "r".into(),
        "--key".into(),
        "id".into(),
    ];
    let stale = env.run(&with(
        &["rules", "check", "--rules", "rules.yml"],
        &stale_args,
    ));
    stale.expect(3);
    assert_eq!(stale.json()["rules"][0]["status"], "flagged");

    env.write(
        "bad.yml",
        "rules:\n  - name: no_date\n    predicate: \"l.x = 1\"\n",
    );
    env.run(&["rules", "list", "--rules", "bad.yml"]).expect(2);
    env.run(&["rules", "list", "--rules", "missing.yml"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- mcp / profile-mcp

fn initialize() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
           "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "1"}}})
}

#[test]
fn mcp_server_answers_initialize_and_lists_its_tools() {
    let env = Env::new();
    env.project("proj");
    let cache = env.path("mcp-cache");
    let (answers, run) = mcp_session(
        &env,
        &[
            "mcp",
            "proj",
            "--offline",
            "--cache-dir",
            cache.to_str().unwrap(),
        ],
        &[
            initialize(),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "no/such/method"}),
        ],
    );
    run.expect(0);
    assert_eq!(
        answers.len(),
        3,
        "a notification gets no answer: {answers:?}"
    );
    assert_eq!(answers[0]["id"], 1);
    assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(answers[0]["result"]["capabilities"]["tools"].is_object());
    let tools: Vec<&str> = answers[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools.len(), 24, "{tools:?}");
    for name in [
        "describe_table",
        "trace_column",
        "impact",
        "list_tables",
        "check_query",
    ] {
        assert!(tools.contains(&name), "missing tool {name}: {tools:?}");
    }
    assert!(answers[2]["error"]["code"].is_number());
    // logs go to stderr only; the project folder is never written
    assert!(!env.path("proj/.kumosql").exists());

    env.run(&["mcp", "missing-project", "--offline"]).expect(2);
    env.run(&["mcp", "proj", "--assume-grain", "bad"]).expect(2);
}

#[test]
fn profile_mcp_serves_saved_profiles_as_resources() {
    let env = Env::new();
    let (left, _) = env.order_files();
    env.run(&[
        "profile-table",
        "--file",
        left.to_str().unwrap(),
        "--name",
        "orders",
    ])
    .expect(0);
    let (answers, run) = mcp_session(
        &env,
        &["profile-mcp"],
        &[
            initialize(),
            json!({"jsonrpc": "2.0", "id": 2, "method": "resources/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/read",
                   "params": {"uri": "kumosql://data-profile/orders/summary.md"}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "resources/read",
                   "params": {"uri": "kumosql://data-profile/orders/profile.json"}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"}),
        ],
    );
    run.expect(0);
    assert!(answers[0]["result"]["capabilities"]["resources"].is_object());
    assert!(
        answers[0]["result"]["capabilities"]["tools"].is_null(),
        "no tools"
    );
    let uris: Vec<&str> = answers[1]["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        [
            "kumosql://data-profile/orders/summary.md",
            "kumosql://data-profile/orders/profile.json"
        ]
    );
    let summary = answers[2]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    assert!(summary.starts_with("# Data profile:"));
    let profile: Value = serde_json::from_str(
        answers[3]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(profile["row_count"], 3);
    assert!(answers[4]["error"].is_object(), "profile-mcp has no tools");

    // an explicit folder with nothing in it lists nothing
    let empty = env.path("no-profiles");
    let (answers, _) = mcp_session(
        &env,
        &["profile-mcp", "--profiles", empty.to_str().unwrap()],
        &[json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list"})],
    );
    assert_eq!(answers[0]["result"]["resources"], json!([]));
}

// ---------------------------------------------------------------------------------- ui

fn http_get(port: u16, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the UI");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

#[test]
fn ui_binds_port_0_prints_it_and_stops_when_stdin_closes() {
    let env = Env::new();
    env.project("proj");
    let ui_home = env.path("ui-home");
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
            ui_home.to_str().unwrap(),
            "--project",
            "proj",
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
    let port: u16 = first
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("first line is not PORT <n>: {first:?}"))
        .parse()
        .unwrap();
    assert_ne!(port, 0);

    let page = http_get(port, "/");
    assert!(
        page.starts_with("HTTP/1.1 200"),
        "{}",
        &page[..page.len().min(200)]
    );
    assert!(page.contains("<html") || page.contains("<!doctype") || page.contains("<!DOCTYPE"));
    // the API needs the per-process session token
    let api = http_get(port, "/api/version");
    assert!(
        api.starts_with("HTTP/1.1 403"),
        "{}",
        &api[..api.len().min(200)]
    );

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
    assert!(ui_home.join("ui.log").is_file(), "the log lives in --home");
    assert!(
        !env.path("proj/ui.log").exists(),
        "nothing is written into the project"
    );
}

#[test]
fn ui_rejects_bad_arguments() {
    let env = Env::new();
    env.run(&["ui", "--port", "70000"]).expect(2);
    env.run(&["ui", "--jobs", "jobs.json", "--no-browser"])
        .expect(2);
    env.run(&["ui", "--branch", "main"]).expect(2);
}

// ---------------------------------------------------------------------------------- smoke

#[test]
fn smoke_passes_on_the_offline_fixture() {
    let env = Env::new();
    let work = env.path("smoke-work");
    let run = env.run(&[
        "smoke",
        "--work-dir",
        work.to_str().unwrap(),
        "--quiet",
        "--timeout",
        "300",
    ]);
    run.expect(0);
    assert!(run.stdout.contains("SMOKE TEST PASSED"), "{}", run.stdout);
    assert!(work.join("smoke-report.json").is_file());
    env.run(&["smoke", "--branch", "main"]).expect(2);
    env.run(&["smoke", "--second-start-limit", "NaN"]).expect(2);
}

#[test]
fn smoke_enforces_the_saved_project_restart_limit() {
    use kumosql_pipeline::git_repo::git;

    let env = Env::new();
    let repo = env.project("repo");
    let git = |args: &[&str]| git(args, Some(&repo), None).unwrap();
    git(&["init", "-qb", "smoke-fixture"]);
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "Add the smoke fixture",
    ]);

    let result = env.run(&[
        "smoke",
        "--repo",
        repo.to_str().unwrap(),
        "--branch",
        "smoke-fixture",
        "--work-dir",
        "smoke-restart",
        "--second-start-limit",
        "0.000000001",
        "--quiet",
    ]);
    result.expect(3);
    let report: Value = serde_json::from_str(&env.read("smoke-restart/smoke-report.json")).unwrap();
    let steps = report["steps"].as_array().unwrap();
    assert!(
        steps.iter().any(|step| {
            step["step"] == "second start shows the saved project" && step["ok"] == false
        }),
        "{report}"
    );
}
