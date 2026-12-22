//! `kumosql plan-refactor` and the architectural steps of `kumosql apply-plan`
//! (`apply_cube_plan`, `replace_stand_in`) through the binary: documents validate against their
//! schemas, the generated plan validates against the plan schema and round-trips through
//! `apply-plan --plan -`, usage tables are never dropped, and nothing is written. Synthetic
//! project with invented names, offline.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{Command, INPUT_FORMATS, PLAN_REQUEST_SCHEMA};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const PAID_CTE: &str = "WITH paid AS (\n  SELECT o.order_id, o.customer_id, o.amount, c.segment\n  FROM ${ref(\"shop\", \"orders\")} AS o\n  JOIN ${ref(\"shop\", \"customers\")} AS c ON o.customer_id = c.customer_id\n  WHERE o.status = 'paid'\n)\n";

fn files() -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = vec![
        ("workflow_settings.yaml", "defaultProject: acme\ndefaultDataset: analytics\n".into()),
        ("definitions/sources/orders.sqlx", "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n".into()),
        ("definitions/sources/customers.sqlx", "config { type: \"declaration\", schema: \"shop\", name: \"customers\" }\n".into()),
        ("definitions/sources/events.sqlx", "config { type: \"declaration\", schema: \"shop\", name: \"events\" }\n".into()),
        ("definitions/marts/sales_by_store.sqlx", "config { type: \"table\" }\nSELECT store_id, SUM(amount) AS net_sales, COUNT(*) AS orders\nFROM ${ref(\"shop\", \"orders\")}\nGROUP BY store_id\n".into()),
        ("definitions/marts/sales_by_customer.sqlx", "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS net_sales\nFROM ${ref(\"shop\", \"orders\")}\nGROUP BY customer_id\n".into()),
        ("definitions/staging/stg_payments.sqlx", "config { type: \"view\" }\nSELECT order_id, amount FROM ${ref(\"shop\", \"events\")} WHERE kind = 'payment'\n".into()),
        ("definitions/legacy/legacy_order_totals.sqlx", "config { type: \"table\" }\nSELECT order_id, SUM(amount) AS total FROM ${ref(\"stg_payments\")} GROUP BY order_id\n".into()),
        ("definitions/core/order_totals.sqlx", "config { type: \"table\" }\nSELECT order_id, amount AS order_total FROM ${ref(\"shop\", \"orders\")}\n".into()),
        ("definitions/marts/big_orders.sqlx", "config { type: \"table\" }\nSELECT t.order_id, t.total FROM ${ref(\"legacy_order_totals\")} AS t WHERE t.total > 100\n".into()),
        ("definitions/marts/unused_report.sqlx", "config { type: \"view\" }\nSELECT customer_id FROM ${ref(\"shop\", \"customers\")}\n".into()),
        ("definitions/marts/dashboard_feed.sqlx", "config { type: \"view\" }\nSELECT customer_id, segment FROM ${ref(\"shop\", \"customers\")}\n".into()),
    ];
    out.push((
        "definitions/marts/vip_paid.sqlx",
        format!("config {{ type: \"table\" }}\n{PAID_CTE}SELECT order_id, amount FROM paid WHERE segment = 'vip'\n"),
    ));
    out.push((
        "definitions/marts/paid_by_segment.sqlx",
        format!("config {{ type: \"table\" }}\n{PAID_CTE}SELECT segment, order_id FROM paid\n"),
    ));
    out
}

const SCHEMA: &str = r#"{
  "acme.shop.orders": {"fields": [{"name": "order_id", "type": "INT64"}, {"name": "customer_id", "type": "INT64"}, {"name": "store_id", "type": "INT64"}, {"name": "amount", "type": "INT64"}, {"name": "status", "type": "STRING"}]},
  "acme.shop.customers": {"fields": [{"name": "customer_id", "type": "INT64"}, {"name": "segment", "type": "STRING"}]},
  "acme.shop.events": {"fields": [{"name": "event_id", "type": "INT64"}, {"name": "order_id", "type": "INT64"}, {"name": "kind", "type": "STRING"}, {"name": "amount", "type": "INT64"}]}
}"#;

const CONTRACT: &str = "schema: kumosql/stand-in/v1\nid: order-totals\nstand_in: analytics.legacy_order_totals\ncanonical: analytics.order_totals\nmode: equivalent\nkey_coverage: exact\nkeys: [order_id]\ncolumn_map:\n  - stand_in: total\n    canonical: order_total\n";

const USAGE: &str = "consumer,consumer_type,table,columns,last_seen,frequency\nCustomer board,bi_workbook,analytics.dashboard_feed,segment,2026-11-12,42\n";

/// A fresh folder with the project, the schema, a contract folder and a usage export.
struct Setup {
    dir: PathBuf,
    project: PathBuf,
}

impl Setup {
    fn new(name: &str) -> Setup {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-architectural-plans")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let project = dir.join("project");
        for (path, text) in files() {
            let target = project.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, text).unwrap();
        }
        fs::create_dir_all(dir.join("stand_ins")).unwrap();
        fs::write(dir.join("stand_ins/order_totals.yaml"), CONTRACT).unwrap();
        fs::write(dir.join("schema.json"), SCHEMA).unwrap();
        fs::write(dir.join("usage.csv"), USAGE).unwrap();
        Setup { dir, project }
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_str().unwrap().to_string()
    }

    fn snapshot(&self) -> BTreeMap<String, String> {
        files()
            .into_iter()
            .map(|(path, _)| {
                (
                    path.to_string(),
                    fs::read_to_string(self.project.join(path)).unwrap(),
                )
            })
            .collect()
    }
}

fn cli(dir: &Path, args: &[String], stdin: Option<&str>) -> (Value, String, Option<i32>) {
    let mut child = Process::new(BIN)
        .args(args)
        .arg("--no-config")
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut input = child.stdin.take().unwrap();
        if let Some(text) = stdin {
            input.write_all(text.as_bytes()).unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    (
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

fn validate(command: Command, doc: &Value) {
    assert_eq!(doc["schema"], command.schema_id());
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{}\n{doc:#}", errors.join("\n"));
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

const KEEP: [&str; 5] = [
    "sales_by_store",
    "sales_by_customer",
    "big_orders",
    "vip_paid",
    "paid_by_segment",
];

fn common(setup: &Setup, admit: &str) -> Vec<String> {
    let mut out = Vec::new();
    for keep in KEEP {
        out.extend(args(&["--keep", keep]));
    }
    out.extend(args(&[
        "--schema",
        &setup.path("schema.json"),
        "--usage",
        &setup.path("usage.csv"),
        "--admit",
        admit,
    ]));
    out
}

fn labels(doc: &Value) -> BTreeMap<String, String> {
    doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["model"]
                    .as_str()
                    .unwrap()
                    .rsplit('.')
                    .next()
                    .unwrap()
                    .to_string(),
                o["label"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn plan_refactor_plans_every_stage_proves_kept_outputs_and_usage_readers_and_writes_nothing() {
    let setup = Setup::new("plan-refactor");
    let before = setup.snapshot();
    let mut command = args(&["plan-refactor", setup.project.to_str().unwrap()]);
    command.extend(common(&setup, "universal,data"));
    // a relative path, so the plan names it the same way for apply-plan run from the same folder
    command.extend(args(&["--stand-ins", "stand_ins"]));
    let (doc, err, code) = cli(&setup.dir, &command, None);
    assert_eq!(code, Some(0), "{err}\n{doc:#}");
    validate(Command::PlanRefactor, &doc);
    assert_eq!(doc["applied"], false);
    assert_eq!(doc["verified"], true, "{:#}", doc["outputs"]);
    let stages: Vec<(String, bool)> = doc["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["stage"].as_str().unwrap().to_string(),
                s["included"] == true,
            )
        })
        .collect();
    assert_eq!(
        stages,
        [
            ("stand_ins".to_string(), true),
            ("cube_plan".to_string(), true),
            ("shared_models".to_string(), true),
            ("dead_upstream".to_string(), true)
        ]
    );
    // every kept output and the usage reader hold; the usage table is never dropped
    let labels = labels(&doc);
    for name in KEEP.iter().chain(&["dashboard_feed"]) {
        assert!(
            matches!(
                labels[*name].as_str(),
                "proven" | "proven_with_assumptions" | "unchanged"
            ),
            "{name}: {labels:?}"
        );
    }
    assert_eq!(doc["usage_exports"], json!(["analytics.dashboard_feed"]));
    let deleted: Vec<&str> = doc["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["action"] == "delete")
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(
        deleted.contains(&"definitions/legacy/legacy_order_totals.sqlx"),
        "{deleted:?}"
    );
    assert!(!deleted.contains(&"definitions/marts/dashboard_feed.sqlx"));
    assert!(doc["assumptions"].as_array().unwrap().iter().any(|a| a
        .as_str()
        .unwrap()
        .starts_with("stand-in contract order-totals")));
    // a dry run: the project is exactly as it was
    assert_eq!(setup.snapshot(), before);

    // the plan validates against the plan schema
    let plan = doc["plan"].clone();
    let standalone: Value = serde_json::from_str(PLAN_REQUEST_SCHEMA).unwrap();
    let validator = jsonschema::validator_for(&standalone).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&plan)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{plan:#}");
    assert_eq!(plan["steps"][0]["stand_ins"], json!(["stand_ins"]));

    // and round-trips through apply-plan --plan - with the same final state and verdicts
    let mut apply = args(&["apply-plan", setup.project.to_str().unwrap(), "--plan", "-"]);
    apply.extend(args(&[
        "--schema",
        &setup.path("schema.json"),
        "--usage",
        &setup.path("usage.csv"),
        "--admit",
        "universal,data",
    ]));
    let (applied, err, code) = cli(&setup.dir, &apply, Some(&plan.to_string()));
    assert_eq!(code, Some(0), "{err}\n{applied:#}");
    validate(Command::ApplyPlan, &applied);
    for key in [
        "keep",
        "verified",
        "verdict",
        "outputs",
        "assumptions",
        "files",
        "changed_files",
        "diff",
        "steps",
    ] {
        assert_eq!(applied[key], doc[key], "{key} differs");
    }
    assert_eq!(applied["applied"], false);
    assert_eq!(setup.snapshot(), before);
}

#[test]
pub(crate) fn apply_plan_refuses_a_stand_in_without_data_admission_and_prints_its_check_sql() {
    let setup = Setup::new("stand-in-refused");
    let plan = json!({"schema": "kumosql/plan/v1", "keep": ["big_orders"],
                      "steps": [{"op": "replace_stand_in"}, {"op": "reduce", "rewrite": false}]});
    let mut command = args(&[
        "apply-plan",
        setup.project.to_str().unwrap(),
        "--plan",
        "-",
        "--schema",
        &setup.path("schema.json"),
        "--stand-ins",
        &setup.path("stand_ins"),
    ]);
    let (doc, err, code) = cli(&setup.dir, &command, Some(&plan.to_string()));
    assert_eq!(code, Some(0), "{err}");
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["steps"][0]["status"], "not_applied");
    assert_eq!(
        doc["stand_in_checks"][0]["reasons"][0]["code"],
        "data_not_admitted"
    );
    assert!(doc["stand_in_checks"][0]["sql"]
        .as_str()
        .unwrap()
        .starts_with("WITH _kumosql_stand_in"));
    assert!(!doc["files"].to_string().contains("legacy_order_totals"));

    // with data admission the readers move and the sweep drops the stand-in's upstream
    command.extend(args(&["--admit", "universal,data"]));
    let (doc, err, code) = cli(&setup.dir, &command, Some(&plan.to_string()));
    assert_eq!(code, Some(0), "{err}");
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["verified"], true, "{:#}", doc["outputs"]);
    assert!(doc.get("stand_in_checks").is_none());
    let deleted = doc["files"].to_string();
    for gone in ["legacy_order_totals", "stg_payments", "sources/events"] {
        assert!(deleted.contains(gone), "{gone}: {deleted}");
    }
}

#[test]
fn apply_plan_with_a_cube_plan_step_and_a_sweep_verifies_against_the_original() {
    let setup = Setup::new("cube-step");
    let plan = json!({"schema": "kumosql/plan/v1", "keep": ["sales_by_store", "sales_by_customer"],
                      "steps": [{"op": "apply_cube_plan"}, {"op": "reduce", "rewrite": false}]});
    let command = args(&[
        "apply-plan",
        setup.project.to_str().unwrap(),
        "--plan",
        "-",
        "--schema",
        &setup.path("schema.json"),
        "--admit",
        "universal",
    ]);
    let (doc, err, code) = cli(&setup.dir, &command, Some(&plan.to_string()));
    assert_eq!(code, Some(0), "{err}");
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["steps"][0]["op"], "apply_cube_plan");
    assert_eq!(doc["steps"][0]["status"], "applied");
    assert_eq!(doc["verified"], true, "{:#}", doc["outputs"]);
    assert!(doc["changed_files"]
        .as_array()
        .unwrap()
        .contains(&json!("definitions/marts/shared_1.sqlx")));
}

#[test]
fn a_spent_max_seconds_budget_reports_a_partial_plan_and_apply_plan_writes_nothing() {
    let setup = Setup::new("budget");
    let before = setup.snapshot();
    let mut command = args(&["plan-refactor", setup.project.to_str().unwrap()]);
    command.extend(common(&setup, "universal,data"));
    command.extend(args(&[
        "--stand-ins",
        "stand_ins",
        "--max-seconds",
        "0.001",
    ]));
    let (doc, err, _) = cli(&setup.dir, &command, None);
    validate(Command::PlanRefactor, &doc);
    assert_eq!(doc["budget_exhausted"], true, "{err}\n{doc:#}");
    assert_eq!(
        doc["skipped_stages"],
        json!(["stand_ins", "cube_plan", "shared_models", "dead_upstream"])
    );
    assert_eq!(doc["plan"], Value::Null);
    assert_eq!(setup.snapshot(), before);

    // apply-plan with --write skips the steps it has no time for and writes nothing
    let plan = json!({"schema": "kumosql/plan/v1", "keep": KEEP, "steps": [{"op": "reduce"}]});
    let mut apply = args(&["apply-plan", setup.project.to_str().unwrap(), "--plan", "-"]);
    apply.extend(args(&[
        "--schema",
        &setup.path("schema.json"),
        "--max-seconds",
        "0.001",
        "--write",
    ]));
    let (doc, err, _) = cli(&setup.dir, &apply, Some(&plan.to_string()));
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["budget_exhausted"], true, "{err}\n{doc:#}");
    assert_eq!(doc["skipped_steps"], json!([1]));
    assert_eq!(doc["steps"][0]["status"], "skipped");
    assert_eq!(doc["applied"], false);
    assert_eq!(setup.snapshot(), before);

    // without the flag neither field appears
    let mut roomy = args(&["apply-plan", setup.project.to_str().unwrap(), "--plan", "-"]);
    roomy.extend(args(&["--schema", &setup.path("schema.json")]));
    let (doc, err, _) = cli(&setup.dir, &roomy, Some(&plan.to_string()));
    validate(Command::ApplyPlan, &doc);
    assert!(doc.get("budget_exhausted").is_none(), "{err}\n{doc:#}");
    assert!(doc.get("skipped_steps").is_none());
}

#[test]
fn bad_stand_in_contracts_are_refused_without_echoing_their_values() {
    let setup = Setup::new("bad-contract");
    fs::write(
        setup.dir.join("stand_ins/order_totals.yaml"),
        CONTRACT.replace("mode: equivalent", "mode: secret_value_xyz"),
    )
    .unwrap();
    let mut command = args(&[
        "plan-refactor",
        setup.project.to_str().unwrap(),
        "--keep",
        "big_orders",
    ]);
    command.extend(args(&["--stand-ins", &setup.path("stand_ins")]));
    let (doc, _, code) = cli(&setup.dir, &command, None);
    assert_ne!(code, Some(0));
    assert!(!doc.to_string().contains("secret_value_xyz"), "{doc}");
    // a missing path is named
    let command = args(&[
        "plan-refactor",
        setup.project.to_str().unwrap(),
        "--keep",
        "big_orders",
        "--stand-ins",
        &setup.path("nowhere"),
    ]);
    let (doc, _, code) = cli(&setup.dir, &command, None);
    assert_ne!(code, Some(0));
    assert_eq!(doc["schema"], "kumosql/error/v1", "{doc}");
}

#[test]
fn plan_refactor_says_what_its_proofs_may_rest_on() {
    let setup = Setup::new("plan-admission");
    let run = |more: &[&str]| {
        let mut command = args(&["plan-refactor", setup.project.to_str().unwrap()]);
        command.extend(args(&["--keep", "big_orders", "--stand-ins", "stand_ins"]));
        command.extend(args(more));
        cli(&setup.dir, &command, None)
    };
    for (more, assertions, declared, check_sql) in [
        (&[][..], false, false, false),
        (&["--assume-assertions"], true, false, false),
        (&["--data", "authorize"], false, true, false),
        (&["--data", "require_check_sql"], false, false, true),
    ] {
        let (doc, err, code) = run(more);
        assert_eq!(code, Some(0), "{more:?}: {err}");
        validate(Command::PlanRefactor, &doc);
        let admission = &doc["fact_admission"];
        assert_eq!(admission["assume_assertions"], assertions, "{more:?}");
        assert_eq!(admission["authorized_facts"], declared, "{more:?}");
        assert_eq!(admission["check_sql"], check_sql, "{more:?}");
        // the stand-in contract is a declared fact
        assert_eq!(doc["stages"][0]["stage"], "stand_ins");
        assert_eq!(doc["stages"][0]["included"], declared, "{more:?}");
    }
    // the manifest is read, and its age is judged at --now only
    fs::write(
        setup.dir.join("contracts.json"),
        r#"{"schema": "kumosql/contracts/v1", "contracts": []}"#,
    )
    .unwrap();
    let (doc, err, code) = run(&["--contracts", "contracts.json", "--now", "1767225600"]);
    assert_eq!(code, Some(0), "{err}");
    validate(Command::PlanRefactor, &doc);
    for bad in [&["--contracts", "nowhere.json"][..], &["--data", "always"]] {
        let (doc, _, code) = run(bad);
        assert_eq!(code, Some(2), "{bad:?}: {doc}");
    }
}

#[test]
fn the_stand_in_format_is_registered_and_plan_refactor_lists_its_inputs() {
    assert!(INPUT_FORMATS.iter().any(|f| f.id == "stand-in-contracts"));
    let (caps, _, _) = cli(Path::new("."), &args(&["capabilities"]), None);
    let entry = caps["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "plan-refactor")
        .unwrap()
        .clone();
    assert!(entry.to_string().contains("stand-in-contracts"), "{entry}");
}
