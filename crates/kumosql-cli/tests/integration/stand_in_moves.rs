//! `--stand-ins` on `reduce`, `verify` and `apply-plan`, and `stand_ins` in `kumosql.yaml`: the
//! readers of a stand-in table move onto its canonical table only with `--admit data`, every
//! refusal carries the contract's check SQL, and every document validates against its schema.
//! A synthetic `shop` project with invented names, offline.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const CONTRACT: &str = r#"{
  "schema": "kumosql/stand-in/v1",
  "id": "legacy_orders",
  "stand_in": "legacy_orders_mart",
  "canonical": "canonical_orders",
  "mode": "equivalent",
  "key_coverage": "exact",
  "keys": ["line_id"],
  "column_map": [
    {"stand_in": "ord_id", "canonical": "order_id"},
    {"stand_in": "gross_amt", "canonical": "total_amount"},
    {"stand_in": "region", "canonical": "region"}
  ]
}"#;

const MART_REVENUE: &str = "config { type: \"table\" }\nSELECT ord_id, SUM(gross_amt) AS revenue\nFROM ${ref(\"legacy_orders_mart\")}\nGROUP BY ord_id\n";

/// A folder that looks like a repository root, with the project in `proj/` and the contract in
/// `contracts/`, next to an unrelated JSON file that loading skips.
fn repo(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-stand-in-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let files: [(&str, &str); 9] = [
        ("proj/workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
        (
            "proj/definitions/sources/orders.sqlx",
            "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"orders\" }\n",
        ),
        (
            "proj/definitions/sources/events.sqlx",
            "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"events\" }\n",
        ),
        (
            "proj/definitions/stg_legacy_orders.sqlx",
            "config { type: \"view\" }\nSELECT line_id, order_id AS ord_id, amount AS gross_amt, region\nFROM ${ref(\"orders\")}\nWHERE status = 'paid'\n",
        ),
        (
            "proj/definitions/legacy_orders_mart.sqlx",
            "config { type: \"table\" }\nSELECT line_id, ord_id, gross_amt, region\nFROM ${ref(\"stg_legacy_orders\")}\n",
        ),
        (
            "proj/definitions/canonical_orders.sqlx",
            "config { type: \"table\" }\nSELECT line_id, order_id, amount AS total_amount, region\nFROM ${ref(\"events\")}\nWHERE event_type = 'order'\n",
        ),
        ("proj/definitions/mart_revenue.sqlx", MART_REVENUE),
        ("contracts/legacy_orders.json", CONTRACT),
        ("contracts/notes.json", "{\"title\": \"not a contract\"}"),
    ];
    for (path, text) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    fs::create_dir_all(dir.join(".git")).unwrap();
    dir
}

fn cli(dir: &Path, args: &[&str]) -> (Value, String, Option<i32>) {
    let out = Process::new(BIN)
        .args(args)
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

fn validate(command: Command, doc: &Value) {
    assert_eq!(doc["schema"], command.schema_id());
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{}\n{doc:#}", errors.join("\n"));
}

fn removed(doc: &Value) -> Vec<String> {
    doc["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["model"].as_str().unwrap().to_string())
        .collect()
}

fn codes(doc: &Value) -> Vec<String> {
    doc["stand_in_checks"]
        .as_array()
        .map(|c| {
            c.iter()
                .map(|e| e["reasons"][0]["code"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

const REDUCE: [&str; 6] = [
    "reduce",
    "proj",
    "--keep",
    "mart_revenue",
    "--no-rewrite",
    "--stand-ins",
];

#[test]
pub(crate) fn reduce_moves_the_reader_only_with_data_admission() {
    let dir = repo("reduce");
    let mut args = REDUCE.to_vec();
    args.push("contracts");
    let (refused, err, code) = cli(&dir, &args);
    assert_eq!(code, Some(0), "{err}\n{refused}");
    validate(Command::Reduce, &refused);
    assert_eq!(codes(&refused), ["data_not_admitted"]);
    let check = &refused["stand_in_checks"][0];
    assert!(check["reasons"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("--admit data"));
    assert!(check["sql"]
        .as_str()
        .unwrap()
        .contains("_kumosql_canonical"));
    assert!(refused.get("stand_in_rewrites").is_none());
    assert!(!removed(&refused).contains(&"p.d.legacy_orders_mart".to_string()));

    args.extend(["--admit", "data"]);
    let (moved, err, code) = cli(&dir, &args);
    assert_eq!(code, Some(0), "{err}\n{moved}");
    validate(Command::Reduce, &moved);
    assert_eq!(moved["verified"], true, "{moved:#}");
    let rewrite = &moved["stand_in_rewrites"][0];
    assert_eq!(rewrite["contract"], "legacy_orders");
    assert_eq!(rewrite["category"], "data");
    let gone = removed(&moved);
    assert!(
        gone.contains(&"p.d.legacy_orders_mart".to_string()),
        "{gone:?}"
    );
    assert!(
        gone.contains(&"p.d.stg_legacy_orders".to_string()),
        "{gone:?}"
    );
    // a dry run: nothing is written
    assert_eq!(
        fs::read_to_string(dir.join("proj/definitions/mart_revenue.sqlx")).unwrap(),
        MART_REVENUE
    );
    // a contract may use logical names, which `--logical-tables` maps to tables
    let logical = CONTRACT
        .replace("legacy_orders_mart", "old_sales")
        .replace("canonical_orders", "sales");
    fs::write(dir.join("logical.json"), logical).unwrap();
    fs::write(
        dir.join("names.yaml"),
        "old_sales: p.d.legacy_orders_mart\nsales: p.d.canonical_orders\n",
    )
    .unwrap();
    let mut by_name = REDUCE.to_vec();
    by_name.extend(["logical.json", "--admit", "data"]);
    let (unknown, _, _) = cli(&dir, &by_name);
    assert!(unknown.get("stand_in_rewrites").is_none(), "{unknown:#}");
    by_name.extend(["--logical-tables", "names.yaml"]);
    let (named, err, code) = cli(&dir, &by_name);
    assert_eq!(code, Some(0), "{err}\n{named}");
    validate(Command::Reduce, &named);
    assert_eq!(removed(&named), gone);
    // the contract file named directly gives the same rewrite
    let mut direct = REDUCE.to_vec();
    direct.extend(["contracts/legacy_orders.json", "--admit", "data"]);
    let (again, _, _) = cli(&dir, &direct);
    assert_eq!(again["stand_in_rewrites"], moved["stand_in_rewrites"]);
    // a file without a contract schema named directly is a bad input, not echoed
    let mut bad = REDUCE.to_vec();
    bad.push("contracts/notes.json");
    let (_, err, code) = cli(&dir, &bad);
    assert_eq!(code, Some(2), "{err}");
    assert!(!err.contains("not a contract"), "{err}");
}

#[test]
fn kumosql_yaml_names_the_stand_ins() {
    let dir = repo("config");
    fs::write(dir.join("kumosql.yaml"), "stand_ins:\n  - contracts\n").unwrap();
    let (doc, err, code) = cli(
        &dir,
        &[
            "reduce",
            "proj",
            "--keep",
            "mart_revenue",
            "--no-rewrite",
            "--admit",
            "data",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::Reduce, &doc);
    assert_eq!(doc["stand_in_rewrites"][0]["contract"], "legacy_orders");
    // a contract among semantic.contracts is read as well
    fs::write(
        dir.join("kumosql.yaml"),
        "semantic:\n  contracts:\n    - contracts/legacy_orders.json\n",
    )
    .unwrap();
    let (doc, err, code) = cli(
        &dir,
        &[
            "reduce",
            "proj",
            "--keep",
            "mart_revenue",
            "--no-rewrite",
            "--admit",
            "data",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    assert_eq!(doc["stand_in_rewrites"][0]["contract"], "legacy_orders");
    let (config, err, code) = cli(&dir, &["config"]);
    assert_eq!(code, Some(0), "{err}");
    validate(Command::Config, &config);
}

#[test]
pub(crate) fn verify_proves_a_moved_reader_with_the_data_assumption() {
    let dir = repo("verify");
    let head = dir.join("head");
    fs::create_dir_all(&head).unwrap();
    copy(&dir.join("proj"), &head);
    fs::write(
        head.join("definitions/mart_revenue.sqlx"),
        "config { type: \"table\" }\nSELECT order_id AS ord_id, SUM(total_amount) AS revenue\nFROM ${ref(\"canonical_orders\")}\nGROUP BY order_id\n",
    )
    .unwrap();
    let base_args = [
        "verify",
        "--base",
        "proj",
        "--head",
        "head",
        "--keep",
        "mart_revenue",
        "--stand-ins",
        "contracts",
    ];
    let (refused, err, code) = cli(&dir, &base_args);
    assert_eq!(code, Some(0), "{err}\n{refused}");
    validate(Command::Verify, &refused);
    assert_eq!(refused["verified"], false);
    assert_eq!(codes(&refused), ["data_not_admitted"]);

    let mut admitted = base_args.to_vec();
    admitted.extend(["--admit", "data"]);
    let (doc, err, code) = cli(&dir, &admitted);
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::Verify, &doc);
    assert_eq!(doc["verified"], true, "{doc:#}");
    let output = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["model"] == "p.d.mart_revenue")
        .unwrap();
    assert_eq!(output["label"], "proven_with_assumptions");
    assert!(output["assumptions"].as_array().unwrap().iter().any(|a| a
        .as_str()
        .unwrap()
        .contains("stand-in contract legacy_orders")));
}

#[test]
fn apply_plan_replaces_the_stand_in_then_reduces() {
    let dir = repo("plan");
    fs::write(
        dir.join("contracts/plan.json"),
        r#"{
  "schema": "kumosql/plan/v1",
  "keep": ["mart_revenue"],
  "steps": [
    {"op": "replace_stand_in", "contract": "legacy_orders", "stand_ins": ["contracts/legacy_orders.json"]},
    {"op": "reduce", "rewrite": false}
  ]
}"#,
    )
    .unwrap();
    let args = ["apply-plan", "proj", "--plan", "contracts/plan.json"];
    let (refused, err, code) = cli(&dir, &args);
    assert_eq!(code, Some(0), "{err}\n{refused}");
    validate(Command::ApplyPlan, &refused);
    assert_eq!(refused["steps"][0]["op"], "replace_stand_in");
    assert_eq!(refused["steps"][0]["status"], "not_applied");

    let mut admitted = args.to_vec();
    admitted.extend(["--admit", "data"]);
    let (doc, err, code) = cli(&dir, &admitted);
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert_ne!(doc["steps"][0]["status"], "not_applied", "{doc:#}");
    let detail = &doc["steps"][0]["detail"];
    assert_eq!(detail["stand_in_rewrites"][0]["contract"], "legacy_orders");
    assert_eq!(doc["stand_in_rewrites"], detail["stand_in_rewrites"]);
    assert_eq!(
        doc["outputs"][0]["label"], "proven_with_assumptions",
        "{doc:#}"
    );
    let changed = doc["files"].as_array().unwrap();
    assert!(changed
        .iter()
        .any(|f| f["path"] == "definitions/legacy_orders_mart.sqlx" && f["action"] == "delete"));
}

#[test]
fn plan_refactor_reads_stand_ins_from_kumosql_yaml() {
    let dir = repo("plan-refactor");
    fs::write(dir.join("kumosql.yaml"), "stand_ins:\n  - contracts\n").unwrap();
    let (doc, err, code) = cli(
        &dir,
        &[
            "plan-refactor",
            "proj",
            "--keep",
            "mart_revenue",
            "--admit",
            "data",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::PlanRefactor, &doc);
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert_eq!(doc["plan"]["steps"][0]["op"], "replace_stand_in", "{doc:#}");
}

#[test]
pub(crate) fn plan_refactor_takes_the_tie_premise() {
    let dir = repo("plan-refactor-ties");
    // a window with ties over the stand-in: the move leaves it as it was
    let ranked = "config { type: \"table\" }\nSELECT ord_id, gross_amt\nFROM ${ref(\"legacy_orders_mart\")}\nQUALIFY ROW_NUMBER() OVER (PARTITION BY region ORDER BY gross_amt) = 1\n";
    fs::write(dir.join("proj/definitions/mart_revenue.sqlx"), ranked).unwrap();
    let plan = |extra: &[&str]| {
        let args = [
            "plan-refactor",
            "proj",
            "--keep",
            "mart_revenue",
            "--stand-ins",
            "contracts",
            "--admit",
            "universal,data",
        ];
        let (doc, err, code) = cli(&dir, &[&args[..], extra].concat());
        assert_eq!(code, Some(0), "{err}\n{doc}");
        validate(Command::PlanRefactor, &doc);
        doc
    };
    let moved = |doc: &Value| {
        doc["changed_files"]
            .to_string()
            .contains("definitions/mart_revenue.sqlx")
    };
    let off = plan(&[]);
    assert!(!moved(&off), "{off:#}");
    let on = plan(&["--same-tie-breaking"]);
    assert!(moved(&on), "{on:#}");
    assert_eq!(on["verdict"], "proven_with_assumptions", "{on:#}");
}

#[test]
pub(crate) fn plan_refactor_takes_congruence_and_shared_choice() {
    let dir = repo("plan-refactor-congruence");
    // the move changes one CTE; the window with ties sits in another
    let report = "config { type: \"table\" }\nWITH latest AS (SELECT order_id, status FROM ${ref(\"orders\")} QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at) = 1), spend AS (SELECT ord_id, SUM(gross_amt) AS total FROM ${ref(\"legacy_orders_mart\")} GROUP BY ord_id) SELECT latest.order_id, latest.status, spend.total FROM latest LEFT JOIN spend ON spend.ord_id = latest.order_id\n";
    fs::write(dir.join("proj/definitions/mart_revenue.sqlx"), report).unwrap();
    let why = |extra: &[&str]| {
        let args = [
            "plan-refactor",
            "proj",
            "--keep",
            "mart_revenue",
            "--stand-ins",
            "contracts",
            "--admit",
            "universal,data",
        ];
        let (doc, err, code) = cli(&dir, &[&args[..], extra].concat());
        assert_eq!(code, Some(0), "{err}\n{doc}");
        validate(Command::PlanRefactor, &doc);
        // no admission category covers a shared choice, so the move is never applied
        assert_eq!(doc["unproven"][0]["stage"], "stand_ins", "{doc:#}");
        doc["unproven"][0]["unproved"][0]["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    for extra in [&[][..], &["--congruence"]] {
        let off = why(extra);
        assert!(off.contains("not proven stable"), "{extra:?}: {off}");
    }
    let on = why(&["--congruence", "--shared-choice"]);
    assert!(on.contains("proved, but automatic use"), "{on}");
    assert!(on.contains("same arbitrary choice"), "{on}");
}

fn copy(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}
