//! End-to-end tests of `q run` (and its alias `query run`): the SQL from a file or standard input
//! (byte-order marks, Windows line ends, garbled text), exactly one ASCII JSON summary line on
//! stdout, empty stderr on success and one line on failure, the results file, `--summarize` under
//! its byte cap, and every exit code. Local tables (`--file`) run on the pure-Rust evaluator; the
//! BigQuery path talks to a loopback fake of the REST API, so nothing leaves the machine.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use common::{run_with_bytes, Env, Run};
use serde_json::{json, Value};

const ORDERS: &str = "id,amount,status\n1,2.5,open\n2,,closed\n3,4,open\n4,1.5,open\n";

fn orders(env: &Env) -> String {
    format!("orders={}", env.write("orders.csv", ORDERS).display())
}

/// The one stdout line, parsed; checks it is ASCII and the only line.
fn summary(run: &Run) -> Value {
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines.len(), 1, "stdout must be one line:\n{}", run.stdout);
    assert!(
        run.stdout.is_ascii(),
        "the summary is ASCII: {}",
        run.stdout
    );
    serde_json::from_str(lines[0]).unwrap_or_else(|e| panic!("not JSON ({e}): {}", lines[0]))
}

#[track_caller]
fn ok(run: &Run) -> Value {
    run.expect(0);
    assert!(run.stderr.is_empty(), "stderr on success: {}", run.stderr);
    let s = summary(run);
    assert_eq!(s["status"], "ok", "{s}");
    assert_eq!(s["exit_code"], 0);
    s
}

#[track_caller]
fn failed(run: &Run, code: i32, kind: &str) -> Value {
    run.expect(code);
    let s = summary(run);
    assert_eq!(s["status"], "error");
    assert_eq!(s["exit_code"], code);
    assert_eq!(s["error"]["kind"], kind, "{s}");
    let lines: Vec<&str> = run.stderr.lines().collect();
    assert_eq!(lines.len(), 1, "one stderr line: {}", run.stderr);
    assert!(
        lines[0].starts_with(&format!("q: {kind} error (exit {code}): ")),
        "{}",
        lines[0]
    );
    s
}

// ---------------------------------------------------------------------------------- local files

#[test]
fn runs_a_file_with_a_bom_and_windows_line_ends_on_local_tables() {
    let env = Env::new();
    let table = orders(&env);
    let sql = env.path("q.sql");
    std::fs::write(
        &sql,
        b"\xEF\xBB\xBFSELECT status, COUNT(*) AS n, SUM(amount) AS total\r\nFROM orders\r\nGROUP BY status ORDER BY status\r\n",
    )
    .unwrap();
    let run = env.run(&[
        "q",
        "run",
        sql.to_str().unwrap(),
        "--file",
        &table,
        "-o",
        "out/result.json",
    ]);
    let s = ok(&run);
    assert_eq!(s["backend"], "local");
    assert_eq!(
        (s["rows"].as_u64(), s["total_rows"].as_u64()),
        (Some(2), Some(2))
    );
    assert_eq!(s["columns"], 3);
    assert_eq!(s["format"], "json");
    assert_eq!(s["truncated"], false);
    assert_eq!(s["checked"], json!(["read_only", "static", "local_eval"]));
    // the fixed shape: every key, in order, on success too
    let keys: Vec<&str> = s.as_object().unwrap().keys().map(String::as_str).collect();
    for key in [
        "status",
        "exit_code",
        "error",
        "backend",
        "rows",
        "total_rows",
        "truncated",
        "columns",
        "bytes_estimated",
        "bytes_accuracy",
        "within_cap",
        "max_bytes_billed",
        "bytes_processed",
        "bytes_billed",
        "cache_hit",
        "job_id",
        "output",
        "format",
        "checked",
        "not_checked",
        "warnings",
    ] {
        assert!(keys.contains(&key), "missing {key}: {keys:?}");
    }
    assert!(run
        .stdout
        .starts_with("{\"status\": \"ok\", \"exit_code\": 0, \"error\": null"));
    let output = std::path::PathBuf::from(s["output"].as_str().unwrap());
    assert!(output.is_absolute() && output.ends_with("out/result.json"));
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&output).unwrap()).unwrap();
    assert_eq!(written["row_count"], 2);
    assert_eq!(written["backend"], "local");
    assert_eq!(
        written["columns"][0],
        json!({"name": "status", "type": "STRING"})
    );
    assert_eq!(
        written["rows"],
        json!([["closed", 1, null], ["open", 3, 8.0]])
    );

    // the alias, CSV chosen from the file name
    let run = env.run(&[
        "query",
        "run",
        sql.to_str().unwrap(),
        "--file",
        &table,
        "-o",
        "r.csv",
    ]);
    let s = ok(&run);
    assert_eq!(s["format"], "csv");
    assert_eq!(
        env.read("r.csv"),
        "status,n,total\r\nclosed,1,\r\nopen,3,8.0\r\n"
    );
}

#[test]
fn reads_stdin_in_every_encoding_a_shell_sends() {
    let env = Env::new();
    let table = orders(&env);
    let args = ["q", "run", "-", "--file", table.as_str(), "--dry-run"];
    let sql = "SELECT id FROM orders\r\nWHERE status = 'open'\r\n";
    // UTF-8 with a byte-order mark and CRLF
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(sql.as_bytes());
    let s = ok_dry(&run_with_bytes(&env, &args, &bom));
    assert_eq!(s["columns"], 1);
    // UTF-16 LE with a byte-order mark: what Windows PowerShell 5.1 writes
    let mut utf16 = vec![0xFF, 0xFE];
    for unit in sql.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    ok_dry(&run_with_bytes(&env, &args, &utf16));
    // UTF-16 BE too
    let mut be = vec![0xFE, 0xFF];
    for unit in sql.encode_utf16() {
        be.extend_from_slice(&unit.to_be_bytes());
    }
    ok_dry(&run_with_bytes(&env, &args, &be));
    // bytes that are not text are refused cleanly, with the fix for the shell that sent them
    let s = failed(
        &run_with_bytes(&env, &args, b"SELECT '\xff\xfe\xfd' FROM orders"),
        64,
        "usage",
    );
    assert!(s["error"]["message"]
        .as_str()
        .unwrap()
        .contains("$OutputEncoding"));
    // UTF-8 read as Windows-1252 on the way in: the query runs and the first warning says so
    let s = ok_dry(&env.run_with_stdin(&args, "SELECT id FROM orders WHERE status = 'cafÃ©'"));
    assert!(
        s["warnings"][0].as_str().unwrap().contains("Windows-1252"),
        "{s}"
    );
    // U+FFFD: a program before this one could not decode it
    let s = ok_dry(&env.run_with_stdin(&args, "SELECT id FROM orders WHERE status = '\u{fffd}'"));
    assert!(s["warnings"][0].as_str().unwrap().contains("U+FFFD"), "{s}");
    // valid non-ASCII text is fine (escaped in the ASCII summary)
    let s = ok_dry(&env.run_with_stdin(&args, "SELECT id FROM orders WHERE status = 'café'"));
    assert_eq!(s["warnings"], json!([]));
    // nothing on stdin is a usage error too
    failed(&run_with_bytes(&env, &args, b"  \r\n"), 64, "usage");
}

#[test]
fn dry_run_plans_and_writes_nothing() {
    let env = Env::new();
    let table = orders(&env);
    let sql = env.write("q.sql", "SELECT id, amount FROM orders");
    let run = env.run(&[
        "q",
        "run",
        sql.to_str().unwrap(),
        "--file",
        &table,
        "--dry-run",
        "-o",
        "never.json",
    ]);
    let s = ok_dry(&run);
    assert_eq!(s["columns"], 2);
    assert!(s["output"].is_null());
    assert!(!env.path("never.json").exists());
}

#[track_caller]
fn ok_dry(run: &Run) -> Value {
    run.expect(0);
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    let s = summary(run);
    assert_eq!(s["status"], "dry_run", "{s}");
    s
}

#[test]
fn summarize_adds_statistics_and_the_first_rows_within_the_byte_cap() {
    let env = Env::new();
    let table = orders(&env);
    let sql = env.write("q.sql", "SELECT id, amount, status FROM orders ORDER BY id");
    let run = env.run(&[
        "q",
        "run",
        sql.to_str().unwrap(),
        "--file",
        &table,
        "--summarize",
        "--head",
        "2",
        "-o",
        "r.json",
    ]);
    let s = ok(&run);
    assert_eq!(s["summary_truncated"], false);
    let stats = s["column_stats"].as_array().unwrap();
    assert_eq!(
        stats[0],
        json!({"name": "id", "type": "INT64", "nulls": 0, "distinct": 4, "min": 1, "max": 4, "mean": 2.5})
    );
    assert_eq!(stats[1]["nulls"], 1);
    assert_eq!(stats[2]["top"][0], json!({"value": "open", "count": 3}));
    assert_eq!(s["head"]["columns"], json!(["id", "amount", "status"]));
    assert_eq!(
        s["head"]["rows"],
        json!([[1, 2.5, "open"], [2, null, "closed"]])
    );

    // a hard cap: head rows go first, then statistics; what was left out is counted
    let wide: String = (0..60)
        .map(|i| format!("'{}' AS column_with_a_long_name_{i}", "x".repeat(40)))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = env.write("wide.sql", &format!("SELECT {wide} FROM orders"));
    let run = env.run(&[
        "q",
        "run",
        sql.to_str().unwrap(),
        "--file",
        &table,
        "--summarize",
        "--summary-bytes",
        "1000",
        "-o",
        "w.json",
    ]);
    let s = ok(&run);
    assert!(run.stdout.trim_end().len() <= 1000, "{}", run.stdout.len());
    assert_eq!(s["summary_truncated"], true);
    assert!(s["summary_omitted"]["columns"].as_u64().unwrap() > 0, "{s}");
    // more rows than --max-rows: counted, not written
    let run = env.run(&[
        "q",
        "run",
        sql.to_str().unwrap(),
        "--file",
        &table,
        "--max-rows",
        "1",
        "-o",
        "one.json",
    ]);
    let s = ok(&run);
    assert_eq!(
        (s["rows"].as_u64(), s["total_rows"].as_u64()),
        (Some(1), Some(4))
    );
    assert_eq!(s["truncated"], true);
}

#[test]
fn every_failure_has_its_exit_code_and_one_stderr_line() {
    let env = Env::new();
    let table = orders(&env);
    let file = |name: &str, sql: &str| env.write(name, sql).display().to_string();
    let local = |path: &str| -> Run { env.run(&["q", "run", path, "--file", &table]) };

    // 2: not one read-only SELECT, several statements, does not parse, rejected by the evaluator
    let s = failed(
        &local(&file("w.sql", "DELETE FROM orders WHERE TRUE")),
        2,
        "sql",
    );
    assert!(s["error"]["message"]
        .as_str()
        .unwrap()
        .contains("KumoSQL only reads"));
    failed(&local(&file("two.sql", "SELECT 1; SELECT 2")), 2, "sql");
    failed(&local(&file("bad.sql", "SELECT FROM WHERE")), 2, "sql");
    let s = failed(
        &local(&file("col.sql", "SELECT no_such_column FROM orders")),
        2,
        "sql",
    );
    assert_eq!(s["checked"], json!(["read_only", "static"]), "{s}");
    // a reserved word as an alias: BigQuery rejects it, so the pre-flight stops it first
    let s = failed(
        &local(&file("kw.sql", "SELECT id AS select FROM orders")),
        2,
        "sql",
    );
    assert!(
        s["error"]["message"].as_str().unwrap().contains("Fix:"),
        "{s}"
    );

    // 64: a missing file (a hint when an argument was SQL), a bad option, no billing project
    let s = failed(&env.run(&["q", "run", "missing.sql"]), 64, "usage");
    assert_eq!(s["error"]["message"], "no SQL file 'missing.sql'");
    let s = failed(&env.run(&["q", "run", "SELECT 1"]), 64, "usage");
    assert!(s["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not in an argument"));
    failed(&env.run(&["q", "run", "x.sql", "--bogus"]), 64, "usage");
    failed(
        &env.run(&["q", "run", "x.sql", "--max-rows", "0"]),
        64,
        "usage",
    );
    failed(
        &env.run(&["q", "run", "x.sql", "--summary-bytes", "10"]),
        64,
        "usage",
    );
    failed(&env.run(&["q", "run"]), 64, "usage");
    failed(&env.run(&["q"]), 64, "usage");
    failed(&env.run(&["q", "run", &file("e.sql", "")]), 64, "usage");
    let s = failed(
        &env.run(&["q", "run", &file("ok.sql", "SELECT 1")]),
        64,
        "usage",
    );
    assert!(s["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no billing project"));
    failed(
        &env.run(&[
            "q",
            "run",
            &file("ok2.sql", "SELECT 1"),
            "--project",
            "p",
            "--max-bytes",
            "5",
        ]),
        64,
        "usage",
    );
    failed(
        &env.run(&[
            "q",
            "run",
            &file("ok3.sql", "SELECT 1"),
            "--file",
            "orders=missing.csv",
        ]),
        64,
        "usage",
    );

    // 1: the results file cannot be written (its folder is a file)
    env.write("taken", "a file, not a folder");
    let s = failed(
        &env.run(&[
            "q",
            "run",
            &file("ok4.sql", "SELECT id FROM orders"),
            "--file",
            &table,
            "-o",
            "taken/r.json",
        ]),
        1,
        "output",
    );
    assert!(s["error"]["message"].as_str().unwrap().contains("folder"));

    // --help still prints help
    let help = env.run(&["q", "run", "--help"]);
    help.expect(0);
    assert!(help.stdout.contains("64  usage"));
    assert!(help.stdout.is_ascii());
}

// ---------------------------------------------------------------------------------- BigQuery

type Handler = dyn Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync;

/// A loopback stand-in for the BigQuery REST API: each request is answered by `handler(method,
/// path and query, JSON body)`, and recorded.
struct FakeBigQuery {
    url: String,
    requests: Arc<Mutex<Vec<(String, String, Value)>>>,
}

impl FakeBigQuery {
    fn start(handler: Box<Handler>) -> FakeBigQuery {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let requests: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, answer) = handler(&method, &path, &body);
                seen.lock().unwrap().push((method, path, body));
                let text = answer.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = stream.flush();
            }
        });
        FakeBigQuery { url, requests }
    }

    fn run(&self, env: &Env, args: &[&str]) -> Run {
        let output = env
            .command(args)
            .env("KUMOSQL_BIGQUERY_API", &self.url)
            .env("BQ_ACCESS_TOKEN", "test-token")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn requests(&self) -> Vec<(String, String, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

fn fields() -> Value {
    json!([{"name": "n", "type": "INTEGER", "mode": "NULLABLE"},
           {"name": "ts", "type": "TIMESTAMP", "mode": "NULLABLE"},
           {"name": "tags", "type": "STRING", "mode": "REPEATED"}])
}

fn planned(bytes: &str, accuracy: &str, statement: &str) -> Value {
    json!({"statistics": {"totalBytesProcessed": bytes,
        "query": {"statementType": statement, "totalBytesProcessedAccuracy": accuracy,
                  "schema": {"fields": fields()}}}})
}

fn row(n: i64) -> Value {
    json!({"f": [{"v": n.to_string()}, {"v": "1700000000000000"}, {"v": [{"v": "a"}, {"v": "b"}]}]})
}

#[test]
fn runs_on_bigquery_after_a_dry_run_polling_and_paging_under_the_cap() {
    let env = Env::new();
    let fake = FakeBigQuery::start(Box::new(|method, path, body| {
        if method == "POST" && path.ends_with("/jobs") {
            assert_eq!(body["configuration"]["dryRun"], true);
            return (200, planned("2048", "PRECISE", "SELECT"));
        }
        if method == "POST" && path.ends_with("/queries") {
            assert_eq!(body["maximumBytesBilled"], "20000000");
            assert_eq!(body["labels"]["kumosql"], "q_run");
            return (
                200,
                json!({"jobReference": {"jobId": "job_1", "location": "US"}, "jobComplete": false}),
            );
        }
        if path.contains("pageToken=p2") {
            return (
                200,
                json!({"jobComplete": true, "schema": {"fields": fields()},
                "rows": [row(3)], "totalRows": "3"}),
            );
        }
        (
            200,
            json!({"jobReference": {"jobId": "job_1"}, "jobComplete": true,
            "schema": {"fields": fields()}, "rows": [row(1), row(2)], "totalRows": "3",
            "pageToken": "p2", "totalBytesProcessed": "2048", "totalBytesBilled": "10485760",
            "cacheHit": false}),
        )
    }));
    let sql = env.write("q.sql", "SELECT n, ts, tags FROM `p.d.t`");
    let run = fake.run(
        &env,
        &[
            "q",
            "run",
            sql.to_str().unwrap(),
            "--project",
            "billing-p",
            "--location",
            "US",
            "--max-bytes",
            "20MB",
            "-o",
            "bq.json",
            "--summarize",
        ],
    );
    let s = ok(&run);
    assert_eq!(s["backend"], "bigquery");
    assert_eq!(s["job_id"], "job_1");
    assert_eq!(
        (s["bytes_estimated"].as_u64(), s["bytes_accuracy"].as_str()),
        (Some(2048), Some("exact"))
    );
    assert_eq!(s["within_cap"], true);
    assert_eq!(s["max_bytes_billed"], 20_000_000);
    assert_eq!(
        (s["bytes_processed"].as_u64(), s["bytes_billed"].as_u64()),
        (Some(2048), Some(10_485_760))
    );
    assert_eq!(s["cache_hit"], false);
    assert_eq!(
        (s["rows"].as_u64(), s["truncated"].as_bool()),
        (Some(3), Some(false))
    );
    assert_eq!(s["checked"], json!(["read_only", "static", "dry_run"]));
    let written: Value = serde_json::from_str(&env.read("bq.json")).unwrap();
    assert_eq!(
        written["rows"][0],
        json!([1, "2023-11-14T22:13:20.000000Z", ["a", "b"]])
    );
    assert_eq!(
        written["columns"][2],
        json!({"name": "tags", "type": "ARRAY<STRING>"})
    );
    let requests = fake.requests();
    let methods: Vec<&str> = requests.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(methods, ["POST", "POST", "GET", "GET"], "{requests:?}");
    assert!(requests[0].1.starts_with("/projects/billing-p/jobs"));
    assert!(requests[2].1.contains("location=US"));

    // --dry-run stops after the plan
    let s = ok_dry(&fake.run(
        &env,
        &[
            "q",
            "run",
            sql.to_str().unwrap(),
            "--project",
            "billing-p",
            "--dry-run",
        ],
    ));
    assert_eq!(s["bytes_accuracy"], "exact");
    assert_eq!(fake.requests().len(), 5);
}

#[test]
fn bigquery_refusals_map_to_their_exit_codes() {
    let env = Env::new();
    let sql = env
        .write("q.sql", "SELECT n FROM `p.d.t`")
        .display()
        .to_string();
    let case = |answer: (u16, Value)| {
        let fake = FakeBigQuery::start(Box::new(move |_, _, _| answer.clone()));
        fake.run(
            &env,
            &[
                "q",
                "run",
                &sql,
                "--project",
                "billing-p",
                "-o",
                "never.json",
            ],
        )
    };
    let error = |status: u16, reason: &str| {
        (
            status,
            json!({"error": {"code": status, "message": format!("refused: {reason}"),
                                   "errors": [{"reason": reason, "message": "refused"}]}}),
        )
    };
    failed(&case(error(400, "invalidQuery")), 2, "sql");
    failed(&case(error(401, "authError")), 3, "auth");
    failed(&case(error(403, "accessDenied")), 3, "auth");
    failed(&case(error(503, "backendError")), 4, "network");
    failed(&case(error(403, "rateLimitExceeded")), 4, "network");
    // the dry run says it is not a SELECT
    let s = failed(&case((200, planned("10", "PRECISE", "SCRIPT"))), 2, "sql");
    assert!(s["error"]["message"].as_str().unwrap().contains("SCRIPT"));
    // over the byte cap: refused before the job, the estimate's accuracy in the words
    let s = failed(
        &case((200, planned("5000000000", "UPPER_BOUND", "SELECT"))),
        5,
        "byte_cap",
    );
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at most 5.0 GB"),
        "{s}"
    );
    assert_eq!(s["within_cap"], false);
    assert_eq!(s["bytes_accuracy"], "upper_bound");
    assert!(!env.path("never.json").exists());
    // BigQuery reached but its run refused under maximumBytesBilled
    let fake = FakeBigQuery::start(Box::new(|_, path, _| {
        if path.ends_with("/jobs") {
            (200, planned("10", "PRECISE", "SELECT"))
        } else {
            (
                400,
                json!({"error": {"message": "billed too much",
                                   "errors": [{"reason": "bytesBilledLimitExceeded"}]}}),
            )
        }
    }));
    failed(
        &fake.run(&env, &["q", "run", &sql, "--project", "billing-p"]),
        5,
        "byte_cap",
    );
    // KumoSQL #971: a long non-ASCII error and output path stay within --summary-bytes, the
    // newline included
    let out_dir = env.path(&"東京_".repeat(20));
    std::fs::create_dir_all(&out_dir).unwrap();
    let out_file = out_dir.join("résultat.json");
    let fake = FakeBigQuery::start(Box::new(|_, path, _| {
        if path.ends_with("/jobs") {
            (200, planned("100", "PRECISE", "SELECT"))
        } else {
            (
                400,
                json!({"error": {"message": format!("エラー: {}", "東京é".repeat(120)),
                                   "errors": [{"reason": "invalidQuery"}]}}),
            )
        }
    }));
    let run = fake.run(
        &env,
        &[
            "q",
            "run",
            &sql,
            "--project",
            "p",
            "-o",
            out_file.to_str().unwrap(),
            "--summary-bytes",
            "1000",
        ],
    );
    let s = failed(&run, 2, "sql");
    assert!(run.stdout.len() <= 1000, "{} bytes", run.stdout.len());
    assert_eq!(s["summary_truncated"], true, "{s}");
    assert!(!s["error"]["message"].as_str().unwrap().is_empty());
    // nothing listening: a network error
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", closed.local_addr().unwrap().port());
    drop(closed);
    let dead = FakeBigQuery {
        url,
        requests: Arc::default(),
    };
    failed(
        &dead.run(&env, &["q", "run", &sql, "--project", "billing-p"]),
        4,
        "network",
    );
}
