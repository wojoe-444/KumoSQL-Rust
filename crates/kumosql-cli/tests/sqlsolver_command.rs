//! End-to-end tests of `kumosql prove-sql-sqlsolver`.
//!
//! No real Java or SQLSolver is needed, and none is ever started: a stand-in for `java` is compiled
//! from a few lines of Rust (so it runs the same on every platform) and pointed at with
//! `KUMOSQL_JAVA`. It records the command line and the files it was given, then answers with the
//! verdicts the test asks for, sleeps (timeout), or fails without writing a result.
//!
//! These tests prove the standalone protocol and the safe refusals. They do not show that a real
//! SQLSolver build agrees: that has not been run.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use common::{Env, COMMANDS};
use serde_json::Value;

const STUB_SOURCE: &str = r#"
use std::{env, fs, thread, time::Duration};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Ok(log) = env::var("STUB_ARGS_FILE") {
        let mut text = args.join("\n");
        let variable = if cfg!(windows) { "PATH" } else if cfg!(target_os = "macos") { "DYLD_LIBRARY_PATH" } else { "LD_LIBRARY_PATH" };
        text.push_str(&format!("\nLIBPATH_FIRST={}", env::var(variable).unwrap_or_default().split(if cfg!(windows) { ';' } else { ':' }).next().unwrap_or("")));
        fs::write(log, text).unwrap();
    }
    let get = |prefix: &str| args.iter().find_map(|a| a.strip_prefix(prefix).map(str::to_string));
    match env::var("STUB_MODE").as_deref() {
        Ok("sleep") => {
            thread::sleep(Duration::from_secs(120));
            return;
        }
        Ok("crash") => {
            eprintln!("Error: Could not find or load main class");
            std::process::exit(1);
        }
        _ => {}
    }
    let left = get("-sql1=").expect("-sql1");
    let right = get("-sql2=").expect("-sql2");
    let schema = get("-schema=").expect("-schema");
    let out = get("-output=").expect("-output");
    if let Ok(dir) = env::var("STUB_COPY_DIR") {
        for (from, name) in [(&left, "left.sql"), (&right, "right.sql"), (&schema, "schema.sql")] {
            fs::copy(from, std::path::Path::new(&dir).join(name)).unwrap();
        }
    }
    let verdicts = env::var("STUB_VERDICTS").unwrap_or_else(|_| "EQ,NEQ,NEQ".to_string());
    let mut text = verdicts.split(',').collect::<Vec<_>>().join("\n");
    text.push('\n');
    fs::write(out, text).unwrap();
}
"#;

/// The stand-in `java`, compiled once per test run.
fn stub_java() -> &'static Path {
    static STUB: OnceLock<PathBuf> = OnceLock::new();
    STUB.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("sqlsolver-stub");
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub_java.rs");
        std::fs::write(&source, STUB_SOURCE).unwrap();
        let exe = dir.join(if cfg!(windows) {
            "stub_java.exe"
        } else {
            "stub_java"
        });
        let _ = std::fs::remove_file(&exe);
        let status = std::process::Command::new("rustc")
            .args(["--edition", "2021", "-O", "-o"])
            .arg(&exe)
            .arg(&source)
            .status()
            .expect("rustc is needed to build the java stand-in");
        assert!(status.success(), "could not build the java stand-in");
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

/// A fake SQLSolver home: the JAR file and Z3 library folder only need to exist.
fn fake_home(env: &Env) -> PathBuf {
    let home = env.path("sqlsolver-home");
    std::fs::create_dir_all(home.join("lib")).unwrap();
    std::fs::write(home.join("sqlsolver.jar"), b"not a real jar").unwrap();
    home
}

/// Run the command with the stand-in as Java (`home` is the SQLSolver home to point at).
fn run(env: &Env, args: &[&str], home: &Path, vars: &[(&str, &str)]) -> Outcome {
    let mut command = env.command(args);
    command
        .env("KUMOSQL_SQLSOLVER_HOME", home)
        .env("KUMOSQL_JAVA", stub_java())
        .env_remove("JAVA_HOME")
        .env_remove("KUMOSQL_Z3")
        .env_remove("STUB_MODE")
        .env_remove("STUB_VERDICTS")
        .env_remove("STUB_ARGS_FILE")
        .env_remove("STUB_COPY_DIR")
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

fn schema(env: &Env) -> String {
    env.write(
        "schema.json",
        r#"{"proj.ds.orders": [["id", "INT64"], ["status", "STRING"], ["qty", "INT64"]]}"#,
    )
    .to_string_lossy()
    .into_owned()
}

const LEFT: &str = "SELECT id FROM proj.ds.orders WHERE qty > 1";
const RIGHT: &str = "SELECT id FROM `proj.ds.orders` WHERE 1 < qty";
// the constraint prover cannot show these equal (it reads qty * 2 > 6 as a different shape)
const HARD_LEFT: &str = "SELECT id FROM proj.ds.orders WHERE qty * 2 > 6";
const HARD_RIGHT: &str = "SELECT id FROM proj.ds.orders WHERE qty > 3";

#[test]
fn the_command_is_listed_and_documents_its_options() {
    assert!(COMMANDS.contains(&"prove-sql-sqlsolver"));
    let env = Env::new();
    let help = env.run(&["prove-sql-sqlsolver", "--help"]);
    help.expect(0);
    for text in [
        "--check",
        "--backend",
        "--schema",
        "--timeout-s",
        "sqlsolver",
        "algebraic",
        "z3",
        "auto",
    ] {
        assert!(
            help.stdout.contains(text),
            "{text} missing:\n{}",
            help.stdout
        );
    }
}

#[test]
fn check_reports_whether_java_and_sqlsolver_are_usable() {
    let env = Env::new();
    // nothing installed: exit 1, says what is missing, and nothing was started
    let missing = env.path("no-such-home");
    let out = run(&env, &["prove-sql-sqlsolver", "--check"], &missing, &[]);
    out.expect(1);
    assert!(
        out.stdout
            .starts_with("SQLSolver not available: sqlsolver.jar not found in "),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("KUMOSQL_SQLSOLVER_HOME"));

    // jar but no lib folder
    let half = env.path("half");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("sqlsolver.jar"), b"x").unwrap();
    let out = run(&env, &["prove-sql-sqlsolver", "--check"], &half, &[]);
    out.expect(1);
    assert!(
        out.stdout.contains("Z3 native libraries folder not found"),
        "{}",
        out.stdout
    );

    // everything present
    let home = fake_home(&env);
    let out = run(&env, &["prove-sql-sqlsolver", "--check"], &home, &[]);
    out.expect(0);
    assert!(
        out.stdout.starts_with("SQLSolver ready: java="),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("sqlsolver.jar"));
}

#[test]
fn sqlsolver_backend_proves_through_the_standalone_jar_protocol() {
    let env = Env::new();
    let home = fake_home(&env);
    let schema = schema(&env);
    let args_file = env.path("args.txt");
    let copies = env.path("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            LEFT,
            RIGHT,
            "--schema",
            &schema,
            "--backend",
            "sqlsolver",
        ],
        &home,
        &[
            ("STUB_ARGS_FILE", args_file.to_str().unwrap()),
            ("STUB_COPY_DIR", copies.to_str().unwrap()),
        ],
    );
    out.expect(0);
    let value = out.json();
    assert_eq!(value["status"], "proven_equivalent");
    assert_eq!(value["method"], "sqlsolver");
    assert_eq!(value["reason"], "SQLSolver proved the queries equivalent");
    assert_eq!(value["assumptions"].as_array().unwrap().len(), 3);

    // java -Djava.library.path=<lib> -jar <jar> -sql1= -sql2= -schema= -output=
    let log = std::fs::read_to_string(&args_file).unwrap();
    let args: Vec<&str> = log.lines().collect();
    assert_eq!(
        args[0],
        format!("-Djava.library.path={}", home.join("lib").display())
    );
    assert_eq!(args[1], "-jar");
    assert_eq!(args[2], home.join("sqlsolver.jar").to_string_lossy());
    for (i, prefix) in ["-sql1=", "-sql2=", "-schema=", "-output="]
        .iter()
        .enumerate()
    {
        assert!(args[3 + i].starts_with(prefix), "{args:?}");
    }
    assert_eq!(args.len(), 8, "{args:?}");
    // the Z3 library folder leads the library search path of the child
    assert_eq!(
        args[7],
        format!("LIBPATH_FIRST={}", home.join("lib").display())
    );

    // one line per query, plus an always-empty control for each side
    let left: Vec<String> = std::fs::read_to_string(copies.join("left.sql"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let right: Vec<String> = std::fs::read_to_string(copies.join("right.sql"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(left.len(), 3);
    assert_eq!(right.len(), 3);
    assert_eq!(left[0], "select id from proj__ds__orders where qty > 1");
    assert_eq!(right[0], "select id from proj__ds__orders where 1 < qty");
    assert_eq!(left[1], left[0]);
    assert_eq!(
        right[1],
        format!("SELECT * FROM ({}) AS kumosql_control WHERE 1 = 0", left[0])
    );
    assert_eq!(left[2], right[0]);
    assert_eq!(
        right[2],
        format!(
            "SELECT * FROM ({}) AS kumosql_control WHERE 1 = 0",
            right[0]
        )
    );
    let ddl = std::fs::read_to_string(copies.join("schema.sql")).unwrap();
    assert_eq!(
        ddl,
        "CREATE TABLE proj__ds__orders (id INT, status VARCHAR(1024), qty INT);\n"
    );
}

#[test]
fn only_an_eq_pair_with_two_non_eq_controls_is_a_proof() {
    let env = Env::new();
    let home = fake_home(&env);
    let schema = schema(&env);
    let cases = [
        ("EQ,NEQ,NEQ", 0, "proven_equivalent", "SQLSolver proved"),
        (
            "EQ,EQ,NEQ",
            1,
            "not_proven",
            "did not accept one of the queries",
        ),
        (
            "EQ,NEQ,EQ",
            1,
            "not_proven",
            "did not accept one of the queries",
        ),
        ("NEQ,NEQ,NEQ", 1, "not_proven", "SQLSolver result: NEQ"),
        (
            "UNKNOWN,NEQ,NEQ",
            1,
            "not_proven",
            "SQLSolver result: UNKNOWN",
        ),
        (
            "EQ,NEQ",
            1,
            "not_proven",
            "SQLSolver returned 2 results for 3 pairs",
        ),
    ];
    for (verdicts, code, status, reason) in cases {
        let out = run(
            &env,
            &[
                "prove-sql-sqlsolver",
                LEFT,
                RIGHT,
                "--schema",
                &schema,
                "--backend",
                "sqlsolver",
            ],
            &home,
            &[("STUB_VERDICTS", verdicts)],
        );
        out.expect(code);
        let value = out.json();
        assert_eq!(value["status"], status, "{verdicts}");
        assert!(
            value["reason"].as_str().unwrap().contains(reason),
            "{verdicts}: {value}"
        );
        if code != 0 {
            assert!(value.get("counterexample").is_none());
        }
    }
}

#[test]
fn auto_runs_the_constraint_prover_first_and_asks_sqlsolver_only_without_an_answer() {
    let env = Env::new();
    let home = fake_home(&env);
    let schema = schema(&env);
    let args_file = env.path("args.txt");
    let vars = [("STUB_ARGS_FILE", args_file.to_str().unwrap())];

    // proven by the constraint prover: Java is never started
    let out = run(
        &env,
        &["prove-sql-sqlsolver", LEFT, RIGHT, "--schema", &schema],
        &home,
        &vars,
    );
    out.expect(0);
    assert_ne!(out.json()["method"], "sqlsolver", "{}", out.stdout);
    assert!(
        !args_file.exists(),
        "Java was started for a pair the constraint prover proves"
    );

    // refuted by the constraint prover: SQLSolver cannot overturn it, Java is never started
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            LEFT,
            "SELECT id FROM proj.ds.orders WHERE qty > 2",
            "--schema",
            &schema,
        ],
        &home,
        &vars,
    );
    out.expect(1);
    assert_eq!(out.json()["status"], "not_equivalent");
    assert!(!args_file.exists());

    // no answer from the constraint prover: SQLSolver proves it
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            HARD_LEFT,
            HARD_RIGHT,
            "--schema",
            &schema,
        ],
        &home,
        &vars,
    );
    out.expect(0);
    assert_eq!(out.json()["method"], "sqlsolver", "{}", out.stdout);
    assert!(args_file.exists());

    // the same pair when SQLSolver does not agree: both stages are reported
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            HARD_LEFT,
            HARD_RIGHT,
            "--schema",
            &schema,
        ],
        &home,
        &[("STUB_VERDICTS", "NEQ,NEQ,NEQ")],
    );
    out.expect(1);
    let value = out.json();
    assert_eq!(value["status"], "not_proven");
    let reason = value["reason"].as_str().unwrap();
    assert!(
        reason.contains("; SQLSolver: SQLSolver result: NEQ"),
        "{reason}"
    );
}

#[test]
fn the_constraint_prover_backends_never_start_java_and_need_no_schema() {
    let env = Env::new();
    let home = fake_home(&env);
    let args_file = env.path("args.txt");
    let vars = [("STUB_ARGS_FILE", args_file.to_str().unwrap())];
    for backend in ["algebraic", "auto"] {
        let out = run(
            &env,
            &[
                "prove-sql-sqlsolver",
                "SELECT a FROM t WHERE a > 1 AND b = 2",
                "SELECT a FROM t WHERE b = 2 AND a > 1",
                "--backend",
                backend,
            ],
            &home,
            &vars,
        );
        out.expect(0);
        assert_eq!(out.json()["status"], "proven_equivalent", "{backend}");
    }
    // algebraic stops at the constraint prover even when it has no answer (z3 is its own backend,
    // see z3_command.rs)
    {
        let backend = "algebraic";
        let schema = schema(&env);
        let out = run(
            &env,
            &[
                "prove-sql-sqlsolver",
                HARD_LEFT,
                HARD_RIGHT,
                "--schema",
                &schema,
                "--backend",
                backend,
            ],
            &home,
            &vars,
        );
        out.expect(1);
        assert_eq!(out.json()["status"], "not_proven");
    }
    assert!(!args_file.exists());
}

#[test]
fn queries_the_translation_cannot_express_are_refused_before_java_starts() {
    let env = Env::new();
    let home = fake_home(&env);
    let schema = schema(&env);
    let args_file = env.path("args.txt");
    for (sql, why) in [
        ("SELECT id FROM proj.ds.orders LIMIT 1", "LIMIT"),
        ("SELECT qty / 2 FROM proj.ds.orders", "operator /"),
        (
            "SELECT ROW_NUMBER() OVER (ORDER BY id) FROM proj.ds.orders",
            "Window",
        ),
        ("SELECT RAND() FROM proj.ds.orders", "volatile call"),
        (
            "SELECT id FROM proj.ds.other",
            "table proj.ds.other is missing from the schema",
        ),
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
                "sqlsolver",
            ],
            &home,
            &[("STUB_ARGS_FILE", args_file.to_str().unwrap())],
        );
        out.expect(1);
        let reason = out.json()["reason"].as_str().unwrap().to_string();
        assert!(
            reason.starts_with("cannot translate for SQLSolver: "),
            "{sql}: {reason}"
        );
        assert!(reason.contains(why), "{sql}: {reason}");
    }
    assert!(!args_file.exists(), "Java was started for a refused query");
}

#[test]
fn a_schema_is_required_for_sqlsolver_and_checked_when_given() {
    let env = Env::new();
    let home = fake_home(&env);
    let out = run(
        &env,
        &["prove-sql-sqlsolver", LEFT, RIGHT, "--backend", "sqlsolver"],
        &home,
        &[],
    );
    out.expect(1);
    assert_eq!(out.json()["reason"], "SQLSolver needs a schema");

    let bad_type = env.write(
        "bad.json",
        r#"{"proj.ds.orders": [["id", "GEOGRAPHY"], "qty"]}"#,
    );
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            LEFT,
            RIGHT,
            "--schema",
            bad_type.to_str().unwrap(),
            "--backend",
            "sqlsolver",
        ],
        &home,
        &[],
    );
    out.expect(1);
    assert!(out.json()["reason"]
        .as_str()
        .unwrap()
        .contains("unsupported type GEOGRAPHY"));

    let not_json = env.write("nope.json", "not json");
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            LEFT,
            RIGHT,
            "--schema",
            not_json.to_str().unwrap(),
        ],
        &home,
        &[],
    );
    out.expect(2);
    assert!(out.stderr.contains("schema"), "{}", out.stderr);
}

#[test]
fn an_unavailable_runtime_is_reported_not_guessed() {
    let env = Env::new();
    let schema = schema(&env);
    let missing = env.path("no-such-home");
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            HARD_LEFT,
            HARD_RIGHT,
            "--schema",
            &schema,
        ],
        &missing,
        &[],
    );
    out.expect(1);
    let reason = out.json()["reason"].as_str().unwrap().to_string();
    assert!(
        reason.contains("SQLSolver: SQLSolver unavailable: sqlsolver.jar not found in "),
        "{reason}"
    );

    // a JAR and libraries but no Java anywhere
    let home = fake_home(&env);
    let mut command = env.command(&["prove-sql-sqlsolver", "--check"]);
    command
        .env("KUMOSQL_SQLSOLVER_HOME", &home)
        .env("KUMOSQL_JAVA", env.path("no-java"))
        .env_remove("JAVA_HOME")
        .env("PATH", env.path("empty-path"));
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("no Java found"), "{text}");
}

#[test]
fn a_run_is_bounded_by_the_timeout_and_a_failed_run_is_reported() {
    let env = Env::new();
    let home = fake_home(&env);
    let schema = schema(&env);
    let started = Instant::now();
    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            LEFT,
            RIGHT,
            "--schema",
            &schema,
            "--backend",
            "sqlsolver",
            "--timeout-s",
            "0.5",
        ],
        &home,
        &[("STUB_MODE", "sleep")],
    );
    out.expect(1);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the timeout did not stop the run"
    );
    assert_eq!(out.json()["reason"], "SQLSolver result: TIMEOUT");

    let out = run(
        &env,
        &[
            "prove-sql-sqlsolver",
            LEFT,
            RIGHT,
            "--schema",
            &schema,
            "--backend",
            "sqlsolver",
        ],
        &home,
        &[("STUB_MODE", "crash")],
    );
    out.expect(1);
    let reason = out.json()["reason"].as_str().unwrap().to_string();
    assert!(
        reason.starts_with("SQLSolver failed: SQLSolver produced no result file (Error: Could not find or load main class"),
        "{reason}"
    );
}

#[test]
fn bad_arguments_exit_2() {
    let env = Env::new();
    let home = fake_home(&env);
    for args in [
        &["prove-sql-sqlsolver"][..],
        &["prove-sql-sqlsolver", "SELECT 1"][..],
        &[
            "prove-sql-sqlsolver",
            "SELECT 1",
            "SELECT 1",
            "--backend",
            "cvc5",
        ][..],
        &[
            "prove-sql-sqlsolver",
            "SELECT 1",
            "SELECT 1",
            "--timeout-s",
            "0",
        ][..],
        &[
            "prove-sql-sqlsolver",
            "SELECT 1",
            "SELECT 1",
            "--timeout-s",
            "99999",
        ][..],
        &[
            "prove-sql-sqlsolver",
            "SELECT 1",
            "SELECT 1",
            "--timeout-s",
            "soon",
        ][..],
        &["prove-sql-sqlsolver", "missing.sql", "SELECT 1"][..],
    ] {
        run(&env, args, &home, &[]).expect(2);
    }
}
