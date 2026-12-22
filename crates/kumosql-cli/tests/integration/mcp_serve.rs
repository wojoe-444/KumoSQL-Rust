//! `kumosql mcp serve` driven as an MCP client drives it: the real binary, one JSON-RPC message
//! per line on its stdin and stdout.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// A scratch folder with a small project, a KumoSQL data folder beside it and room for a cache.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-mcp-serve")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let scratch = Scratch(dir);
        scratch.write(
            "project/workflow_settings.yaml",
            "defaultProject: shop\ndefaultDataset: mart\n",
        );
        scratch.write(
            "project/definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        );
        scratch.write(
            "project/definitions/sales.sqlx",
            "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS total FROM ${ref(\"orders\")} GROUP BY customer_id\n",
        );
        scratch.write(
            "project/definitions/top_sales.sqlx",
            "config { type: \"view\" }\nSELECT customer_id FROM ${ref(\"sales\")} WHERE total > 10\n",
        );
        scratch.write(
            "project/definitions/archive/old_sales.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS n\n",
        );
        scratch.write(
            "schema.sql",
            "CREATE TABLE shop.raw.orders (customer_id INT64, amount NUMERIC);\n",
        );
        scratch
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(&self.0)
            .args(["mcp", "serve"])
            .args(args)
            .env("KUMOSQL_HOME", self.0.join("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Every file under the scratch folder.
    fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap().map(Result::unwrap) {
                if entry.path().is_dir() {
                    walk(&entry.path(), root, out);
                } else {
                    let path = entry.path();
                    let relative = path.strip_prefix(root).unwrap();
                    out.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.0, &self.0, &mut out);
        out.sort();
        out
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Client {
    server: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn start(scratch: &Scratch, args: &[&str]) -> Client {
        let mut server = scratch.command(args).spawn().expect("the server starts");
        let input = server.stdin.take();
        let output = BufReader::new(server.stdout.take().unwrap());
        Client {
            server,
            input,
            output,
            next_id: 0,
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        writeln!(self.input.as_mut().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert_eq!(reply["id"], self.next_id);
        reply["result"].clone()
    }

    /// One tool answer, asked again while the project is still being analysed.
    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        for _ in 0..200 {
            let result = self.ask("tools/call", json!({"name": tool, "arguments": arguments}));
            let text = result["content"][0]["text"].as_str().unwrap();
            let answer: Value = serde_json::from_str(text).unwrap();
            if answer["index"]["state"] != "warming" {
                assert_eq!(result["isError"], false, "{tool}: {answer:#}");
                return answer;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("the project was never ready");
    }

    /// Close stdin: the server ends, and this is what it said on stderr.
    fn close(mut self) -> String {
        drop(self.input.take());
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "", "nothing but replies on stdout");
        let mut errors = String::new();
        let mut stderr = self.server.stderr.take().unwrap();
        stderr.read_to_string(&mut errors).unwrap();
        let status = self.server.wait().unwrap();
        assert_eq!(status.code(), Some(0), "{errors}");
        errors
    }
}

#[test]
fn an_agent_can_ask_about_a_project_and_nothing_is_written() {
    let scratch = Scratch::new("ask");
    let before = scratch.files();
    let mut client = Client::start(&scratch, &["project", "--schema", "schema.sql"]);
    let hello = client.ask(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
    );
    assert_eq!(hello["protocolVersion"], "2025-06-18");
    let tools = client.ask("tools/list", json!({}));
    assert_eq!(
        tools["tools"].as_array().unwrap().len(),
        kumosql_tools(),
        "every tool of the library is served"
    );

    let sales = client.call("describe_table", json!({"table": "sales"}));
    assert_eq!(sales["table"], "shop.mart.sales");
    let readers = client.call("readers", json!({"table": "sales"}));
    assert!(readers.to_string().contains("top_sales"), "{readers:#}");
    let named = client.call("references", json!({"name": "sales"}));
    assert!(named.to_string().contains("top_sales.sqlx"), "{named:#}");
    // the DDL of --schema reaches the types
    let checked = client.call(
        "check_query",
        json!({"sql": "SELECT amount FROM shop.raw.orders", "dry_run": true, "project": "p"}),
    );
    assert_eq!(checked["columns"][0], "amount NUMERIC", "{checked:#}");
    assert!(
        checked["unknown"]
            .to_string()
            .contains("no BigQuery connection"),
        "{checked:#}"
    );

    client.close();
    assert_eq!(scratch.files(), before, "no index, log or lock file");
}

/// The tools the server library has.
fn kumosql_tools() -> usize {
    kumosql_mcp::tools::all().len()
}

#[test]
fn an_edit_is_seen_without_a_restart() {
    let scratch = Scratch::new("edit");
    let mut client = Client::start(&scratch, &["project"]);
    client.call("describe_table", json!({"table": "sales"}));
    scratch.write(
        "project/definitions/new_model.sqlx",
        "config { type: \"table\" }\nSELECT customer_id FROM ${ref(\"sales\")}\n",
    );
    let added = client.call("describe_table", json!({"table": "new_model"}));
    assert_eq!(added["table"], "shop.mart.new_model");
    client.close();
}

#[test]
fn the_config_file_names_the_project_and_what_to_leave_out() {
    let scratch = Scratch::new("config");
    scratch.write(
        "kumosql.yaml",
        "project_dir: project\nschema: schema.sql\nignore:\n  - definitions/archive\n",
    );
    let mut client = Client::start(&scratch, &["--config", "kumosql.yaml"]);
    let listed = client.call("list_tables", json!({})).to_string();
    assert!(listed.contains("top_sales"), "{listed}");
    assert!(!listed.contains("old_sales"), "{listed}");
    client.close();
}

#[test]
fn a_compiled_graph_is_the_truth_for_its_folder() {
    let scratch = Scratch::new("compiled");
    scratch.write(
        "graph.json",
        r#"{"tables": [{"type": "table",
            "target": {"database": "shop", "schema": "mart", "name": "sales"},
            "fileName": "definitions/sales.sqlx",
            "query": "SELECT customer_id, COUNT(*) AS orders FROM `shop.raw.orders` GROUP BY customer_id",
            "dependencyTargets": [{"database": "shop", "schema": "raw", "name": "orders"}]}]}"#,
    );
    for args in [
        &["project", "--compiled", "graph.json"][..],
        &["graph.json"][..],
    ] {
        let mut client = Client::start(&scratch, args);
        let traced = client.call(
            "trace_column",
            json!({"table": "sales", "column": "orders"}),
        );
        assert!(traced.to_string().contains("COUNT(*)"), "{traced:#}");
        client.close();
    }
}

#[test]
fn the_index_is_saved_only_on_request_and_replayed() {
    let scratch = Scratch::new("cache");
    for expected in [
        "3 models analysed, 0 replayed",
        "0 models analysed, 3 replayed",
    ] {
        let mut client = Client::start(&scratch, &["project", "--cache-dir", "cache"]);
        client.call("describe_table", json!({"table": "sales"}));
        let errors = client.close();
        assert!(errors.contains(expected), "{errors}");
    }
    let saved: Vec<String> = scratch
        .files()
        .into_iter()
        .filter(|f| f.starts_with("cache/") && f.ends_with(".json"))
        .collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
}

/// The index `kumosql asset-index add` writes is the one the server answers from.
#[test]
fn a_saved_asset_index_answers_who_reads_a_table() {
    let scratch = Scratch::new("assets");
    scratch.write(
        "jobs/nightly.sql",
        "CREATE OR REPLACE TABLE `shop.mart.counts` AS SELECT COUNT(*) AS n FROM `shop.mart.sales`;\n",
    );
    let built = Command::new(BIN)
        .current_dir(&scratch.0)
        .args(["asset-index", "add", "--sql-jobs", "jobs", "--no-git"])
        .args(["--index", "assets.json"])
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let mut client = Client::start(&scratch, &["--no-config", "--asset-index", "assets.json"]);
    let readers = client.call("readers", json!({"table": "mart.sales"}));
    client.close();
    assert!(readers.to_string().contains("nightly"), "{readers:#}");
}

#[test]
fn without_a_project_it_answers_about_inline_sql_or_serves_profiles_only() {
    let scratch = Scratch::new("inline");
    let mut client = Client::start(&scratch, &["--no-config"]);
    let same = client.call(
        "compare_queries",
        json!({"left": "SELECT a FROM t WHERE TRUE", "right": "SELECT a FROM t"}),
    );
    assert_eq!(same["verdict"], "equivalent", "{same:#}");
    client.close();

    let mut profiles = Client::start(&scratch, &["--no-config", "--profiles-only"]);
    let tools = profiles.ask("tools/list", json!({}));
    assert_eq!(tools, Value::Null, "no tools: {tools}");
    let resources = profiles.ask("resources/list", json!({}));
    assert_eq!(resources["resources"], json!([]));
    profiles.close();
}

/// A refused start: exit status 2, a line on stderr and nothing on stdout, which an MCP client
/// reads as protocol messages.
#[test]
fn a_bad_start_never_touches_stdout() {
    let scratch = Scratch::new("refused");
    scratch.write("broken.yaml", "project_dir: [\n");
    for (args, says) in [
        (&["missing"][..], "does not exist"),
        (&["project", "--schema", "nope.sql"][..], "does not exist"),
        (
            &["project", "--boundary", "nope.yaml"][..],
            "does not exist",
        ),
        (&["project", "--docs", "schema.sql"][..], "is not a folder"),
        (&["project", "--assume-grain", "sales"][..], "TABLE=COLUMN"),
        (
            &["project", "--cache-dir", "project/cache"][..],
            "inside the project",
        ),
        (
            &["--no-config", "--compiled", "schema.sql"][..],
            "needs the project folder",
        ),
        (&["project", "--no-such-flag"][..], "unknown argument"),
        (&["--config", "broken.yaml"][..], "broken.yaml"),
    ] {
        let out = scratch.command(args).output().unwrap();
        let errors = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {errors}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(errors.contains(says), "{args:?}: {errors}");
    }
}

/// `kumosql mcp call` answers from the same tools without a server.
#[test]
fn mcp_call_asks_the_tools_that_need_no_server() {
    let scratch = Scratch::new("call");
    let call = |tool: &str, arguments: Value| -> (Value, i32) {
        scratch.write("arguments.json", &arguments.to_string());
        let out = Command::new(BIN)
            .current_dir(&scratch.0)
            .args([
                "mcp",
                "call",
                "project",
                tool,
                "--arguments",
                "arguments.json",
            ])
            .args(["--schema", "schema.sql", "--no-config"])
            .output()
            .unwrap();
        (
            serde_json::from_slice(&out.stdout).unwrap(),
            out.status.code().unwrap(),
        )
    };
    let answered = |tool: &str, arguments: Value| -> Value {
        let (document, code) = call(tool, arguments);
        assert_eq!(code, 0, "{tool}: {document:#}");
        document["result"].clone()
    };
    for (tool, arguments, says) in [
        ("readers", json!({"table": "sales"}), "top_sales"),
        ("writers", json!({"table": "sales"}), "sales.sqlx"),
        ("owner", json!({"table": "sales"}), "shop.mart.sales"),
        ("freshness", json!({"table": "sales"}), "shop.mart.sales"),
        (
            "where_defined",
            json!({"column": "total"}),
            "shop.mart.sales",
        ),
        (
            "check_query",
            json!({"sql": "SELECT amount FROM shop.raw.orders"}),
            "amount NUMERIC",
        ),
        (
            "profile_table",
            json!({"table": "t", "data": "a\n1\n1\n2\n", "format": "csv"}),
            "3 rows",
        ),
        (
            "join_profile",
            json!({"keys": "id", "left_rows": [{"id": 1}, {"id": 1}], "right_rows": [{"id": 1}]}),
            "N:1",
        ),
    ] {
        let result = answered(tool, arguments).to_string();
        assert!(result.contains(says), "{tool}: {result}");
    }
    // a file or a DuckDB database is never read here, and the message quotes no input
    for arguments in [
        json!({"table": "t", "file": "schema.sql"}),
        json!({"table": "t", "duckdb": "secret.duckdb"}),
    ] {
        let (document, code) = call("profile_table", arguments);
        assert_eq!(code, 2, "{document:#}");
        assert_eq!(
            document["error"]["message"],
            "file and duckdb inputs are not available here (use kumosql mcp serve)"
        );
    }
}
