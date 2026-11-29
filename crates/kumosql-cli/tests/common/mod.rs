//! Shared helpers for the end-to-end tests: every test spawns the real `kumosql` binary in its own
//! temporary folder with its own `KUMOSQL_HOME`, so tests run in parallel and never touch the
//! user's saved settings, scopes, equivalences or profiles.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

pub const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// The outcome of one run.
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    fn from(output: Output) -> Run {
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Standard output parsed as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}):\n{}\nstderr:\n{}",
                self.stdout, self.stderr
            )
        })
    }

    #[track_caller]
    pub fn expect(&self, code: i32) -> &Run {
        assert_eq!(
            self.code, code,
            "expected exit {code}, got {}\nstdout:\n{}\nstderr:\n{}",
            self.code, self.stdout, self.stderr
        );
        self
    }
}

/// A temporary working folder with its own KumoSQL data folder.
pub struct Env {
    pub dir: TempDir,
    pub home: PathBuf,
}

impl Env {
    pub fn new() -> Env {
        let dir = tempfile::Builder::new()
            .prefix("kumosql-cli-e2e-")
            .tempdir()
            .expect("temp dir");
        let home = dir.path().join("kumosql-home");
        std::fs::create_dir_all(&home).unwrap();
        Env { dir, home }
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    /// Write `text` to `relative` (folders created) and return its path.
    pub fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).unwrap()
    }

    /// The binary, run in the temporary folder with the isolated data folder.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(self.dir.path())
            .env("KUMOSQL_HOME", &self.home)
            .env_remove("KUMOSQL_SMOKE_REPO");
        command
    }

    pub fn run(&self, args: &[&str]) -> Run {
        let output = self
            .command(args)
            .stdin(Stdio::null())
            .output()
            .expect("run kumosql");
        Run::from(output)
    }

    /// Run with `input` on standard input.
    pub fn run_with_stdin(&self, args: &[&str], input: &str) -> Run {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn kumosql");
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
        }
        Run::from(child.wait_with_output().unwrap())
    }

    /// Every file under `relative` with its text, to show a command left a folder untouched.
    pub fn snapshot(&self, relative: &str) -> BTreeMap<String, String> {
        fn visit(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    visit(&path, root, out);
                } else {
                    let key = path.strip_prefix(root).unwrap().display().to_string();
                    out.insert(key, std::fs::read_to_string(&path).unwrap_or_default());
                }
            }
        }
        let root = self.path(relative);
        let mut out = BTreeMap::new();
        visit(&root, &root, &mut out);
        out
    }

    /// The Dataform fixture: a declared source, a staging view, a table and an exact copy of it.
    ///
    /// ```text
    /// p.raw.orders -> p.staging.stg_orders -> p.analytics.order_totals
    ///                                     \-> p.analytics.order_totals_copy
    /// ```
    pub fn project(&self, name: &str) -> PathBuf {
        self.write(&format!("{name}/workflow_settings.yaml"), SETTINGS);
        self.write(&format!("{name}/definitions/orders.sqlx"), ORDERS);
        self.write(
            &format!("{name}/definitions/stg_orders.sqlx"),
            "config { type: \"view\", schema: \"staging\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE amount > 0\n",
        );
        self.write(
            &format!("{name}/definitions/order_totals.sqlx"),
            "config { type: \"table\" }\nSELECT status, SUM(amount) AS total FROM ${ref(\"stg_orders\")} GROUP BY status\n",
        );
        self.write(
            &format!("{name}/definitions/order_totals_copy.sqlx"),
            "config { type: \"table\" }\nSELECT status, SUM(amount) AS total FROM ${ref(\"stg_orders\")} GROUP BY status\n",
        );
        self.path(name)
    }

    /// The columns of the fixture's declared source.
    pub fn source_schema(&self) -> PathBuf {
        self.write(
            "schema.json",
            r#"{"p.raw.orders": {"id": "INT64", "amount": "FLOAT64", "status": "STRING"}}"#,
        )
    }

    /// Two CSV tables that differ in one amount (row 3: 4 against 4.5).
    pub fn order_files(&self) -> (PathBuf, PathBuf) {
        (
            self.write(
                "left.csv",
                "id,amount,status\n1,2.5,open\n2,,closed\n3,4,open\n",
            ),
            self.write(
                "right.csv",
                "id,amount,status\n1,2.5,open\n2,,closed\n3,4.5,open\n",
            ),
        )
    }
}

pub const SETTINGS: &str = "defaultProject: p\ndefaultDataset: analytics\ndefaultLocation: US\n";
pub const ORDERS: &str =
    "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n";

/// Every subcommand of the unified binary.
pub const COMMANDS: [&str; 38] = [
    "lift-subqueries",
    "prove-sql-equivalent",
    "prove-sql-smt",
    "prove-sql-sqlsolver",
    "rewrite-sql",
    "pipeline-report",
    "dry-run",
    "compare-outputs",
    "ui",
    "scopes",
    "change-report",
    "ci-check",
    "evidence-summary",
    "workflow-configs",
    "smoke",
    "incremental-report",
    "prove-tables",
    "consolidate-tables",
    "equivalence",
    "refactor",
    "minimize-tables",
    "reduce-project",
    "shared-model",
    "profile-table",
    "profile-mcp",
    "mcp",
    "reconcile",
    "rules",
    "eval",
    "q",
    "workbook",
    "notebook",
    "assets",
    "rename-asset",
    "sqlx-config",
    "check-malloy",
    "definition-conflicts",
    "key-check",
];

/// A fixture file of the kumosql-assets crate's own tests (a Tableau workbook, a notebook).
pub fn assets_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("kumosql-assets")
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Run with raw `input` bytes on standard input (for byte-order marks and text that is not UTF-8).
pub fn run_with_bytes(env: &Env, args: &[&str], input: &[u8]) -> Run {
    let mut child = env
        .command(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kumosql");
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input).unwrap();
    }
    Run::from(child.wait_with_output().unwrap())
}

/// Send JSON-RPC lines to an MCP server command, close its input and return every answer.
pub fn mcp_session(env: &Env, args: &[&str], requests: &[Value]) -> (Vec<Value>, Run) {
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let run = env.run_with_stdin(args, &input);
    let answers = run
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}")))
        .collect();
    (answers, run)
}

/// A WHERE clause whose predicate search takes the prover seconds in a debug build, so a limit
/// of a few hundred milliseconds cuts it, and a proof that holds it takes far longer than 1 ms.
pub fn slow_where() -> String {
    (1..=14)
        .map(|i| format!("(c{i} < c{n} OR c{n} < c{i} OR c{i} = c{n})", n = i + 1))
        .collect::<Vec<_>>()
        .join(" AND ")
}
