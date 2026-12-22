//! `rewrite --schema`, `--facts`, `--contracts` and the `schema` of `kumosql.yaml`, and the
//! per-rule `applied_rules` and `skipped_rules` of its document.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// The LIMIT picks among ties unless `x` is unique, so inlining the CTE needs the key.
const LIMITED: &str = "WITH a AS (SELECT id, x FROM t ORDER BY x LIMIT 5) SELECT a.id FROM a";
const STAR: &str = "SELECT * FROM t WHERE 1 = 1";

struct Run {
    stdout: String,
    stderr: String,
    code: i32,
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-rewrite-inputs")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dir = Dir(dir);
        dir.write(
            "schema.json",
            &json!({"t": {"fields": [
                {"name": "id", "type": "INT64"},
                {"name": "x", "type": "INT64"}
            ]}})
            .to_string(),
        );
        dir.write(
            "facts.json",
            &json!({"t": {"unique_keys": [["x"]], "not_null": ["x"]}}).to_string(),
        );
        dir.write(
            "contracts.json",
            &json!({"schema": "kumosql/contracts/v1", "contracts": [{
                "id": "x_unique",
                "fact": {"kind": "unique", "relation": "t", "columns": ["x"]}
            }]})
            .to_string(),
        );
        dir
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap();
    }

    fn run(&self, args: &[&str], stdin: &[u8]) -> Run {
        let mut child = Command::new(BIN)
            .args(args)
            .current_dir(&self.0)
            .env_remove("RUST_BACKTRACE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("kumosql binary runs");
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        Run {
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
            code: out.status.code().unwrap(),
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn doc(run: &Run) -> Value {
    assert_eq!(
        run.code, 0,
        "stdout: {}\nstderr: {}",
        run.stdout, run.stderr
    );
    let doc: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/rewrite/v1");
    doc
}

#[test]
fn a_key_dependent_rule_is_skipped_until_facts_or_contracts_are_given() {
    let dir = Dir::new("keys");
    let bare = doc(&dir.run(
        &[
            "--no-config",
            "rewrite",
            LIMITED,
            "--rule",
            "inline_single_use_ctes",
        ],
        b"",
    ));
    assert_eq!(bare["status"], "unproven");
    assert_eq!(bare["skipped_rules"][0]["rule"], "inline_single_use_ctes");
    assert_eq!(
        bare["skipped_rules"][0]["unknown_reason"]["code"],
        "nondeterministic"
    );
    assert_eq!(bare["applied_rules"], json!([]));

    for flag in ["--facts", "--contracts"] {
        let file = if flag == "--facts" {
            "facts.json"
        } else {
            "contracts.json"
        };
        let with = doc(&dir.run(
            &[
                "--no-config",
                "rewrite",
                LIMITED,
                "--rule",
                "inline_single_use_ctes",
                "--schema",
                "schema.json",
                flag,
                file,
            ],
            b"",
        ));
        assert_eq!(with["status"], "proven", "{flag}: {with}");
        assert_eq!(
            with["applied_rules"],
            json!(["inline_single_use_ctes"]),
            "{flag}"
        );
        assert_eq!(with["skipped_rules"], json!([]), "{flag}");
        assert!(
            with["assumptions"].to_string().contains("unique"),
            "{flag}: {with}"
        );
    }
}

#[test]
pub(crate) fn schema_flag_stdin_and_config_file_all_reach_the_prover() {
    let dir = Dir::new("schema");
    let marker = "exactly its declared columns";
    let args = ["rewrite", STAR, "--rule", "remove_trivial_predicates"];

    let none = doc(&dir.run(&[&["--no-config"][..], &args].concat(), b""));
    assert!(!none["assumptions"].to_string().contains(marker), "{none}");

    let flag = doc(&dir.run(
        &[&["--no-config"][..], &args, &["--schema", "schema.json"]].concat(),
        b"",
    ));
    assert!(flag["assumptions"].to_string().contains(marker), "{flag}");

    let stdin = fs::read(dir.0.join("schema.json")).unwrap();
    let piped = doc(&dir.run(
        &[&["--no-config"][..], &args, &["--schema", "-"]].concat(),
        &stdin,
    ));
    assert_eq!(piped, flag);

    // the schema of kumosql.yaml is the default, and a flag beats it
    dir.write("kumosql.yaml", "schema: schema.json\n");
    let configured = doc(&dir.run(&args, b""));
    assert!(
        configured["assumptions"].to_string().contains(marker),
        "{configured}"
    );
    assert_eq!(configured["config"]["path"], "kumosql.yaml");
    dir.write(
        "other.json",
        &json!({"u": {"fields": [{"name": "a", "type": "INT64"}]}}).to_string(),
    );
    let overridden = doc(&dir.run(&[&args[..], &["--schema", "other.json"]].concat(), b""));
    assert!(
        !overridden["assumptions"].to_string().contains(marker),
        "{overridden}"
    );
    // --no-config turns the file off
    let off = doc(&dir.run(&[&["--no-config"][..], &args].concat(), b""));
    assert!(!off["assumptions"].to_string().contains(marker), "{off}");
}

#[test]
fn bad_inputs_fail_without_quoting_them() {
    let dir = Dir::new("bad");
    dir.write("bad.json", "not json hunter2");
    for flag in ["--schema", "--facts", "--contracts"] {
        let run = dir.run(
            &["--no-config", "rewrite", "SELECT 1", flag, "bad.json"],
            b"",
        );
        assert_ne!(run.code, 0, "{flag}");
        assert!(
            run.stdout.contains("kumosql/error/v1"),
            "{flag}: {}",
            run.stdout
        );
        assert!(
            !run.stdout.contains("hunter2") && !run.stderr.contains("hunter2"),
            "{flag}"
        );
    }
}
