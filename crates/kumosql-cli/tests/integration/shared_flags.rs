//! Options that sibling commands share: each one here was missing from the command that runs it,
//! and each test sees it change the command's report. Synthetic `shop` projects, offline.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const CONGRUENCE: [&str; 2] = ["--congruence", "--shared-choice"];

/// What a step proved only by congruence with `--shared-choice` says: proved, never admitted.
/// (A rejected move's `why` is cut off before the assumption itself.)
const REFUSED: &str = "proved, but automatic use does not admit the proof";
const UNSTABLE: &str = "not proven stable";

fn dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-flag-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".git")).unwrap();
    for (path, text) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    dir
}

fn cli(dir: &Path, args: &[&str], flags: &[&str]) -> (Value, String, Option<i32>) {
    let out = Process::new(BIN)
        .args(args)
        .args(flags)
        .current_dir(dir)
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

fn run(dir: &Path, args: &[&str], flags: &[&str]) -> Value {
    let (doc, err, code) = cli(dir, args, flags);
    assert_eq!(code, Some(0), "{args:?} {flags:?}\n{err}\n{doc:#}");
    doc
}

/// The `reason` or `why` texts of one list of the document.
fn texts(doc: &Value, list: &str, field: &str) -> String {
    doc[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list}: {doc:#}"))
        .iter()
        .filter_map(|item| item[field].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `ORDER BY` inside the array subquery is tie-dependent for the prover, so an edit beside it is
/// proved only by congruence with `--shared-choice`.
const TIED: &str = "SELECT account_id, ARRAY(SELECT AS STRUCT tag FROM UNNEST(tags) tag ORDER BY tag) AS t FROM shop.orders";

/// Every command that proves a project edit: the flag changes why the edit is not applied.
fn assert_congruence_reaches(dir: &Path, args: &[&str], list: &str, field: &str) {
    let without = texts(&run(dir, args, &[]), list, field);
    assert!(without.contains(UNSTABLE), "{args:?}: {without}");
    assert!(!without.contains(REFUSED), "{args:?}: {without}");
    let with = texts(&run(dir, args, &CONGRUENCE), list, field);
    assert!(with.contains(REFUSED), "{args:?}: {with}");
}

#[test]
pub(crate) fn congruence_reaches_minimize() {
    let report = format!(
        "WITH x AS ({TIED}), spend AS (SELECT account_id, total FROM (SELECT account_id, total \
         FROM totals) AS w WHERE TRUE) SELECT x.account_id, x.t, spend.total FROM x LEFT JOIN \
         spend USING (account_id)"
    );
    let tables = json!({
        "totals": "SELECT account_id, SUM(amount) AS total FROM shop.refunds GROUP BY account_id",
        "report": report,
    })
    .to_string();
    let dir = dir("minimize", &[("tables.json", &tables)]);
    assert_congruence_reaches(
        &dir,
        &["minimize", "tables.json", "--protect", "report"],
        "rejected_moves",
        "why",
    );
}

#[test]
pub(crate) fn congruence_reaches_reduce() {
    let report = format!(
        "config {{ type: \"table\" }}\nWITH x AS ({}), spend AS (SELECT account_id, total FROM \
         (SELECT account_id, total FROM ${{ref(\"totals\")}}) AS w WHERE TRUE) SELECT \
         x.account_id, x.t, spend.total FROM x LEFT JOIN spend USING (account_id)\n",
        TIED.replace("shop.orders", "${ref(\"orders\")}")
    );
    let dir = dir(
        "reduce",
        &[
            (
                "definitions/orders.sqlx",
                "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n",
            ),
            (
                "definitions/refunds.sqlx",
                "config { type: \"declaration\", schema: \"shop\", name: \"refunds\" }\n",
            ),
            (
                "definitions/totals.sqlx",
                "config { type: \"view\" }\nSELECT account_id, SUM(amount) AS total FROM ${ref(\"refunds\")} GROUP BY account_id\n",
            ),
            ("definitions/report.sqlx", &report),
        ],
    );
    assert_congruence_reaches(
        &dir,
        &["reduce", ".", "--keep", "report"],
        "rejected_moves",
        "why",
    );
}

#[test]
pub(crate) fn congruence_reaches_verify_and_apply_plan() {
    let report = |filter: &str| {
        format!(
            "config {{ type: \"table\" }}\nWITH latest AS (SELECT account_id, status, updated_at \
             FROM ${{ref(\"accounts\")}} QUALIFY ROW_NUMBER() OVER (PARTITION BY account_id ORDER \
             BY updated_at) = 1), spend AS (SELECT account_id, SUM(amount) AS total FROM \
             ${{ref(\"orders\")}} WHERE {filter} GROUP BY account_id) SELECT latest.account_id, \
             latest.status, spend.total FROM latest LEFT JOIN spend ON spend.account_id = \
             latest.account_id\n"
        )
    };
    let (before, after) = (report("amount > 0"), report("0 < amount"));
    let accounts = "config { type: \"declaration\", schema: \"shop\", name: \"accounts\" }\n";
    let orders = "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n";
    let plan = json!({
        "schema": "kumosql/plan/v1",
        "keep": ["report"],
        "steps": [{ "op": "edit", "files": { "definitions/report.sqlx": after } }],
    })
    .to_string();
    let dir = dir(
        "verify",
        &[
            ("base/definitions/accounts.sqlx", accounts),
            ("base/definitions/orders.sqlx", orders),
            ("base/definitions/report.sqlx", &before),
            ("head/definitions/accounts.sqlx", accounts),
            ("head/definitions/orders.sqlx", orders),
            ("head/definitions/report.sqlx", &after),
            ("plan.json", &plan),
        ],
    );
    assert_congruence_reaches(
        &dir,
        &[
            "verify", "--base", "base", "--head", "head", "--keep", "report",
        ],
        "outputs",
        "reason",
    );
    assert_congruence_reaches(
        &dir,
        &["apply-plan", "base", "--plan", "plan.json"],
        "outputs",
        "reason",
    );
}

#[test]
fn shared_choice_needs_congruence() {
    let dir = dir("shared-choice", &[]);
    for args in [
        &["minimize", "tables.json"][..],
        &["reduce", "."],
        &["verify", "--base", "a", "--head", "b"],
        &["apply-plan", ".", "--plan", "plan.json"],
        &["plan-refactor", "."],
    ] {
        let (doc, err, code) = cli(&dir, args, &["--shared-choice"]);
        assert_eq!(code, Some(2), "{args:?}: {err}");
        assert!(doc.to_string().contains("--congruence"), "{args:?}: {doc}");
    }
}

/// `apply-plan` leaves a generated file alone when kumosql.yaml widens the header that is searched
/// for the marker, as `reduce` does.
#[test]
fn generated_header_lines_reaches_apply_plan() {
    let generated = format!(
        "{}-- Generated from specs/unused.yaml. Do not edit.\nSELECT id FROM shop.orders\n",
        "-- preamble\n".repeat(60)
    );
    let plan = json!({
        "schema": "kumosql/plan/v1",
        "keep": ["report"],
        "steps": [{ "op": "reduce", "rewrite": false }],
    })
    .to_string();
    let dir = dir(
        "generated",
        &[
            ("kumosql.yaml", "generated_header_lines: 100\n"),
            ("specs/unused.yaml", "name: unused\n"),
            (
                "definitions/report.sqlx",
                "config { type: \"table\" }\nSELECT id FROM shop.orders\n",
            ),
            ("definitions/unused.sqlx", &generated),
            ("plan.json", &plan),
        ],
    );
    let args = ["apply-plan", ".", "--plan", "plan.json", "--write"];
    let kept = run(&dir, &args, &[]);
    assert!(dir.join("definitions/unused.sqlx").exists(), "{kept:#}");
    let removed = run(&dir, &args, &["--no-config"]);
    assert!(!dir.join("definitions/unused.sqlx").exists(), "{removed:#}");
}

#[test]
pub(crate) fn query_containment_reads_a_schema() {
    let dir = dir(
        "containment",
        &[(
            "schema.sql",
            "CREATE TABLE t (id INT64 NOT NULL, amount INT64 NOT NULL);\n",
        )],
    );
    let args = [
        "query-containment",
        "SELECT id FROM t WHERE amount > 1",
        "SELECT id FROM t",
    ];
    let reasons = |doc: &Value| doc["admission"]["reasons"].to_string();
    let without = run(&dir, &args, &[]);
    assert!(
        reasons(&without).contains("external_premise"),
        "{without:#}"
    );
    let with = run(&dir, &args, &["--schema", "schema.sql"]);
    assert!(!reasons(&with).contains("external_premise"), "{with:#}");
}
