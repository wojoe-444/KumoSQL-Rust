//! The documents of the CI gates and the `baseline` commands validate against their schemas, with
//! the gates tripped and passed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn cli(args: &[&str]) -> (Value, i32) {
    let out = Process::new(BIN).args(args).output().unwrap();
    let doc = serde_json::from_slice(&out.stdout).unwrap();
    (doc, out.status.code().unwrap())
}

fn validate(command: Command, doc: &Value) {
    assert_eq!(doc["schema"], command.schema_id());
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    assert_eq!(schema["properties"]["schema"]["const"], doc["schema"]);
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-baseline-gates-schema")
        .join(format!("{name}-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const STG: &str = "config { type: \"table\", schema: \"shop\" }\nSELECT order_id, customer_id, amount, status FROM acme.raw.orders WHERE status != 'void'\n";
const SALES: &str = "config { type: \"table\", schema: \"reporting\" }\nSELECT customer_id, SUM(amount) AS total FROM ${ref(\"stg_orders\")} WHERE status != 'void' GROUP BY customer_id\n";

fn project(dir: &Path, name: &str) -> String {
    write(
        dir,
        &format!("{name}/workflow_settings.yaml"),
        "defaultProject: acme\ndefaultDataset: shop\n",
    );
    write(
        dir,
        &format!("{name}/definitions/staging/stg_orders.sqlx"),
        STG,
    );
    write(
        dir,
        &format!("{name}/definitions/marts/fct_sales.sqlx"),
        SALES,
    );
    dir.join(name).to_str().unwrap().to_string()
}

#[test]
fn the_gate_documents_validate_against_their_schemas() {
    let dir = scratch("documents");
    let proj = project(&dir, "shop");
    let baseline = dir.join("baseline.json").to_str().unwrap().to_string();

    let (doc, code) = cli(&["baseline", "write", &proj, "--out", &baseline]);
    assert_eq!(code, 0);
    validate(Command::BaselineWrite, &doc);

    // untangle with every gate, passing
    let gates = [
        "--baseline",
        &baseline,
        "--fail-on-regression",
        "--max-score-delta",
        "1",
        "--fail-on",
        "new-findings",
    ];
    let mut args = vec!["untangle", &proj];
    args.extend_from_slice(&gates);
    let (doc, code) = cli(&args);
    assert_eq!(code, 0);
    validate(Command::Untangle, &doc);
    assert_eq!(doc["gates"].as_array().unwrap().len(), 3);

    // and tripped
    write(
        &dir,
        "shop/definitions/marts/fct_returns.sqlx",
        &SALES.replace("AS total", "AS total, COUNT(*) AS n"),
    );
    let (doc, code) = cli(&args);
    assert_eq!(code, 3);
    validate(Command::Untangle, &doc);

    let (doc, code) = cli(&["baseline", "update", &proj, "--baseline", &baseline]);
    assert_eq!(code, 3);
    validate(Command::BaselineUpdate, &doc);
    let (doc, code) = cli(&[
        "baseline",
        "update",
        &proj,
        "--baseline",
        &baseline,
        "--accept-regressions",
    ]);
    assert_eq!(code, 0);
    validate(Command::BaselineUpdate, &doc);

    // change-report
    let base = project(&dir, "base");
    let head = project(&dir, "head");
    write(
        &dir,
        "head/definitions/marts/fct_sales.sqlx",
        &SALES.replace("status != 'void'", "status = 'paid'"),
    );
    for protect in ["reporting", "nothing"] {
        let (doc, _) = cli(&[
            "change-report",
            &base,
            &head,
            "--fail-on",
            "behavior_change",
            "--protect-schema",
            protect,
        ]);
        validate(Command::ChangeReport, &doc);
        assert_eq!(doc["gates"][0]["gate"], "behavior_change");
    }
}

#[test]
fn the_new_commands_are_in_the_registry() {
    let (doc, code) = cli(&["capabilities"]);
    assert_eq!(code, 0);
    let names: Vec<&str> = doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"baseline-write"));
    assert!(names.contains(&"baseline-update"));
    for name in ["baseline-write", "baseline-update"] {
        let (schema, code) = cli(&["schema", name]);
        assert_eq!(code, 0);
        assert!(schema["$id"]
            .as_str()
            .unwrap()
            .ends_with(&format!("{name}.schema.json")));
    }
}
