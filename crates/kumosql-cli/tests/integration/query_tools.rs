//! `optimize`, `canonicalize`, `difference`, `certificate`, `sample-check`, `sample-data`,
//! `prove-backend` and `rewrite-rules`, through the binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const SCHEMA: &str = "CREATE TABLE shop.orders (id INT64, customer_id INT64, status STRING, amount NUMERIC);\nCREATE TABLE shop.customers (id INT64, name STRING);\n";
const FACTS: &str = r#"{"shop.customers": {"unique_keys": [["id"]], "not_null": ["id"]}}"#;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-query-tools")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
        fs::write(dir.join("facts.json"), FACTS).unwrap();
        Folder(dir)
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            // No prover of this computer may answer for a test.
            .env("KUMOSQL_Z3", self.0.join("no-z3"))
            .env("KUMOSQL_SQLSOLVER_HOME", self.0.join("no-solver"))
            .args(args)
            .output()
            .unwrap()
    }

    fn report(&self, command: Command, args: &[&str]) -> Value {
        let out = self.spawn(&[&[command.name()], args].concat());
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(0), "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    /// The error of a refused call: exit status 2, and no text of the query.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(!text.contains("secret"), "{text}");
        text
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn optimize_returns_only_proven_forms() {
    let folder = Folder::new("optimize");
    let nested = "WITH unused AS (SELECT 1 AS x) SELECT o.id FROM (SELECT * FROM shop.orders WHERE status = 'paid') AS o WHERE 1 = 1";
    let document = folder.report(
        Command::Optimize,
        &[nested, "--schema", "schema.sql", "--candidates"],
    );
    assert_eq!(document["changed"], true, "{document:#}");
    let sql = document["sql"].as_str().unwrap();
    assert!(
        !sql.contains("unused") && !sql.contains("1 = 1") && sql.contains("paid"),
        "{sql}"
    );
    let candidates = document["candidates"].as_array().unwrap();
    assert!(candidates.iter().any(|c| c["proven"] == true));

    // The join is redundant only when each customer has at most one row.
    let join =
        "SELECT o.id FROM shop.orders AS o LEFT JOIN shop.customers AS c ON o.customer_id = c.id";
    let without = folder.report(Command::Optimize, &[join, "--schema", "schema.sql"]);
    assert!(without["sql"].as_str().unwrap().contains("customers"));
    let with = folder.report(
        Command::Optimize,
        &[join, "--schema", "schema.sql", "--facts", "facts.json"],
    );
    assert!(
        !with["sql"].as_str().unwrap().contains("customers"),
        "{with:#}"
    );
    let kept = folder.report(
        Command::Optimize,
        &["SELECT id FROM shop.orders", "--no-deletions"],
    );
    assert_eq!(kept["changed"], false);
    assert_eq!(kept["sql"], "SELECT id FROM shop.orders");
    folder.refused(&["optimize", "SELECT FROM secret WHERE"]);
}

#[test]
fn equal_queries_have_one_canonical_form() {
    let folder = Folder::new("canonicalize");
    let form =
        |sql: &str, extra: &[&str]| folder.report(Command::Canonicalize, &[&[sql], extra].concat());
    let a = form(
        "SELECT o.id FROM shop.orders AS o WHERE o.id > 1 AND o.status = 'x'",
        &[],
    );
    let b = form(
        "WITH p AS (SELECT * FROM shop.orders) SELECT z.id FROM p AS z WHERE z.status = 'x' AND 1 < z.id ORDER BY z.id",
        &["--schema", "schema.sql"],
    );
    assert!(a["fingerprint"].is_string(), "{a:#}");
    assert_eq!(a["fingerprint"], b["fingerprint"], "{a:#}\n{b:#}");
    assert_eq!(a["aliases"][0]["table"], "shop.orders");
    let ordered = form(
        "SELECT o.id FROM shop.orders AS o WHERE o.id > 1 AND o.status = 'x' ORDER BY o.id",
        &["--keep-row-order"],
    );
    assert_ne!(a["fingerprint"], ordered["fingerprint"]);
}

#[test]
fn a_certificate_holds_only_for_its_queries_and_schema() {
    let folder = Folder::new("certificate");
    let long = "SELECT id FROM shop.orders WHERE customer_id > 10 AND customer_id > 5";
    let short = "SELECT id FROM shop.orders WHERE customer_id > 10";
    let run = |before: &str, after: &str, more: &[&str]| {
        let args = [&[before, after, "--schema", "schema.sql"], more].concat();
        folder.report(Command::Certificate, &args)
    };
    let made = run(long, short, &["--save", "filter.json"]);
    assert_eq!(made["status"], "certified", "{made:#}");
    assert_eq!(made["rule"], "remove_weaker_conjunct");
    let saved = fs::read_to_string(folder.0.join("filter.json")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&saved).unwrap(),
        made["certificate"]
    );
    assert!(!saved.contains("customer_id") && !saved.contains("shop"));

    let check = ["--check", "filter.json"];
    assert_eq!(run(long, short, &check)["status"], "still_holds");
    let other = "SELECT id FROM shop.orders WHERE customer_id > 10 AND customer_id > 6";
    assert_eq!(run(other, short, &check)["status"], "invalid");
    let unnamed = [&check[..], &["--ignore-names"]].concat();
    assert_eq!(run(long, short, &unnamed)["status"], "invalid");

    // The rules go one way, except between GROUP BY and DISTINCT.
    let back = run(short, long, &["--save", "none.json"]);
    assert_eq!(back["status"], "unsupported");
    assert!(back["reason"].as_str().unwrap().contains("other order"));
    assert!(!folder.0.join("none.json").exists());
    let grouped = "SELECT id FROM shop.orders GROUP BY id";
    let distinct = "SELECT DISTINCT id FROM shop.orders";
    let rule = |a: &str, b: &str| run(a, b, &[])["rule"].clone();
    assert_eq!(rule(grouped, distinct), "group_by_to_distinct");
    assert_eq!(rule(distinct, grouped), "distinct_to_group_by");
    run(grouped, distinct, &["--save", "distinct.json"]);
    let checked = run(grouped, distinct, &["--check", "distinct.json"]);
    assert_eq!(checked["status"], "still_holds");

    // Another column type is another schema, and a file is never replaced.
    fs::write(
        folder.0.join("schema.sql"),
        SCHEMA.replace("amount NUMERIC", "amount FLOAT64"),
    )
    .unwrap();
    assert_eq!(run(long, short, &check)["status"], "invalid");
    let schema = ["--schema", "schema.sql"];
    let again = [
        &["certificate", long, short],
        &schema[..],
        &["--save", "filter.json"],
    ]
    .concat();
    assert!(folder.refused(&again).contains("exists"));
    assert!(folder
        .refused(&["certificate", long, short])
        .contains("--schema"));
    let not_one = [
        &["certificate", long, short],
        &schema[..],
        &["--check", "facts.json"],
    ]
    .concat();
    folder.refused(&not_one);
}

#[test]
fn a_difference_is_a_predicate_with_a_check() {
    let folder = Folder::new("difference");
    let document = folder.report(
        Command::Difference,
        &[
            "SELECT id FROM shop.orders WHERE amount > 10",
            "SELECT id FROM shop.orders WHERE amount > 20",
            "--schema",
            "schema.sql",
            "--rule-name",
            "small_orders",
            "--save-rule",
            "rules.yaml",
        ],
    );
    assert_eq!(document["status"], "except_when", "{document:#}");
    assert_eq!(document["rule"]["name"], "small_orders");
    assert!(document["verifier_sql"].is_string());
    let surface = &document["surface"];
    assert_eq!(surface["kind"], "filter_difference");
    assert_eq!(surface["verified"], true);
    assert!(surface["check_sql"].as_str().unwrap().contains("orders"));

    let same = folder.report(
        Command::Difference,
        &[
            "SELECT id FROM shop.orders WHERE amount > 10",
            "SELECT id FROM shop.orders WHERE 10 < amount",
        ],
    );
    assert_eq!(same["status"], "equivalent");
    assert_eq!(same["surface"], Value::Null);

    // `reconcile` reads the saved rule, and it explains the row that only the left query has.
    fs::write(folder.0.join("old.csv"), "id,amount\n1,15\n2,30\n").unwrap();
    fs::write(folder.0.join("new.csv"), "id,amount\n2,30\n").unwrap();
    let explained = folder.report(
        Command::Reconcile,
        &[
            "--left",
            "old.csv",
            "--right",
            "new.csv",
            "--key",
            "id",
            "--rules",
            "rules.yaml",
        ],
    );
    assert!(
        explained.to_string().contains("small_orders"),
        "{explained:#}"
    );
    let again = folder.refused(&[
        "difference",
        "SELECT id FROM shop.orders WHERE amount > 10",
        "SELECT id FROM shop.orders WHERE amount > 20",
        "--save-rule",
        "rules.yaml",
    ]);
    assert!(again.contains("already exists"));
}

#[test]
fn samples_refute_and_never_prove() {
    let folder = Folder::new("samples");
    let different = folder.report(
        Command::SampleCheck,
        &[
            "SELECT status, COUNT(*) AS n FROM shop.orders GROUP BY status",
            "SELECT status, COUNT(status) AS n FROM shop.orders GROUP BY status",
            "--schema",
            "schema.sql",
        ],
    );
    assert_eq!(different["status"], "different", "{different:#}");
    assert!(different["failing_seed"].is_u64());
    assert_ne!(different["only_left"], different["only_right"]);

    let agreed = folder.report(
        Command::SampleCheck,
        &[
            "SELECT id FROM shop.orders WHERE status IN ('a', 'b')",
            "SELECT id FROM shop.orders WHERE status = 'a' OR status = 'b'",
            "--schema",
            "schema.sql",
            "--seed",
            "3",
            "--seed",
            "4",
        ],
    );
    assert_eq!(agreed["status"], "equivalent");
    assert_eq!(agreed["proof"], false);
    assert_eq!(agreed["seeds_checked"], json!([3, 4]));
}

#[test]
fn sample_data_is_repeatable_and_eval_reads_it() {
    let folder = Folder::new("data");
    let args = [
        "--schema",
        "schema.sql",
        "--facts",
        "facts.json",
        "--seed",
        "7",
        "--rows",
        "5",
    ];
    let first = folder.report(Command::SampleData, &args);
    assert_eq!(first, folder.report(Command::SampleData, &args));
    let customers = &first["data"]["tables"]["shop.customers"];
    assert_eq!(
        customers["columns"][0],
        json!({"name": "id", "type": "INT64"})
    );
    let mut ids: Vec<i64> = customers["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect();
    let made = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), made, "a key repeats");
    assert_eq!(
        first["data"]["tables"]["shop.orders"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    let read = "SELECT COUNT(*) AS n FROM shop.orders";
    for (file, document) in [("report.json", &first), ("tables.json", &first["data"])] {
        fs::write(folder.0.join(file), document.to_string()).unwrap();
        let out = folder.report(Command::Eval, &[read, "--tables", file]);
        assert_eq!(
            out["rows"][0][0].to_string().trim_matches('"'),
            "5",
            "{out:#}"
        );
    }

    let from_query = folder.report(
        Command::SampleData,
        &["SELECT id FROM shop.orders WHERE id > 3"],
    );
    assert_eq!(from_query["data"]["tables"].as_object().unwrap().len(), 1);
    assert!(folder.refused(&["sample-data"]).contains("--schema"));
    folder.refused(&["sample-data", "--schema", "schema.sql", "--null-rate", "2"]);
}

#[test]
fn each_backend_gives_its_own_answer() {
    let folder = Folder::new("backend");
    let left = "SELECT id FROM shop.orders WHERE amount > 10 AND status = 'x'";
    let right = "SELECT id FROM shop.orders WHERE status = 'x' AND amount > 10";
    let ask = |left: &str, right: &str, extra: &[&str]| {
        folder.report(Command::ProveBackend, &[&[left, right], extra].concat())
    };
    assert_eq!(ask(left, right, &[])["status"], "proven");
    let refuted = ask(
        left,
        "SELECT id FROM shop.orders",
        &["--schema", "schema.sql"],
    );
    assert_eq!(refuted["status"], "not_equivalent", "{refuted:#}");
    assert!(refuted["counterexample"]["tables"].is_object());

    let tail = "SELECT p.id, ROW_NUMBER() OVER (ORDER BY p.id) AS n FROM p";
    let parts = ask(
        &format!("WITH p AS ({left}) {tail}"),
        &format!("WITH p AS ({right}) {tail}"),
        &["--backend", "congruence", "--shared-choice"],
    );
    assert!(parts["congruence"]["subtrees"].is_array(), "{parts:#}");

    let shared = ask(
        "SELECT id FROM shop.orders WHERE id > ${lib.start()} AND status = 'x'",
        "SELECT id FROM shop.orders WHERE status = 'x' AND id > ${lib.start()}",
        &["--backend", "shared-templates"],
    );
    assert_eq!(shared["status"], "proven", "{shared:#}");
    assert!(!shared["assumptions"].as_array().unwrap().is_empty());

    let exact = [
        "SELECT a + b + c AS s FROM t",
        "SELECT c + a + b AS s FROM t",
    ];
    assert_ne!(ask(exact[0], exact[1], &[])["status"], "proven");
    assert_eq!(
        ask(exact[0], exact[1], &["--exact-arithmetic"])["status"],
        "proven"
    );

    for backend in ["z3", "sqlsolver"] {
        let missing = ask(
            left,
            right,
            &["--backend", backend, "--schema", "schema.sql"],
        );
        assert_eq!(missing["status"], "unknown", "{missing:#}");
        assert!(missing["reason"].as_str().unwrap().contains("unavailable"));
    }
    folder.refused(&[
        "prove-backend",
        left,
        right,
        "--backend",
        "z3",
        "--facts",
        "facts.json",
    ]);
    folder.refused(&["prove-backend", left, right, "--timeout", "0"]);
}

#[test]
fn the_rules_are_listed() {
    let folder = Folder::new("rules");
    let document = folder.report(Command::RewriteRules, &[]);
    let rules = document["rewrite"].as_array().unwrap();
    assert!(rules
        .iter()
        .any(|r| r["name"] == "remove_unused_ctes" && r["default"] == true));
    for rule in rules {
        folder.report(
            Command::Rewrite,
            &["SELECT 1 AS x", "--rule", rule["name"].as_str().unwrap()],
        );
    }
    assert!(document["optimize"]
        .as_array()
        .unwrap()
        .contains(&json!("merge_filter")));
    assert!(document["fix"].as_array().unwrap().contains(&json!("AM04")));
    let format = document["format"].as_array().unwrap();
    let keywords = format.iter().find(|r| r["code"] == "CP01").unwrap();
    assert_eq!(keywords["name"], "capitalisation.keywords");
    assert!(keywords["groups"]
        .as_array()
        .unwrap()
        .contains(&json!("core")));
}
