//! End-to-end tests of `q run --duckdb`: the optional DuckDB backend, which runs the `duckdb`
//! command-line program as a bounded subprocess. Most tests use a stand-in program
//! (`tests/support/fake_duckdb.rs`, compiled here with `rustc`) that records what it was given and
//! can fail like the real one, so the safety settings, the protocol, the exit codes and the
//! summary contract are checked on every machine. One test runs a real `duckdb` when the machine
//! has one (`KUMOSQL_TEST_DUCKDB`, else `duckdb` on `PATH`) and says so when it does not.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use common::{Env, Run};
use serde_json::{json, Value};

/// The stand-in `duckdb`, built once per test run.
fn fake_cli() -> &'static Path {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_duckdb.rs");
        let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(if cfg!(windows) {
            "fake-duckdb.exe"
        } else {
            "fake-duckdb"
        });
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let built = std::process::Command::new(rustc)
            .args(["--edition", "2021", "-o"])
            .arg(&out)
            .arg(&source)
            .output()
            .expect("run rustc to build the stand-in duckdb");
        assert!(
            built.status.success(),
            "the stand-in duckdb did not build:\n{}",
            String::from_utf8_lossy(&built.stderr)
        );
        out
    })
}

struct Case<'a> {
    env: &'a Env,
    sql: &'a str,
    args: Vec<String>,
    vars: Vec<(&'static str, String)>,
    cli: bool,
}

impl<'a> Case<'a> {
    fn new(env: &'a Env, sql: &'a str) -> Case<'a> {
        Case {
            env,
            sql,
            args: Vec::new(),
            vars: vec![("FAKE_DUCKDB_LOG", env.path("cli.log").display().to_string())],
            cli: true,
        }
    }

    fn arg(mut self, arg: &str) -> Self {
        self.args.push(arg.to_string());
        self
    }

    fn var(mut self, name: &'static str, value: &str) -> Self {
        self.vars.push((name, value.to_string()));
        self
    }

    fn describe(self, columns: &str) -> Self {
        self.var("FAKE_DUCKDB_DESCRIBE", columns)
    }

    fn rows(self, rows: &[Value]) -> Self {
        let text: Vec<String> = rows.iter().map(Value::to_string).collect();
        self.var("FAKE_DUCKDB_ROWS", &text.join("\n"))
    }

    fn run(self) -> Run {
        let database = self.env.path("shop.duckdb");
        if !database.exists() {
            std::fs::write(&database, b"not read by the stand-in").unwrap();
        }
        let mut argv: Vec<String> = vec!["q".into(), "run".into(), "-".into()];
        if !self.args.iter().any(|a| a == "--duckdb") {
            argv.push("--duckdb".into());
            argv.push(database.display().to_string());
        }
        if self.cli && !self.args.iter().any(|a| a == "--duckdb-cli") {
            argv.push("--duckdb-cli".into());
            argv.push(fake_cli().display().to_string());
        }
        argv.extend(self.args.iter().cloned());
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let mut command = self.env.command(&refs);
        for (name, value) in &self.vars {
            command.env(name, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn kumosql");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(self.sql.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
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
    assert_eq!(s["exit_code"], 0, "{s}");
    s
}

#[track_caller]
fn failed(run: &Run, code: i32, kind: &str) -> Value {
    run.expect(code);
    let s = summary(run);
    assert_eq!(s["status"], "error", "{s}");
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

fn log(env: &Env) -> String {
    std::fs::read_to_string(env.path("cli.log")).unwrap_or_default()
}

// ------------------------------------------------------------------------------- the contract

#[test]
fn a_run_writes_the_rows_and_the_one_line_summary() {
    let env = Env::new();
    let run = Case::new(
        &env,
        "SELECT id, amount, day FROM orders\r\nWHERE id > 1\r\nORDER BY id",
    )
    .describe("id:INTEGER|amount:DECIMAL(3,2)|day:DATE")
    .rows(&[
        json!({"c0": 2, "c1": "4.00", "c2": "2024-02-01"}),
        json!({"c0": 3, "c1": "7.25", "c2": null}),
    ])
    .arg("-o")
    .arg("out/result.json")
    .arg("--summarize")
    .run();
    let s = ok(&run);
    assert_eq!(s["backend"], "duckdb");
    assert_eq!(
        (s["rows"].as_u64(), s["total_rows"].as_u64()),
        (Some(2), Some(2))
    );
    assert_eq!(s["truncated"], false);
    assert_eq!(s["columns"], 3);
    assert_eq!(s["checked"], json!(["read_only", "static", "duckdb_bind"]));
    for key in [
        "bytes_estimated",
        "bytes_accuracy",
        "within_cap",
        "max_bytes_billed",
        "bytes_processed",
        "bytes_billed",
        "cache_hit",
        "job_id",
    ] {
        assert_eq!(s[key], Value::Null, "{key}");
    }
    assert_eq!(s["format"], "json");
    assert_eq!(
        s["head"]["rows"],
        json!([[2, "4.00", "2024-02-01"], [3, "7.25", null]])
    );
    assert_eq!(s["column_stats"][1]["type"], "DECIMAL(3,2)");
    assert_eq!(s["column_stats"][0]["max"], 3);

    let written: Value = serde_json::from_str(&env.read("out/result.json")).unwrap();
    assert_eq!(written["backend"], "duckdb");
    assert_eq!(written["row_count"], 2);
    assert_eq!(
        written["columns"][1],
        json!({"name": "amount", "type": "DECIMAL(3,2)"})
    );
    assert_eq!(
        written["rows"],
        json!([[2, "4.00", "2024-02-01"], [3, "7.25", null]])
    );

    // what DuckDB was sent: the whole multi-line query on one line, translated and wrapped, with
    // every column brought back in the form the BigQuery backend writes
    let sent = log(&env);
    assert!(
        sent.contains("STMT DESCRIBE SELECT \"id\", \"amount\", \"day\" FROM \"orders\" WHERE (\"id\" > 1) ORDER BY \"id\";"),
        "{sent}"
    );
    assert!(
        sent.contains("STMT SELECT \"c0\", CAST(\"c1\" AS VARCHAR) AS \"c1\", CAST(\"c2\" AS VARCHAR) AS \"c2\" FROM (SELECT \"id\", \"amount\", \"day\" FROM \"orders\" WHERE (\"id\" > 1) ORDER BY \"id\") AS \"t\"(\"c0\", \"c1\", \"c2\");"),
        "{sent}"
    );
}

#[test]
fn csv_results_and_cells_written_like_the_bigquery_backend_writes_them() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT * FROM misc")
        .describe("h:HUGEINT|f:DOUBLE|n:DOUBLE|ts:TIMESTAMP|tz:TIMESTAMP WITH TIME ZONE|b:BLOB|l:INTEGER[]|s:STRUCT(a INTEGER, b VARCHAR)|ok:BOOLEAN")
        .rows(&[json!({
            "c0": "12345678901234567890123",
            "c1": "1.5",
            "c2": "NaN",
            "c3": "2024-01-02 03:04:05.5",
            "c4": "2024-01-02 03:04:05+00",
            "c5": "QUI=",
            "c6": "[1,2,3]",
            "c7": "{\"a\":1,\"b\":\"z\"}",
            "c8": true
        })])
        .arg("-o")
        .arg("r.json")
        .run();
    ok(&run);
    let written: Value = serde_json::from_str(&env.read("r.json")).unwrap();
    assert_eq!(
        written["rows"][0],
        json!([
            "12345678901234567890123",
            1.5,
            "NaN",
            "2024-01-02T03:04:05.500000",
            "2024-01-02T03:04:05.000000Z",
            "QUI=",
            [1, 2, 3],
            {"a": 1, "b": "z"},
            true
        ])
    );
    let sent = log(&env);
    // 128-bit integers and time values travel as text, floats guard NaN and infinity, BLOB is base64
    assert!(sent.contains("CAST(\"c0\" AS VARCHAR) AS \"c0\""), "{sent}");
    assert!(sent.contains("WHEN isnan(\"c1\") THEN 'NaN'"), "{sent}");
    assert!(sent.contains("to_base64(\"c5\") AS \"c5\""), "{sent}");
    assert!(
        sent.contains("CAST(to_json(\"c6\") AS VARCHAR) AS \"c6\""),
        "{sent}"
    );
    assert!(sent.contains("\"c8\" FROM ("), "{sent}");

    let run = Case::new(&env, "SELECT 1 AS x, 'a,b' AS y")
        .describe("x:INTEGER|y:VARCHAR")
        .rows(&[json!({"c0": 1, "c1": "a,b"})])
        .arg("-o")
        .arg("r.csv")
        .run();
    assert_eq!(ok(&run)["format"], "csv");
    assert_eq!(env.read("r.csv"), "x,y\r\n1,\"a,b\"\r\n");
}

#[test]
fn a_dry_run_binds_the_query_and_runs_nothing() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT id, amount FROM orders")
        .describe("id:INTEGER|amount:DECIMAL(3,2)")
        .arg("--dry-run")
        .arg("-o")
        .arg("never.json")
        .run();
    let s = ok(&run);
    assert_eq!(s["status"], "dry_run");
    assert_eq!(s["columns"], 2);
    assert_eq!(s["checked"], json!(["read_only", "static", "duckdb_bind"]));
    assert!(!env.path("never.json").exists());
    let sent = log(&env);
    assert!(sent.contains("STMT DESCRIBE "), "{sent}");
    assert!(
        !sent.contains(" AS \"t\"(\"c0\""),
        "a dry run never runs the query: {sent}"
    );
}

#[test]
fn rows_past_max_rows_are_counted_not_kept() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT i FROM numbers")
        .describe("i:BIGINT")
        .var("FAKE_DUCKDB_COUNT", "5")
        .arg("--max-rows")
        .arg("2")
        .arg("-o")
        .arg("r.json")
        .arg("--summarize")
        .run();
    let s = ok(&run);
    assert_eq!(
        (s["rows"].as_u64(), s["total_rows"].as_u64()),
        (Some(2), Some(5))
    );
    assert_eq!(s["truncated"], true);
    assert!(s["not_checked"][0]
        .as_str()
        .unwrap()
        .contains("column_stats describe the 2 rows"));
    let written: Value = serde_json::from_str(&env.read("r.json")).unwrap();
    assert_eq!(written["rows"], json!([[0], [1]]));
    assert_eq!(written["truncated"], true);
    assert_eq!(written["total_rows"], 5);
}

#[test]
fn an_empty_result_is_a_result() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT id FROM orders WHERE FALSE")
        .describe("id:INTEGER")
        .arg("-o")
        .arg("r.json")
        .run();
    let s = ok(&run);
    assert_eq!(
        (s["rows"].as_u64(), s["total_rows"].as_u64()),
        (Some(0), Some(0))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&env.read("r.json")).unwrap()["rows"],
        json!([])
    );
}

#[test]
fn nested_values_say_they_are_not_exact() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT s FROM t")
        .describe("s:STRUCT(a DECIMAL(3,2))")
        .rows(&[json!({"c0": "{\"a\":2.5}"})])
        .arg("-o")
        .arg("r.json")
        .run();
    let s = ok(&run);
    assert!(
        s["not_checked"][0]
            .as_str()
            .unwrap()
            .contains("JSON number"),
        "{s}"
    );
}

// --------------------------------------------------------------------------------- safety

#[test]
fn the_session_is_read_only_contained_and_cleaned_up() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .rows(&[json!({"c0": 1})])
        .arg("-o")
        .arg("r.json")
        .run();
    ok(&run);
    let sent = log(&env);
    // the database is opened read-only, the settings come before the query and lock last
    let args_line = sent.lines().find(|l| l.starts_with("ARGS ")).unwrap();
    let args: Vec<&str> = args_line["ARGS ".len()..].split('\u{1f}').collect();
    assert!(
        args.contains(&"-readonly") && args.contains(&"-json") && args.contains(&"-bail"),
        "{args:?}"
    );
    assert!(args.last().unwrap().ends_with("shop.duckdb"), "{args:?}");
    let init = args[args.iter().position(|a| *a == "-init").unwrap() + 1];
    assert!(
        init.contains("kumosql-duckdb-"),
        "no user init file: {init}"
    );
    let statements: Vec<&str> = sent
        .lines()
        .filter_map(|l| l.strip_prefix("STMT "))
        .collect();
    const WRAPPER: &str = " AS \"t\"(\"c0\"";
    let position = |needle: &str| {
        statements
            .iter()
            .position(|s| s.starts_with(needle) || (needle == WRAPPER && s.contains(needle)))
            .unwrap_or_else(|| panic!("{needle}: {statements:?}"))
    };
    for setting in [
        "SET TimeZone='UTC'",
        "SET default_null_order='nulls_first_on_asc_last_on_desc'",
        "SET autoinstall_known_extensions=false",
        "SET autoload_known_extensions=false",
        "SET enable_external_access=false",
    ] {
        assert!(
            position(setting) < position("SET lock_configuration=true"),
            "{setting}"
        );
    }
    assert!(position("SET lock_configuration=true") < position("SELECT 'kumosql:begin'"));
    assert!(position("SELECT 'kumosql:begin'") < position("DESCRIBE"));
    assert!(position("DESCRIBE") < position(WRAPPER));
    // two sessions (bind, then run), each with its markers: the run's end is the last statement
    assert_eq!(
        statements.last().copied(),
        Some("SELECT 'kumosql:end' AS marker;")
    );
    assert!(position(WRAPPER) < statements.len() - 1);
    assert!(
        statements.iter().all(|s| !s.starts_with('.')),
        "no dot command reaches the shell"
    );
    // its home and working folder are a private scratch folder, gone after the run
    let home = sent.lines().find_map(|l| l.strip_prefix("HOME ")).unwrap();
    let cwd = sent.lines().find_map(|l| l.strip_prefix("CWD ")).unwrap();
    assert!(
        home.contains("kumosql-duckdb-") && cwd.contains("kumosql-duckdb-"),
        "{home} {cwd}"
    );
    assert!(
        !Path::new(cwd).exists(),
        "the scratch folder is removed: {cwd}"
    );
    assert_ne!(Path::new(cwd), env.dir.path());
}

#[test]
fn a_transient_database_is_not_opened_read_only() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .arg("--duckdb")
        .arg(":memory:")
        .arg("--dry-run")
        .run();
    ok(&run);
    let sent = log(&env);
    let args_line = sent.lines().find(|l| l.starts_with("ARGS ")).unwrap();
    assert!(
        !args_line.contains("-readonly") && !args_line.contains("shop.duckdb"),
        "{args_line}"
    );
}

#[test]
fn only_one_select_that_translates_reaches_duckdb() {
    let env = Env::new();
    for (sql, what) in [
        ("DELETE FROM orders WHERE TRUE", "not one read-only SELECT"),
        ("SELECT 1; SELECT 2", "2 statements"),
        ("CREATE TABLE t AS SELECT 1", "not one read-only SELECT"),
    ] {
        let run = Case::new(&env, sql).describe("x:INTEGER").run();
        let s = failed(&run, 2, "sql");
        assert!(
            s["error"]["message"].as_str().unwrap().contains(what),
            "{sql}: {s}"
        );
    }
    for (sql, what) in [
        ("SELECT GREATEST(a, b) FROM t", "the function GREATEST"),
        ("SELECT * FROM t, UNNEST(a)", "UNNEST"),
        ("SELECT @p", "query parameters"),
        (
            "SELECT * FROM read_csv('/etc/passwd')",
            "the table function",
        ),
    ] {
        let run = Case::new(&env, sql).describe("x:INTEGER").run();
        let s = failed(&run, 2, "sql");
        let message = s["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("cannot run this query without changing its meaning")
                && message.contains(what),
            "{sql}: {message}"
        );
    }
    assert!(
        !log(&env).contains("STMT DESCRIBE"),
        "a refused query never reaches DuckDB: {}",
        log(&env)
    );
}

#[test]
fn a_hanging_duckdb_is_stopped_at_the_timeout() {
    let env = Env::new();
    let started = std::time::Instant::now();
    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .var("FAKE_DUCKDB_MODE", "hang")
        .arg("--timeout")
        .arg("1")
        .run();
    let s = failed(&run, 1, "timeout");
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("did not finish within 1 seconds"),
        "{s}"
    );
    assert!(
        started.elapsed().as_secs() < 30,
        "the process was killed at the timeout"
    );
}

// ----------------------------------------------------------------------------------- failures

#[test]
fn duckdb_rejecting_the_query_is_a_sql_error_with_its_first_line_and_no_file() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT nope FROM orders")
        .var("FAKE_DUCKDB_MODE", "bind_error")
        .arg("-o")
        .arg("r.json")
        .run();
    let s = failed(&run, 2, "sql");
    assert_eq!(
        s["error"]["message"],
        "DuckDB rejected the query: Binder Error: Referenced column \"nope\" not found in FROM clause!"
    );
    assert_eq!(s["checked"], json!(["read_only", "static"]));
    assert!(!env.path("r.json").exists());
}

#[test]
fn a_database_that_cannot_be_opened_is_a_usage_error() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT 1")
        .var("FAKE_DUCKDB_MODE", "open_error")
        .run();
    let s = failed(&run, 64, "usage");
    let message = s["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("DuckDB could not start the session")
            && message.contains("Could not open database"),
        "{message}"
    );
}

#[test]
fn output_that_stops_or_is_not_json_is_never_taken_for_a_result() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .var("FAKE_DUCKDB_MODE", "crash")
        .arg("-o")
        .arg("r.json")
        .run();
    let s = failed(&run, 2, "sql");
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("before the query finished"),
        "{s}"
    );
    assert!(!env.path("r.json").exists());

    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .var("FAKE_DUCKDB_MODE", "stray")
        .var("FAKE_DUCKDB_COUNT", "1")
        .arg("-o")
        .arg("r.json")
        .arg("--dry-run")
        .run();
    // the dry run only binds: the stray line is in the rows of the second statement
    ok(&run);
    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .var("FAKE_DUCKDB_MODE", "stray")
        .var("FAKE_DUCKDB_COUNT", "1")
        .arg("-o")
        .arg("r.json")
        .run();
    let s = failed(&run, 2, "sql");
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Warning: something unexpected"),
        "{s}"
    );
    assert!(!env.path("r.json").exists());
}

#[test]
fn a_missing_or_old_duckdb_cli_is_a_usage_error_that_says_how_to_fix_it() {
    let env = Env::new();
    let run = Case::new(&env, "SELECT 1")
        .arg("--duckdb-cli")
        .arg(env.path("no-such-duckdb").to_str().unwrap())
        .run();
    let s = failed(&run, 64, "usage");
    let message = s["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("needs the DuckDB command-line program")
            && message.contains("--duckdb-cli")
            && message.contains("KUMOSQL_DUCKDB_CLI"),
        "{message}"
    );

    let run = Case::new(&env, "SELECT 1")
        .var("FAKE_DUCKDB_VERSION", "v0.10.2")
        .run();
    let s = failed(&run, 64, "usage");
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("needs DuckDB 1.0 or newer"),
        "{s}"
    );

    // an unrecognised banner is a note, not a refusal
    let run = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .var("FAKE_DUCKDB_VERSION", "nightly")
        .arg("--dry-run")
        .run();
    let s = ok(&run);
    assert!(
        s["not_checked"][0]
            .as_str()
            .unwrap()
            .contains("version was not checked"),
        "{s}"
    );
}

#[test]
fn the_cli_can_come_from_the_environment() {
    let env = Env::new();
    // no --duckdb-cli: the variable names it
    let mut case = Case::new(&env, "SELECT 1 AS x")
        .describe("x:INTEGER")
        .var("KUMOSQL_DUCKDB_CLI", fake_cli().to_str().unwrap())
        .arg("--dry-run");
    case.cli = false;
    ok(&case.run());
}

#[test]
fn bad_option_combinations_are_usage_errors() {
    let env = Env::new();
    let table = env.write("t.csv", "a\n1\n");
    let run = Case::new(&env, "SELECT 1")
        .arg("--file")
        .arg(&format!("t={}", table.display()))
        .run();
    let s = failed_usage(&run);
    assert!(
        s["error"]["message"].as_str().unwrap().contains("--file"),
        "{s}"
    );

    let run = Case::new(&env, "SELECT 1")
        .arg("--duckdb")
        .arg(env.path("missing.duckdb").to_str().unwrap())
        .run();
    let s = failed(&run, 64, "usage");
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is not a file"),
        "{s}"
    );

    let run = env.run_with_stdin(&["q", "run", "-", "--duckdb-cli", "duckdb"], "SELECT 1");
    failed_usage(&run);
}

/// A usage failure before the backend is known: the summary has no backend yet.
fn failed_usage(run: &Run) -> Value {
    run.expect(64);
    let s = summary(run);
    assert_eq!(s["error"]["kind"], "usage", "{s}");
    s
}

// ------------------------------------------------------------------------------ a real DuckDB

/// The real `duckdb` program, when the machine has one.
fn real_cli() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KUMOSQL_TEST_DUCKDB").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let probe = std::process::Command::new("duckdb")
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    probe.status.success().then(|| PathBuf::from("duckdb"))
}

#[test]
fn a_real_duckdb_runs_the_same_queries() {
    let Some(cli) = real_cli() else {
        eprintln!("SKIPPED: no duckdb command-line program (set KUMOSQL_TEST_DUCKDB to its path)");
        return;
    };
    let env = Env::new();
    let database = env.path("shop.duckdb");
    let made = std::process::Command::new(&cli)
        .arg(&database)
        .arg("CREATE TABLE orders AS SELECT * FROM (VALUES (1, 'ann', 2.5, DATE '2024-01-01'), (2, 'bob', 4.0, DATE '2024-02-01'), (3, 'ann', 7.25, NULL), (4, NULL, NULL, DATE '2024-03-01')) t(id, name, amount, day); CREATE TABLE misc AS SELECT 12345678901234567890::HUGEINT AS h, 'NaN'::DOUBLE AS n, TIMESTAMP '2024-01-02 03:04:05.5' AS ts, '\\x41\\x42'::BLOB AS b, [1,2] AS l, 2.50::DECIMAL(5,2) AS d")
        .output()
        .expect("run duckdb");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let run = |sql: &str, extra: &[&str]| {
        let mut args = vec![
            "q",
            "run",
            "-",
            "--duckdb",
            database.to_str().unwrap(),
            "--duckdb-cli",
            cli.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        env.run_with_stdin(&args, sql)
    };

    // multi-line SQL with line comments, a filter and an order, read from stdin
    let sql = "-- the first line is only a comment\nSELECT id,\n       name\nFROM orders\nWHERE amount > 3\nORDER BY id\n";
    let s = ok(&run(sql, &["-o", "r.json"]));
    assert_eq!(
        (s["backend"].as_str(), s["rows"].as_u64()),
        (Some("duckdb"), Some(2))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&env.read("r.json")).unwrap()["rows"],
        json!([[2, "bob"], [3, "ann"]])
    );

    // exact decimals, dates and column statistics
    let s = ok(&run(
        "SELECT id, name, amount, day FROM orders ORDER BY id",
        &["-o", "r.json", "--summarize", "--head", "2"],
    ));
    assert_eq!(
        s["column_stats"][0],
        json!({"name": "id", "type": "INTEGER", "nulls": 0, "distinct": 4, "min": 1, "max": 4, "mean": 2.5})
    );
    assert_eq!(
        s["head"]["rows"],
        json!([
            [1, "ann", "2.50", "2024-01-01"],
            [2, "bob", "4.00", "2024-02-01"]
        ])
    );

    // BigQuery behaviour kept: NULLs first when ascending, last when descending, float literals,
    // INT64 casts that round halves away from zero, division by zero an error
    ok(&run(
        "SELECT name FROM orders ORDER BY name",
        &["-o", "r.json"],
    ));
    assert_eq!(
        serde_json::from_str::<Value>(&env.read("r.json")).unwrap()["rows"],
        json!([[null], ["ann"], ["ann"], ["bob"]])
    );
    ok(&run(
        "SELECT name FROM orders ORDER BY name DESC",
        &["-o", "r.json"],
    ));
    assert_eq!(
        serde_json::from_str::<Value>(&env.read("r.json")).unwrap()["rows"],
        json!([["bob"], ["ann"], ["ann"], [null]])
    );
    ok(&run(
        "SELECT 1.5 AS f, CAST(2.5 AS INT64) AS a, CAST(-2.5 AS INT64) AS b, 7 / 2 AS q",
        &["-o", "r.json"],
    ));
    assert_eq!(
        serde_json::from_str::<Value>(&env.read("r.json")).unwrap()["rows"],
        json!([[1.5, 3, -3, 3.5]])
    );
    let s = failed(&run("SELECT 1 / 0", &["-o", "r.json"]), 2, "sql");
    assert!(
        s["error"]["message"]
            .as_str()
            .unwrap()
            .contains("division by zero"),
        "{s}"
    );

    // every kind of column a database holds comes back in the BigQuery backend's form
    ok(&run("SELECT * FROM misc", &["-o", "r.json"]));
    assert_eq!(
        serde_json::from_str::<Value>(&env.read("r.json")).unwrap()["rows"][0],
        json!([
            "12345678901234567890",
            "NaN",
            "2024-01-02T03:04:05.500000",
            "QUI=",
            [1, 2],
            "2.50"
        ])
    );

    // the unknown column is caught by binding, before anything runs
    let s = failed(&run("SELECT nope FROM orders", &["-o", "r.json"]), 2, "sql");
    assert!(
        s["error"]["message"].as_str().unwrap().contains("nope"),
        "{s}"
    );
    assert!(!env.path("r.json").exists() || env.read("r.json").contains("\"rows\""));
}
