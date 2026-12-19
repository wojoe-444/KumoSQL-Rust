//! The background build: `initialize` answers at once, calls wait or answer "index warming", the
//! saved index (outside the project) replays on the next start, and an edit rebuilds.

use super::common;

use std::sync::Arc;
use std::time::Duration;

use kumosql_mcp::{Gate, Options, Server, Session, Source};
use serde_json::{json, Value};

fn big_project(models: usize) -> common::Fixture {
    let f = common::fixture();
    for i in 0..models {
        let from = if i == 0 {
            "${ref(\"stg_orders\")}".to_string()
        } else {
            format!("${{ref(\"chain_{}\")}}", i - 1)
        };
        common::write(
            f.root(),
            &format!("definitions/chain/chain_{i}.sqlx"),
            &format!("config {{ type: \"view\" }}\nSELECT order_id, amount + {i} AS amount, status, customer_id, created_at FROM {from} WHERE amount > {i}\n"),
        );
    }
    f
}

fn rpc(server: &Server, message: Value) -> Value {
    serde_json::from_str(&server.handle_line(&message.to_string()).unwrap()).unwrap()
}

fn tool_text(server: &Server, id: u64, name: &str, arguments: Value) -> Value {
    let reply = rpc(
        server,
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
    );
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn session(f: &common::Fixture, warm_wait: Duration) -> Arc<Session> {
    let options = Options {
        warm_wait,
        ..common::options(f)
    };
    Session::new(common::settings(f, false), options)
}

#[test]
fn initialize_answers_at_once_and_calls_say_index_warming() {
    let f = big_project(150);
    let session = session(&f, Duration::ZERO);
    let server = Server::new(session.clone());
    session.start();
    let init = rpc(
        &server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "kumosql");
    let warming = tool_text(&server, 2, "list_tables", json!({}));
    assert_eq!(warming["index"]["state"], "warming", "{warming}");
    assert!(warming["answer"]
        .as_str()
        .unwrap()
        .starts_with("index warming, "));
    let percent = warming["index"]["percent"].as_u64().unwrap();
    assert!((1..100).contains(&percent));
    assert!(warming["index"]["ask_again_in_seconds"].as_u64().unwrap() >= 1);
    assert_eq!(warming["index"]["reason"], "after the server started");
    assert!(warming["next"][0]
        .as_str()
        .unwrap()
        .starts_with("Ask the same question again"));
    assert!(
        session.wait_ready(Duration::from_secs(120)),
        "the build finishes"
    );
    let ready = tool_text(&server, 3, "list_tables", json!({"count_only": true}));
    assert_eq!(ready["counts"]["models"], 159, "{ready}");
    assert!(ready.get("index").is_none());
}

#[test]
fn a_call_waits_for_the_index_within_warm_wait() {
    let f = common::fixture();
    let session = session(&f, Duration::from_secs(60));
    session.start();
    let server = Server::new(session.clone());
    let answer = tool_text(
        &server,
        1,
        "describe_table",
        json!({"table": "customer_totals"}),
    );
    assert_eq!(answer["grain"], json!(["customer_id"]), "{answer}");
}

#[test]
fn the_saved_index_replays_and_equals_a_cold_start() {
    let f = common::fixture();
    common::age_files(f.root());
    common::age_files(f.outside.path());
    let before = common::snapshot_tree(f.root());
    let questions = [
        ("describe_table", json!({"table": "customer_totals"})),
        (
            "trace_column",
            json!({"table": "region_totals", "column": "total"}),
        ),
        ("find_existing", json!({"expression": common::CASE_LADDER})),
        ("find_tables", json!({"need": "orders by region"})),
        ("list_tables", json!({})),
        ("impact", json!({"table": "stg_orders", "column": "status"})),
    ];
    let cold = session(&f, Duration::from_secs(60));
    cold.start();
    assert!(cold.wait_ready(Duration::from_secs(60)));
    let counters = cold.counters();
    assert_eq!(counters.builds, 1);
    assert!(!counters.last_pipeline_replayed);
    assert!(counters.last_cache_written);
    let cache = cold.cache_path().unwrap().to_path_buf();
    assert!(cache.is_file());
    assert!(
        !kumosql_mcp::cache::is_inside(&cache, f.root()),
        "the saved index is outside the project"
    );
    assert_eq!(
        std::fs::read_to_string(cache.parent().unwrap().join(".gitignore")).unwrap(),
        "*\n"
    );
    let cold_server = Server::new(cold.clone());
    let cold_answers: Vec<Value> = questions
        .iter()
        .enumerate()
        .map(|(i, (t, a))| tool_text(&cold_server, i as u64, t, a.clone()))
        .collect();

    let warm = session(&f, Duration::from_secs(60));
    warm.start();
    assert!(warm.wait_ready(Duration::from_secs(60)));
    let counters = warm.counters();
    assert!(counters.last_pipeline_replayed, "{counters:?}");
    assert!(
        counters.last_profiles_replayed
            && counters.last_roles_replayed
            && counters.last_expressions_replayed,
        "{counters:?}"
    );
    assert_eq!(
        counters.last_files_read, 0,
        "unchanged files are not read again: {counters:?}"
    );
    let warm_server = Server::new(warm.clone());
    let warm_answers: Vec<Value> = questions
        .iter()
        .enumerate()
        .map(|(i, (t, a))| tool_text(&warm_server, i as u64, t, a.clone()))
        .collect();
    assert_eq!(
        cold_answers, warm_answers,
        "a replayed index answers as a cold start does"
    );
    assert_eq!(
        common::snapshot_tree(f.root()),
        before,
        "nothing is written into the project"
    );

    // --no-cache neither reads nor writes it
    let none = Session::new(
        common::settings(&f, false),
        Options {
            no_cache: true,
            ..common::options(&f)
        },
    );
    none.start();
    assert!(none.wait_ready(Duration::from_secs(60)));
    assert!(!none.counters().last_pipeline_replayed && none.cache_path().is_none());
}

#[test]
fn an_edit_rebuilds_the_index_and_a_touch_does_not() {
    let f = common::fixture();
    let session = session(&f, Duration::from_secs(60));
    session.start();
    assert!(session.wait_ready(Duration::from_secs(60)));
    let server = Server::new(session.clone());
    let file = f.root().join("definitions/marts/customer_totals.sqlx");
    let original = std::fs::read_to_string(&file).unwrap();
    // re-saving the same text changes the time, not the content: nothing is rebuilt
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, &original).unwrap();
    let same = tool_text(
        &server,
        1,
        "describe_table",
        json!({"table": "customer_totals"}),
    );
    assert_eq!(same["counts"]["columns"], 3);
    assert_eq!(session.counters().builds, 1);
    // an edit is found on the next call and rebuilt before it is answered
    std::fs::write(
        &file,
        original.replace(
            "SUM(amount) AS total",
            "SUM(amount) AS total, MAX(amount) AS biggest",
        ),
    )
    .unwrap();
    let edited = tool_text(
        &server,
        2,
        "describe_table",
        json!({"table": "customer_totals"}),
    );
    assert_eq!(edited["counts"]["columns"], 4, "{edited}");
    assert_eq!(session.counters().builds, 2);
    // a new file is an edit too
    common::write(
        f.root(),
        "definitions/marts/extra.sqlx",
        "config { type: \"view\" }\nSELECT region FROM ${ref(\"orders_enriched\")}\n",
    );
    let listed = tool_text(&server, 3, "list_tables", json!({"count_only": true}));
    assert_eq!(listed["counts"]["models"], 10, "{listed}");
}

#[test]
fn a_rebuild_after_an_edit_is_reported_as_warming() {
    let f = big_project(120);
    let session = session(&f, Duration::ZERO);
    session.start();
    assert!(session.wait_ready(Duration::from_secs(120)));
    let file = f.root().join("definitions/chain/chain_0.sqlx");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("WHERE amount > 0", "WHERE amount > 1")).unwrap();
    match session.before_call() {
        Gate::Answer(body, failed) => {
            let body = common::j(&body);
            assert!(!failed);
            assert_eq!(
                body["index"]["reason"], "after an edit to the project",
                "{body}"
            );
        }
        Gate::Ready(_) => panic!("an edit must not be answered from the old index"),
    }
    assert!(session.wait_ready(Duration::from_secs(120)));
}

#[test]
fn a_project_that_cannot_load_answers_with_the_reason() {
    let f = common::fixture();
    let broken = f.outside.path().join("graph.json");
    std::fs::write(&broken, "{ this is not json").unwrap();
    let options = Options {
        source: Some(Source::Compiled(broken)),
        cache_dir: Some(f.cache()),
        ..Options::default()
    };
    let session = Session::new(common::settings(&f, false), options);
    session.start();
    assert!(!session.wait_ready(Duration::from_secs(30)));
    let server = Server::new(session);
    let reply = rpc(
        &server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_tables"}}),
    );
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("compiled graph"),
        "{reply}"
    );
}

#[test]
fn a_cache_folder_inside_the_project_is_never_used() {
    let f = common::fixture();
    let inside = f.root().join(".kumosql-cache");
    let options = Options {
        cache_dir: Some(inside.clone()),
        ..common::options(&f)
    };
    let session = Session::new(common::settings(&f, false), options);
    let path = session.cache_path().unwrap().to_path_buf();
    assert!(
        !kumosql_mcp::cache::is_inside(&path, f.root()),
        "{}",
        path.display()
    );
    session.start();
    assert!(session.wait_ready(Duration::from_secs(60)));
    assert!(!inside.exists());
}

#[test]
fn every_tool_leaves_the_project_folder_untouched() {
    let f = common::fixture();
    let before = common::snapshot_tree(f.root());
    let session = Session::new(common::settings(&f, true), common::options(&f));
    session.start();
    let server = Server::new(session.clone());
    let calls = [
        ("describe_table", json!({"table": "stg_orders"})),
        (
            "trace_column",
            json!({"table": "orders_enriched", "column": "region"}),
        ),
        ("impact", json!({"table": "stg_customers"})),
        ("find_existing", json!({"table": "orders_enriched"})),
        ("find_tables", json!({"need": "customers"})),
        (
            "compare_queries",
            json!({"left": "SELECT 1 AS a", "right": "SELECT 1 AS a"}),
        ),
        (
            "check_query",
            json!({"sql": "SELECT * FROM ${ref(\"orders_enriched\")}"}),
        ),
        (
            "profile_table",
            json!({"table": "orders", "file": "data/orders.csv"}),
        ),
        ("profile_table", json!({"table": "orders_enriched"})),
        ("list_tables", json!({"sort": "readers"})),
        ("clean_query", json!({"table": "region_totals"})),
        ("project_checks", json!({})),
        (
            "join_profile",
            json!({"left": "o", "right": "c", "keys": "customer_id=id", "left_file": "data/orders.csv", "right_file": "data/customers.csv"}),
        ),
        (
            "rows_filtered",
            json!({"table": "region_totals", "column": "total", "predicate": "region = 'EU'"}),
        ),
        ("deployed_status", json!({"table": "stg_orders"})),
    ];
    for (i, (name, args)) in calls.iter().enumerate() {
        let answer = tool_text(&server, i as u64, name, args.clone());
        assert!(answer.get("error").is_none(), "{name}: {answer}");
    }
    assert_eq!(common::snapshot_tree(f.root()), before);
}
