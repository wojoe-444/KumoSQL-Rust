//! End-to-end tests of `kumosql prove-sql-sqlsolver --backend z3`.
//!
//! Most tests run a stand-in for `z3` (compiled from a few lines of Rust, so it behaves the same on
//! every platform and is pointed at with `KUMOSQL_Z3`): it prints a banner for `--version`,
//! records its command line and script, and answers the script's checks with the verdicts the test
//! asks for, or sleeps. They prove the protocol and the refusals, not that Z3 agrees.
//!
//! The last test runs the **real** `z3` when one is installed (`KUMOSQL_Z3` or `PATH`) and skips with
//! a message otherwise; set `KUMOSQL_REQUIRE_Z3=1` to make a missing Z3 a failure.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use common::Env;
use serde_json::Value;

const STUB_SOURCE: &str = r#"
use std::{env, fs, thread, time::Duration};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Ok(log) = env::var("STUB_ARGS_FILE") {
        fs::write(log, args.join("\n")).unwrap();
    }
    if args.iter().any(|a| a == "--version") {
        match env::var("STUB_MODE").as_deref() {
            Ok("notz3") => println!("hello from something else"),
            _ => println!("Z3 version 9.9.9 - 64 bit - stand-in"),
        }
        return;
    }
    if env::var("STUB_MODE").as_deref() == Ok("sleep") {
        thread::sleep(Duration::from_secs(120));
        return;
    }
    let script = fs::read_to_string(args.last().unwrap()).unwrap();
    if let Ok(copy) = env::var("STUB_COPY_SCRIPT") {
        fs::write(copy, &script).unwrap();
    }
    let rows = env::var("STUB_ROWS").unwrap_or_else(|_| "unsat".to_string());
    for line in script.lines() {
        if let Some(rest) = line.strip_prefix("(echo \"") {
            let marker = rest.trim_end_matches("\")");
            println!("{marker}");
            println!(
                "{}",
                match marker {
                    "kumo:domain" => "sat",
                    "kumo:rows" => rows.as_str(),
                    _ => "unsat",
                }
            );
        }
    }
    if env::var("STUB_MODE").as_deref() == Ok("bad_exit") {
        std::process::exit(7);
    }
}
"#;

/// The stand-in `z3`, compiled once per test run.
fn stub_z3() -> &'static Path {
    static STUB: OnceLock<PathBuf> = OnceLock::new();
    STUB.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("z3-stub");
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub_z3.rs");
        std::fs::write(&source, STUB_SOURCE).unwrap();
        let exe = dir.join(if cfg!(windows) {
            "stub_z3.exe"
        } else {
            "stub_z3"
        });
        let _ = std::fs::remove_file(&exe);
        let status = std::process::Command::new("rustc")
            .args(["--edition", "2021", "-O", "-o"])
            .arg(&exe)
            .arg(&source)
            .status()
            .expect("rustc is needed to build the z3 stand-in");
        assert!(status.success(), "could not build the z3 stand-in");
        exe
    })
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Outcome {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}\n{}", self.stdout, self.stderr))
    }

    #[track_caller]
    fn expect(&self, code: i32) -> &Outcome {
        assert_eq!(
            self.code, code,
            "stdout:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
        self
    }
}

/// Run with `KUMOSQL_Z3` set to `z3` (a path, possibly of a file that does not exist). The SQLSolver
/// home and Java are made unusable on purpose: the Z3 backend must not need or start them.
fn run(env: &Env, args: &[&str], z3: &Path, vars: &[(&str, &str)]) -> Outcome {
    let mut command = env.command(args);
    command
        .env("KUMOSQL_Z3", z3)
        .env("KUMOSQL_SQLSOLVER_HOME", env.path("no-sqlsolver-home"))
        .env("KUMOSQL_JAVA", env.path("no-java"))
        .env_remove("JAVA_HOME")
        .env_remove("STUB_MODE")
        .env_remove("STUB_ROWS")
        .env_remove("STUB_ARGS_FILE")
        .env_remove("STUB_COPY_SCRIPT")
        .stdin(Stdio::null());
    for (k, v) in vars {
        command.env(k, v);
    }
    let output = command.output().expect("run kumosql");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

const SUM_LEFT: &str = "SELECT a + b AS x FROM t";
const SUM_RIGHT: &str = "SELECT b + a AS x FROM t";

fn schema(env: &Env) -> String {
    env.write(
        "schema.json",
        r#"{"t": [["a", "INT64"], ["b", "INT64"], ["s", "STRING"]]}"#,
    )
    .to_string_lossy()
    .into_owned()
}

#[test]
fn the_help_describes_the_z3_backend() {
    let env = Env::new();
    let help = env.run(&["prove-sql-sqlsolver", "--help"]);
    help.expect(0);
    assert!(help.stdout.contains("KUMOSQL_Z3"), "{}", help.stdout);
    assert!(!help.stdout.contains("there is no Z3"), "{}", help.stdout);
}

#[test]
fn without_a_z3_the_backend_says_so_and_does_not_borrow_another_prover() {
    let env = Env::new();
    let missing = env.path("no-such-dir").join("z3");
    for args in [
        // a pair the constraint prover proves, with no schema
        &[
            "prove-sql-sqlsolver",
            "SELECT a FROM t WHERE a > 1 AND b = 2",
            "SELECT a FROM t WHERE b = 2 AND a > 1",
            "--backend",
            "z3",
        ][..],
        &[
            "prove-sql-sqlsolver",
            SUM_LEFT,
            SUM_RIGHT,
            "--backend",
            "z3",
        ][..],
    ] {
        let out = run(&env, args, &missing, &[]);
        out.expect(1);
        let json = out.json();
        assert_eq!(json["status"], "not_proven");
        assert!(
            json["reason"]
                .as_str()
                .unwrap()
                .starts_with("Z3 unavailable: KUMOSQL_Z3 names "),
            "{json}"
        );
        assert!(json["method"].is_null());
        assert_eq!(json["assumptions"].as_array().unwrap().len(), 0);
    }
    let out = run(
        &env,
        &["prove-sql-sqlsolver", "--check", "--backend", "z3"],
        &missing,
        &[],
    );
    out.expect(1);
    assert!(
        out.stdout
            .starts_with("Z3 not available: KUMOSQL_Z3 names "),
        "{}",
        out.stdout
    );

    // a program that is not Z3 is not trusted
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            SUM_LEFT,
            SUM_RIGHT,
            "--backend",
            "z3",
        ],
        stub_z3(),
        &[("STUB_MODE", "notz3")],
    );
    out.expect(1);
    let reason = out.json()["reason"].as_str().unwrap().to_string();
    assert!(
        reason.starts_with("Z3 unavailable: ") && reason.contains("is not Z3"),
        "{reason}"
    );
}

#[test]
fn check_reports_the_z3_version() {
    let env = Env::new();
    let out = run(
        &env,
        &["prove-sql-sqlsolver", "--check", "--backend", "z3"],
        stub_z3(),
        &[],
    );
    out.expect(0);
    assert!(out.stdout.starts_with("Z3 ready: "), "{}", out.stdout);
    assert!(out.stdout.contains("Z3 version 9.9.9"), "{}", out.stdout);
    // the plain --check is still about SQLSolver
    let out = run(&env, &["prove-sql-sqlsolver", "--check"], stub_z3(), &[]);
    out.expect(1);
    assert!(
        out.stdout.starts_with("SQLSolver not available: "),
        "{}",
        out.stdout
    );
}

#[test]
fn the_backend_runs_the_executable_directly_and_proves_only_from_unsat() {
    let env = Env::new();
    let schema = schema(&env);
    let args_file = env.path("z3-args.txt");
    let script_copy = env.path("script.smt2");
    let vars = [
        ("STUB_ARGS_FILE", args_file.to_str().unwrap()),
        ("STUB_COPY_SCRIPT", script_copy.to_str().unwrap()),
    ];
    let cmd = [
        "prove-sql-sqlsolver",
        SUM_LEFT,
        SUM_RIGHT,
        "--schema",
        &schema,
        "--backend",
        "z3",
    ];
    let out = run(&env, &cmd, stub_z3(), &vars);
    out.expect(0);
    let json = out.json();
    assert_eq!(json["status"], "proven_equivalent", "{json}");
    assert_eq!(json["method"], "z3");
    let assumptions: Vec<&str> = json["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(
        assumptions.iter().any(|a| a.contains("overflow")),
        "{assumptions:?}"
    );
    assert!(json["diagnostics"][0]
        .as_str()
        .unwrap()
        .starts_with("Z3 version 9.9.9"));
    assert!(json.get("timed_out").is_none());

    // the last Z3 run: no shell, `-smt2`, a soft time limit, a memory limit and the script file
    let args = std::fs::read_to_string(&args_file).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "-smt2", "{args:?}");
    assert!(args[1].starts_with("-t:"), "{args:?}");
    assert!(args[2].starts_with("-memory:"), "{args:?}");
    assert!(args[3].ends_with("check.smt2"), "{args:?}");
    assert_eq!(args.len(), 4);
    // the script holds the controls, the overflow check and the row check, and no query text
    let script = std::fs::read_to_string(&script_copy).unwrap();
    for marker in ["kumo:domain", "kumo:control", "kumo:errors", "kumo:rows"] {
        assert!(script.contains(marker), "{marker} missing:\n{script}");
    }
    assert!(script.contains("9223372036854775807"));
    assert!(!script.contains("SELECT"), "{script}");

    // anything but unsat on the row check is not a proof
    for rows in ["sat", "unknown"] {
        let out = run(&env, &cmd, stub_z3(), &[("STUB_ROWS", rows)]);
        out.expect(1);
        let json = out.json();
        assert_eq!(json["status"], "not_proven", "{rows}");
        assert!(json["method"].is_null());
    }
    let failed = run(&env, &cmd, stub_z3(), &[("STUB_MODE", "bad_exit")]);
    failed.expect(1);
    assert!(failed.json()["reason"]
        .as_str()
        .unwrap()
        .contains("exited unsuccessfully"));
}

#[test]
fn what_is_not_encoded_is_not_proven_and_never_starts_java() {
    let env = Env::new();
    let schema = schema(&env);
    for sql in [
        "SELECT SUM(a) AS x FROM t",
        "SELECT a / b AS x FROM t",
        "SELECT a AS x FROM t ORDER BY a",
    ] {
        let out = run(
            &env,
            &[
                "prove-sql-sqlsolver",
                sql,
                sql,
                "--schema",
                &schema,
                "--backend",
                "z3",
            ],
            stub_z3(),
            &[],
        );
        out.expect(1);
        let json = out.json();
        assert_eq!(json["status"], "not_proven", "{sql}");
        assert!(
            json["reason"]
                .as_str()
                .unwrap()
                .starts_with("cannot encode for Z3: "),
            "{json}"
        );
    }
    // without a schema the columns are untyped and cannot be added
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            SUM_LEFT,
            SUM_RIGHT,
            "--backend",
            "z3",
        ],
        stub_z3(),
        &[],
    );
    out.expect(1);
    assert!(
        out.json()["reason"]
            .as_str()
            .unwrap()
            .contains("no declared type"),
        "{}",
        out.stdout
    );
}

#[test]
fn the_backend_is_bounded_by_the_timeout() {
    let env = Env::new();
    let schema = schema(&env);
    let started = Instant::now();
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            SUM_LEFT,
            SUM_RIGHT,
            "--schema",
            &schema,
            "--backend",
            "z3",
            "--timeout-s",
            "1",
        ],
        stub_z3(),
        &[("STUB_MODE", "sleep")],
    );
    out.expect(1);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    let json = out.json();
    assert_eq!(json["status"], "not_proven");
    assert_eq!(json["timed_out"], true);
    assert!(
        json["reason"].as_str().unwrap().starts_with("timed out: "),
        "{json}"
    );
    assert!(json["method"].is_null());
}

#[test]
fn the_real_z3_proves_commutative_select_addition_through_the_command() {
    let z3 = match kumosql_prover::z3::locate_z3() {
        Ok(path) => path,
        Err(why) => {
            assert!(
                std::env::var_os("KUMOSQL_REQUIRE_Z3").is_none(),
                "KUMOSQL_REQUIRE_Z3 is set but there is no Z3: {why}"
            );
            eprintln!("skipping: {why}");
            return;
        }
    };
    let env = Env::new();
    let schema = schema(&env);
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            SUM_LEFT,
            SUM_RIGHT,
            "--schema",
            &schema,
            "--backend",
            "z3",
        ],
        &z3,
        &[],
    );
    out.expect(0);
    let json = out.json();
    assert_eq!(json["status"], "proven_equivalent", "{json}");
    assert_eq!(json["method"], "z3");
    assert!(
        json["diagnostics"][0]
            .as_str()
            .unwrap()
            .starts_with("Z3 version "),
        "{json}"
    );

    // a near miss (a + b - b can overflow where a cannot) is not proven
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            "SELECT a + b - b AS x FROM t",
            "SELECT a AS x FROM t",
            "--schema",
            &schema,
            "--backend",
            "z3",
        ],
        &z3,
        &[],
    );
    out.expect(1);
    let json = out.json();
    assert_eq!(json["status"], "not_proven");
    assert!(
        json["reason"].as_str().unwrap().contains("overflows INT64"),
        "{json}"
    );

    let out = run(
        &env,
        &["prove-sql-sqlsolver", "--check", "--backend", "z3"],
        &z3,
        &[],
    );
    out.expect(0);
    assert!(out.stdout.starts_with("Z3 ready: "), "{}", out.stdout);
}
