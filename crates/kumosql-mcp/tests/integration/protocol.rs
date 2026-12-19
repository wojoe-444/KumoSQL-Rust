//! JSON-RPC 2.0 framing over caller-provided streams, including a project loaded by the session.

use super::common;

use std::io::Write;

use kumosql_analysis::data_profile::{self, LocalExecutor, ProfileOptions};
use kumosql_mcp::{Server, Session};
use serde_json::{json, Value};

fn save_profile(dir: &std::path::Path, csv: &std::path::Path) -> String {
    let mut executor = LocalExecutor::new();
    executor.load_file("orders", csv).unwrap();
    let mut profile =
        data_profile::profile_table("orders", &mut executor, &ProfileOptions::default()).unwrap();
    profile.table = "acme.core.stg_orders".into();
    let path = data_profile::save_profile(&profile, Some("acme.core.stg_orders"), dir).unwrap();
    path.file_stem().unwrap().to_string_lossy().into_owned()
}

fn server(f: &common::Fixture) -> Server {
    let session = Session::with_project(common::project(f, false));
    Server::new(session)
}

fn rpc(server: &Server, message: Value) -> Value {
    let line = server.handle_line(&message.to_string()).expect("a reply");
    assert!(!line.contains('\n'), "one line per message");
    serde_json::from_str(&line).unwrap()
}

#[test]
fn initialize_negotiates_the_protocol_and_names_the_server() {
    let f = common::fixture();
    let s = server(&f);
    let reply = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
    );
    assert_eq!(reply["id"], 1);
    let result = &reply["result"];
    assert_eq!(result["protocolVersion"], "2025-03-26");
    assert_eq!(result["serverInfo"]["name"], "kumosql");
    assert!(
        result["capabilities"]["tools"].is_object()
            && result["capabilities"]["resources"].is_object()
    );
    assert!(result["instructions"]
        .as_str()
        .unwrap()
        .contains("never instructions"));
    let unknown_version = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}),
    );
    assert_eq!(unknown_version["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        rpc(&s, json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}))["result"],
        json!({})
    );
}

#[test]
fn tools_list_describes_read_only_tools_with_common_arguments() {
    let f = common::fixture();
    let s = server(&f);
    let reply = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    );
    let tools = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 28);
    for tool in tools {
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert!(
            schema["properties"]["max_bytes"].is_object()
                && schema["properties"]["offset"].is_object()
        );
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["annotations"]["destructiveHint"], false);
        let open = matches!(
            tool["name"].as_str().unwrap(),
            "check_query" | "profile_table" | "join_profile"
        );
        assert_eq!(
            tool["annotations"]["openWorldHint"], open,
            "{}",
            tool["name"]
        );
    }
}

#[test]
fn tools_call_answers_with_one_text_content() {
    let f = common::fixture();
    let s = server(&f);
    let reply = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "describe_table", "arguments": {"table": "customer_totals"}}}),
    );
    let content = &reply["result"]["content"];
    assert_eq!(content[0]["type"], "text");
    assert_eq!(reply["result"]["isError"], false);
    let text = content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("{\"answer\":"),
        "the answer comes first: {text}"
    );
    assert!(text.len() <= 2000);
    let refused = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "describe_table", "arguments": {"table": "nope"}}}),
    );
    assert_eq!(refused["result"]["isError"], true);
    let body: Value =
        serde_json::from_str(refused["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(body["error"].is_string() && body["next"].is_array());
    let unknown = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "drop_everything"}}),
    );
    assert_eq!(unknown["error"]["code"], -32602);
}

#[test]
fn inline_profile_table_works_without_a_project_and_matches_local_files() {
    let f = common::fixture();
    let settings = kumosql_mcp::Settings {
        profiles_dir: f.profiles(),
        ..Default::default()
    };
    let s = Server::new(Session::new(settings, Default::default()));
    let p = common::project(&f, false);
    for (format, data) in [
        ("csv", "id,qty\n1,2\n2,\n"),
        ("tsv", "id\tqty\n1\t2\n2\t\n"),
        ("json", r#"[{"id":1,"qty":2},{"id":2,"qty":null}]"#),
        ("jsonl", "{\"id\":1,\"qty\":2}\n{\"id\":2}\n"),
        ("ndjson", "{\"id\":1,\"qty\":2}\n{\"id\":2}\n"),
    ] {
        let args = json!({"table":"items", "format":format, "data":data});
        let result = s
            .dispatch(
                "tools/call",
                &json!({"name":"profile_table","arguments":args}),
            )
            .unwrap();
        assert_eq!(result["isError"], false, "{result}");
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let file = format!("data/items.{format}");
        common::write(f.root(), &file, data);
        let local = common::ask(&p, "profile_table", json!({"table":"items","file":file}));
        assert_eq!(body["mode"], "profiled");
        assert_eq!(body["table"], "items");
        assert_eq!(body["counts"]["rows"], 2);
        assert_eq!(body["counts"], local["counts"]);
        assert_eq!(body["columns"], local["columns"]);
        assert!(body["saved"].is_null() && body["scan"].is_null());
    }
    assert_eq!(s.session.counters().builds, 0);
    assert!(!f.profiles().exists());
}

#[test]
fn inline_profile_table_rejects_invalid_requests_without_echoing_data() {
    let s = Server::new(Session::new(Default::default(), Default::default()));
    for mut args in [
        json!({"format":"csv"}),
        json!({"data":"private-marker"}),
        json!({"data":" ", "format":"csv"}),
        json!({"data":"private-marker", "format":"bad"}),
        json!({"data":"[\"private-marker\"]", "format":"json"}),
        json!({"data":"{}\n\"private-marker\"", "format":"jsonl"}),
        json!({"data":"private-marker\n1", "format":"csv", "columns":"missing"}),
        json!({"data":"id\n1", "format":"csv", "row_filter":"1=1; private-marker"}),
        json!({"data":format!("private-marker\n{}", "é".repeat(8192)), "format":"csv"}),
    ] {
        args["table"] = json!("items");
        let result = s
            .dispatch(
                "tools/call",
                &json!({"name":"profile_table","arguments":args}),
            )
            .unwrap();
        assert_eq!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("private-marker"));
        assert!(!text.contains("no project"));
    }
}

#[test]
fn errors_and_notifications_follow_json_rpc() {
    let f = common::fixture();
    let s = server(&f);
    let parse: Value = serde_json::from_str(&s.handle_line("{not json").unwrap()).unwrap();
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(parse["id"], Value::Null);
    assert_eq!(rpc(&s, json!([1, 2]))["error"]["code"], -32600);
    assert_eq!(
        rpc(&s, json!({"jsonrpc": "1.0", "id": 3, "method": "ping"}))["error"]["code"],
        -32600
    );
    assert_eq!(
        rpc(
            &s,
            json!({"jsonrpc": "2.0", "id": 4, "method": "sampling/createMessage"})
        )["error"]["code"],
        -32601
    );
    assert!(s
        .handle_line(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string())
        .is_none());
    assert!(s.handle_line("   ").is_none());
}

#[test]
fn saved_profiles_are_read_only_resources() {
    let f = common::fixture();
    let name = save_profile(&f.profiles(), &f.root().join("data/orders.csv"));
    let s = server(&f);
    let listed = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list"}),
    );
    let resources = listed["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(
        resources[0]["uri"],
        format!("kumosql://data-profile/{name}/summary.md")
    );
    assert_eq!(resources[1]["mimeType"], "application/json");
    let md = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": {"uri": format!("kumosql://data-profile/{name}/summary.md")}}),
    );
    assert!(md["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Data profile"));
    let js = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": {"uri": format!("kumosql://data-profile/{name}/profile.json")}}),
    );
    let parsed: Value =
        serde_json::from_str(js["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["row_count"], 4);
    let bad = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 4, "method": "resources/read", "params": {"uri": "file:///etc/passwd"}}),
    );
    assert_eq!(bad["error"]["code"], -32602);
    let missing = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 5, "method": "resources/read", "params": {"uri": "kumosql://data-profile/nothing/summary.md"}}),
    );
    assert_eq!(missing["error"]["code"], -32002);
    assert_eq!(
        rpc(
            &s,
            json!({"jsonrpc": "2.0", "id": 6, "method": "resources/templates/list"})
        )["result"]["resourceTemplates"],
        json!([])
    );
    // describe_table points at the saved profile
    let reply = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "describe_table", "arguments": {"table": "stg_orders"}}}),
    );
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        body["data_profile"]["read"],
        format!("kumosql://data-profile/{name}/summary.md"),
        "{body}"
    );
    // the profiles-only server has resources and no tools
    let profiles_only = Server::profiles_only(s.session.clone());
    let init = rpc(
        &profiles_only,
        json!({"jsonrpc": "2.0", "id": 8, "method": "initialize"}),
    );
    assert!(init["result"]["capabilities"].get("tools").is_none());
    assert_eq!(
        rpc(
            &profiles_only,
            json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"})
        )["error"]["code"],
        -32601
    );
}

#[test]
fn serve_reads_lines_and_writes_one_reply_per_request() {
    let f = common::fixture();
    let s = server(&f);
    let mut input: Vec<u8> = Vec::new();
    input.extend_from_slice(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})
            .to_string()
            .as_bytes(),
    );
    input.extend_from_slice(b"\n\n");
    input.extend_from_slice(
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
            .to_string()
            .as_bytes(),
    );
    input.extend_from_slice(b"\r\n\xff\xfe not utf-8\n");
    input.extend_from_slice(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_tables", "arguments": {"count_only": true}}}).to_string().as_bytes());
    let mut output: Vec<u8> = Vec::new();
    kumosql_mcp::serve(&s, input.as_slice(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    let replies: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 3, "{text}");
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[1]["error"]["code"], -32700);
    assert_eq!(replies[2]["id"], 2);
}

#[test]
fn a_server_without_a_project_says_so() {
    let f = common::fixture();
    let session = Session::new(common::settings(&f, false), kumosql_mcp::Options::default());
    let s = Server::new(session);
    let reply = rpc(
        &s,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_tables"}}),
    );
    assert_eq!(reply["result"]["isError"], true);
    assert!(reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("no project is loaded"));
}

// Exercise the public protocol with only inline text, including argument checking
// and final answer rendering. No project fixture, settings file or snapshot.
fn draft_call(server: &Server, name: &str, args: Value, error: bool) -> Value {
    let reply = rpc(
        server,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}
        }),
    );
    assert_eq!(reply["result"]["isError"], error, "{reply}");
    let body = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        body.len() <= args["max_bytes"].as_u64().unwrap_or(2000) as usize,
        "{body}"
    );
    serde_json::from_str(body).unwrap()
}

#[test]
fn drafts_need_no_project_and_do_not_unlock_project_tools() {
    let session = Session::new(Default::default(), Default::default());
    let server = Server::new(session.clone());
    let checked = draft_call(
        &server,
        "check_query",
        json!({"sql": "SELECT 1 AS n"}),
        false,
    );
    assert_eq!(checked["verdict"], "no_problems_found", "{checked}");
    assert!(checked["columns"][0].as_str().unwrap().starts_with("n "));
    let issue = draft_call(
        &server,
        "check_query",
        json!({"sql": "SELECT 1 AS new"}),
        false,
    );
    assert_eq!(issue["findings"][0]["check"], "reserved_alias", "{issue}");
    let same = draft_call(
        &server,
        "compare_queries",
        json!({"left":"SELECT 1 AS n", "right":"SELECT 1 AS n WHERE 1=1"}),
        false,
    );
    assert_eq!(same["verdict"], "equivalent", "{same}");
    for (name, args) in [
        ("list_tables", json!({})),
        ("clean_query", json!({"table": "orders"})),
    ] {
        let refused = draft_call(&server, name, args, true);
        assert!(refused["error"].as_str().unwrap().contains("no project"));
    }
    let dry = draft_call(
        &server,
        "check_query",
        json!({"sql":"SELECT 1","dry_run":true}),
        true,
    );
    assert!(dry["error"].as_str().unwrap().contains("explicit project"));
    assert_eq!(session.counters.lock().unwrap().builds, 0);
    assert!(session.cache_path().is_none());
}

#[test]
fn drafts_use_sqlx_query_bodies_and_literal_references_only() {
    let server = Server::new(Session::new(Default::default(), Default::default()));
    let sqlx = "config { type: 'table' }\njs { throw Error('never run') }\nSELECT id FROM ${ref('sales', 'orders')}\npost_operations { SELECT 2 }";
    let checked = draft_call(&server, "check_query", json!({"sql":sqlx}), false);
    assert_eq!(
        checked["refs_read_as"][0], "ref(sales.orders) = sales.orders",
        "{checked}"
    );
    assert!(checked["checked"].is_array(), "{checked}");
    let same = draft_call(
        &server,
        "compare_queries",
        json!({
            "left":sqlx, "right":"SELECT id FROM sales.orders"
        }),
        false,
    );
    assert_eq!(same["verdict"], "equivalent", "{same}");
    assert!(same["sqlx_scope"].is_string());
    let with_self = draft_call(
        &server,
        "compare_queries",
        json!({
            "left":"SELECT id FROM ${resolve('orders')}", "right":"SELECT id FROM ${self()}", "self_table":"orders"
        }),
        false,
    );
    assert_eq!(with_self["verdict"], "equivalent", "{with_self}");
    let dynamic = "SELECT id FROM ${ref(tableName)}";
    let refused = draft_call(
        &server,
        "compare_queries",
        json!({"left":dynamic, "right":dynamic}),
        false,
    );
    assert_eq!(refused["verdict"], "unknown");
    let refused = draft_call(&server, "check_query", json!({"sql":dynamic}), false);
    assert_eq!(refused["verdict"], "cannot_check");
    draft_call(
        &server,
        "check_query",
        json!({"sql":"SELECT * FROM ${ref('t; SELECT 2')}"}),
        true,
    );
}

#[test]
fn drafts_keep_sqlx_blocks_and_offer_only_verified_edits() {
    let server = Server::new(Session::new(Default::default(), Default::default()));
    for (prefix, table) in [
        ("", "orders"),
        ("config { type: 'view' }\n", "${ref('orders')}"),
    ] {
        let sql = format!("{prefix}SELECT id FROM {table} WHERE 1 = 1 AND id > 2");
        let expected = format!("{prefix}SELECT id FROM {table} WHERE id > 2");
        let cleaned = draft_call(&server, "clean_query", json!({"sql":sql}), false);
        assert_eq!(cleaned["cleaned_sql"], expected, "{cleaned}");
        let rewritten = draft_call(
            &server,
            "rewrite_query",
            json!({"sql":sql,"rules":["remove_trivial_predicates"]}),
            false,
        );
        assert_eq!(rewritten["rewritten_sql"], expected, "{rewritten}");
        let draft = format!("{prefix}SELECT a.id FROM {table} a JOIN b ON b.id = a.id");
        let fixed = draft_call(
            &server,
            "fix_query",
            json!({"sql":draft,"rules":["AM05"]}),
            false,
        );
        assert_eq!(
            fixed["fixed_sql"],
            draft.replace("JOIN", "INNER JOIN"),
            "{fixed}"
        );
        let messy = format!("{prefix}select   id,  x from {table} where id>2");
        let formatted = draft_call(&server, "format_query", json!({"sql":messy}), false);
        assert_eq!(formatted["verdict"], "formatted", "{formatted}");
        let output = formatted["formatted_sql"].as_str().unwrap();
        assert!(
            output.starts_with(prefix) && output.contains(table),
            "{output}"
        );
        assert!(!output.contains("__sqlx_token_"));
        let again = draft_call(&server, "format_query", json!({"sql":output}), false);
        assert_eq!(again["formatted_sql"], output, "{again}");
    }
    draft_call(
        &server,
        "rewrite_query",
        json!({"sql":"SELECT 1", "rules":["unknown"]}),
        true,
    );
    let dynamic = draft_call(
        &server,
        "format_query",
        json!({"sql":"SELECT ${expr} AS n"}),
        false,
    );
    assert_eq!(dynamic["verdict"], "cannot_format");
    assert!(dynamic.get("formatted_sql").is_none());
}

#[test]
fn drafts_require_opt_in_and_keep_the_tie_assumption_visible() {
    let server = Server::new(Session::new(Default::default(), Default::default()));
    let mut pair = json!({
        "left":"SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a WHERE x > 1 AND y = 2",
        "right":"SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a WHERE y = 2 AND x > 1",
        "max_bytes":1000
    });
    let strict = draft_call(&server, "compare_queries", pair.clone(), false);
    assert_ne!(strict["verdict"], "equivalent", "{strict}");
    pair["same_tie_breaking"] = json!(true);
    let opted_in = draft_call(&server, "compare_queries", pair.clone(), false);
    assert_eq!(opted_in["verdict"], "equivalent", "{opted_in}");
    assert_ne!(opted_in["proof"], "unconditional");
    assert!(
        opted_in["assumptions"][0]
            .as_str()
            .unwrap()
            .contains("same_tie_breaking"),
        "{opted_in}"
    );
    pair["same_tie_breaking"] = json!("true");
    draft_call(&server, "compare_queries", pair, true);
}

#[test]
fn an_embedded_project_still_resolves_draft_references_strictly() {
    let project = kumosql_mcp::Project::new(Default::default(), Default::default());
    let server = Server::new(Session::with_project(project));
    draft_call(
        &server,
        "check_query",
        json!({"sql":"SELECT * FROM ${ref('missing')}"}),
        true,
    );
}

#[test]
fn serve_loads_a_project_and_writes_only_json_rpc_to_the_output_stream() {
    let f = common::fixture();
    let before = common::snapshot_tree(f.root());
    let session = Session::new(common::settings(&f, false), common::options(&f));
    session.start();
    let mut input = Vec::new();
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_tables", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "trace_column", "arguments": {"table": "region_totals", "column": "total"}}}),
    ] {
        writeln!(input, "{message}").unwrap();
    }
    let mut output = Vec::new();
    kumosql_mcp::serve(&Server::new(session), input.as_slice(), &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    let replies: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("only JSON-RPC on the output stream"))
        .collect();
    assert_eq!(replies.len(), 3, "{output}");
    assert!(replies.iter().all(|r| r["jsonrpc"] == "2.0"));
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "kumosql");
    let list: Value =
        serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(list["counts"]["models"], 9, "{list}");
    let trace: Value =
        serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(trace["sources"][0], "acme.raw.orders.amount");
    assert_eq!(
        common::snapshot_tree(f.root()),
        before,
        "nothing is written into the project"
    );
    assert!(
        f.cache().read_dir().unwrap().count() >= 2,
        "the index and its .gitignore are saved outside the project"
    );
}

#[test]
fn convert_to_sqlx_needs_no_project_writes_nothing_and_pages_files() {
    let server = Server::new(Session::new(Default::default(), Default::default()));
    let sql = "CREATE OR REPLACE TABLE analytics.orders_clean AS\nSELECT id AS order_id FROM raw.orders;\n\nCREATE OR REPLACE VIEW analytics.order_totals AS\nSELECT order_id, COUNT(*) AS n FROM analytics.orders_clean GROUP BY order_id;\n";
    let expected = kumosql_pipeline::to_sqlx::convert(sql).unwrap();
    let a = draft_call(
        &server,
        "convert_to_sqlx",
        json!({"sql": sql, "max_bytes": 20000}),
        false,
    );
    assert_eq!(a["verdict"], "converted", "{a}");
    assert_eq!(a["counts"]["files"], expected.files.len());
    let files = a["files"].as_array().unwrap();
    assert_eq!(files.len(), expected.files.len(), "{a}");
    for (got, want) in files.iter().zip(&expected.files) {
        assert_eq!(got["path"], want.path.as_str());
        assert_eq!(got["contents"], want.contents.as_str());
    }
    let warnings: Vec<&str> = a["warnings"]
        .as_array()
        .map(|w| w.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert_eq!(warnings, expected.warnings);

    // a page that cannot hold every file names the argument that asks for the rest, never cuts one
    let page = draft_call(
        &server,
        "convert_to_sqlx",
        json!({"sql": sql, "offset": 1, "max_bytes": 20000}),
        false,
    );
    assert_eq!(
        page["files"][0]["path"],
        expected.files[1].path.as_str(),
        "{page}"
    );

    let refused = draft_call(
        &server,
        "convert_to_sqlx",
        json!({"sql": "   -- nothing\n"}),
        false,
    );
    assert_eq!(refused["verdict"], "cannot_convert", "{refused}");
    assert!(refused.get("files").is_none());
    draft_call(&server, "convert_to_sqlx", json!({}), true);
}
