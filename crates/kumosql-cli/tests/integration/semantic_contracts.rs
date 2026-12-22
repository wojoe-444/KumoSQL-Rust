//! `contracts-withdraw`, `contracts-admit --nonempty`, `fd-contracts`, `stand-ins` and
//! `semantic-coverage`, through the binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const FILES: &[(&str, &str)] = &[
    (
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: core\n",
    ),
    (
        "definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    ),
    (
        "definitions/clean_orders.sqlx",
        "config { type: \"table\", assertions: { uniqueKey: [\"order_id\"] } }\nSELECT order_id, customer_id, status, amount, updated_at FROM ${ref(\"raw\", \"orders\")}\n",
    ),
    (
        "definitions/by_status.sqlx",
        "config { type: \"table\" }\nSELECT status, SUM(amount) AS revenue FROM ${ref(\"clean_orders\")} GROUP BY status\n",
    ),
    (
        "definitions/old_reader.sqlx",
        "config { type: \"table\" }\nSELECT order_id, amount FROM ${ref(\"raw\", \"orders\")}\n",
    ),
    (
        "definitions/old_wide_reader.sqlx",
        "config { type: \"table\" }\nSELECT order_id, note FROM ${ref(\"raw\", \"orders\")}\n",
    ),
    (
        "semantic/contracts/entity.yaml",
        "schema: kumosql/fd-contract/v1\nid: order_status\ntable: sales_orders\nkind: entity\ndeterminant: [order_id]\ndependents: [status]\n",
    ),
    (
        "semantic/contracts/pick.yaml",
        "schema: kumosql/fd-contract/v1\nid: latest_status\ntable: proj.core.clean_orders\nkind: pick\ndeterminant: [customer_id]\ndependents: [status]\ntie_breaker:\n  - column: updated_at\n    direction: desc\n",
    ),
    (
        "semantic/contracts/stand_in.yaml",
        "schema: kumosql/stand-in/v1\nid: raw_orders\nstand_in: proj.raw.orders\ncanonical: proj.core.clean_orders\nmode: equivalent\nkey_coverage: exact\nkeys: [order_id]\ncolumn_map:\n  - stand_in: amount\n    canonical: amount\n",
    ),
    ("semantic/contracts/notes.yaml", "title: not a contract\n"),
    (
        "semantic/names.yaml",
        "sales_orders: proj.core.clean_orders\n",
    ),
    (
        "semantic/models/shop.malloy",
        "source: orders is bigquery.table('proj.core.clean_orders') extend {\n  primary_key: order_id\n  measure: revenue is amount.sum()\n  measure: order_count is count()\n}\n",
    ),
    (
        "semantic/specs/status.yaml",
        "spec: kumosql/output-spec/v1\noutputs:\n  - id: revenue_by_status\n    source: orders\n    group_by: [status]\n    measures: [revenue]\n",
    ),
    (
        "semantic/catalog.yaml",
        "schema: kumosql/catalog/v1\ndomains:\n  - name: commerce\nmetrics:\n  - name: revenue\n    domain: commerce\n    source_ref: orders.revenue\n  - name: ghost\n    domain: commerce\n    source_ref: orders.no_such_measure\n",
    ),
    (
        "dashboards.json",
        "[{\"name\": \"Sales\", \"tables\": [\"proj.core.clean_orders\"], \"metrics\": [\"revenue\"]}]\n",
    ),
    ("profile.json", "{\"table_counts\": {\"proj.core.clean_orders\": 100}}\n"),
    (
        "kumosql.yaml",
        "project_dir: .\nsemantic:\n  contracts: [semantic/contracts]\n  logical_tables: [semantic/names.yaml]\n  models: semantic/models\n  output_specs: [semantic/specs]\n  catalog: semantic/catalog.yaml\n",
    ),
    (
        "manifest.json",
        r#"{"schema":"kumosql/contracts/v1","contracts":[
          {"id":"secret_key","origin":"asserted","fact":{"kind":"unique","relation":"shop.customers","columns":["id"]}},
          {"id":"name_set","origin":"declared","fact":{"kind":"not_null","relation":"shop.customers","column":"name"}},
          {"id":"name_empty","origin":"declared","fact":{"kind":"row_predicate","relation":"shop.customers","predicate":{"op":"is_null","term":{"term":"column","name":"name"}}}}
        ]}"#,
    ),
    (
        "schema.sql",
        "CREATE TABLE shop.customers (id INT64, name STRING);\nCREATE TABLE shop.orders (id INT64, customer_id INT64);\n",
    ),
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-semantic-contracts")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (file, text) in FILES {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Folder(dir)
    }

    fn call(&self, args: &[&str]) -> (i32, String, String) {
        let out = Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// The document of a call that ends with `code`, checked against the command's schema.
    fn report(&self, command: Command, code: i32, args: &[&str]) -> Value {
        let (status, stdout, stderr) = self.call(&[&[command.name()], args].concat());
        let document: Value =
            serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{args:?}: {stderr}"));
        assert_eq!(status, code, "{stderr}\n{document:#}");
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

    fn refused(&self, args: &[&str]) {
        let (status, stdout, stderr) = self.call(args);
        assert_eq!(status, 2, "{args:?} {stdout}");
        assert!(!(stdout + &stderr).contains("secret"), "{args:?}");
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn by<'a>(rows: &'a Value, member: &str, value: &str) -> &'a Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|r| r[member] == value)
        .unwrap_or_else(|| panic!("no {member} {value} in {rows:#}"))
}

#[test]
fn fd_contracts_resolves_tables_checks_ties_and_lists_readers() {
    let folder = Folder::new("fd");
    let document = folder.report(Command::FdContracts, 0, &["."]);
    let contracts = &document["contracts"];
    assert_eq!(contracts.as_array().unwrap().len(), 2, "{document:#}");
    assert_eq!(document["skipped_documents"], 2);

    let entity = by(contracts, "id", "order_status");
    assert_eq!(entity["resolved"], true, "{entity:#}");
    assert_eq!(entity["tables"]["owner"]["key"], "proj.core.clean_orders");
    assert_eq!(
        entity["tables"]["owner"]["logical_table"],
        "proj.core.clean_orders"
    );
    assert_eq!(entity["usable_in_proofs"], true);
    assert!(entity["check_sql"]
        .as_str()
        .unwrap()
        .contains("clean_orders"));
    by(&entity["consumers"], "model", "proj.core.by_status");
    assertion_file(&entity["assertion"]);

    let pick = by(contracts, "id", "latest_status");
    assert_eq!(pick["ties"]["status"], "non_deterministic", "{pick:#}");
    folder.report(Command::FdContracts, 3, &[".", "--fail-on", "ties"]);

    let bad = "schema: kumosql/fd-contract/v1\nid: broken\nkind: entity\n";
    fs::write(folder.0.join("broken.yaml"), bad).unwrap();
    let missing = "schema: kumosql/fd-contract/v1\nid: gone\ntable: proj.core.nothing\nkind: entity\ndeterminant: [a]\ndependents: [b]\n";
    fs::write(folder.0.join("missing.yaml"), missing).unwrap();
    let document = folder.report(
        Command::FdContracts,
        3,
        &[
            ".",
            "--contracts",
            "broken.yaml",
            "--contracts",
            "missing.yaml",
            "--fail-on",
            "invalid",
            "--fail-on",
            "unresolved",
        ],
    );
    assert_eq!(document["errors"][0]["file"], "broken.yaml");
    assert_eq!(
        document["contracts"][0]["tables"]["owner"]["status"],
        "unresolved"
    );
    assert!(document["gates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["measured"] == 1.0));
}

#[test]
fn fd_contracts_uses_the_keys_of_the_project_and_of_facts() {
    let folder = Folder::new("facts");
    let strong = "schema: kumosql/fd-contract/v1\nid: latest\ntable: proj.core.clean_orders\nkind: pick\ndeterminant: [customer_id]\ndependents: [status]\ntie_breaker:\n  - column: updated_at\n    direction: desc\n  - column: order_id\n    direction: asc\n";
    fs::write(folder.0.join("strong.yaml"), strong).unwrap();
    let document = folder.report(
        Command::FdContracts,
        0,
        &[".", "--contracts", "strong.yaml", "--fail-on", "ties"],
    );
    assert_eq!(document["contracts"][0]["ties"]["status"], "deterministic");
    fs::write(
        folder.0.join("facts.json"),
        r#"{"proj.core.clean_orders": {"unique_keys": [["customer_id", "updated_at"]]}}"#,
    )
    .unwrap();
    folder.report(
        Command::FdContracts,
        0,
        &[".", "--facts", "facts.json", "--fail-on", "ties"],
    );
}

/// A Dataform assertion that a project can take as it is.
fn assertion_file(assertion: &Value) {
    let name = assertion["name"].as_str().unwrap();
    assert_eq!(assertion["file_name"], format!("{name}.sqlx"));
    let source = assertion["source"].as_str().unwrap();
    assert!(source.contains("type: \"assertion\""), "{source}");
}

#[test]
fn stand_ins_judges_every_reader() {
    let folder = Folder::new("stand-ins");
    let document = folder.report(Command::StandIns, 0, &["."]);
    assert_eq!(document["contracts_checked"], 1, "{document:#}");
    let findings = &document["findings"];
    assert_eq!(
        by(findings, "consumer_model", "proj.core.old_reader")["status"],
        "compliant"
    );
    let wide = by(findings, "consumer_model", "proj.core.old_wide_reader");
    assert_eq!(wide["status"], "non_compliant");
    assert_eq!(wide["unmapped_columns"], json!(["note"]));
    assert_eq!(
        document["excluded_consumers"][0]["model"],
        "proj.core.clean_orders"
    );
    let check = &document["checks"][0];
    assert_eq!(check["contract_id"], "raw_orders", "{document:#}");
    assert_eq!(check["canonical"], "proj.core.clean_orders");
    let sql = check["check_sql"].as_str().unwrap();
    assert!(sql.contains("clean_orders") && sql.contains("order_id"));
    assertion_file(&check["assertion"]);
    let document = folder.report(
        Command::StandIns,
        3,
        &[
            ".",
            "--fail-on",
            "non-compliant",
            "--fail-on",
            "unknown",
            "--fail-on",
            "invalid",
            "--fail-on",
            "unresolved",
        ],
    );
    assert_eq!(
        by(&document["gates"], "gate", "non-compliant")["measured"],
        1.0
    );
    assert_eq!(by(&document["gates"], "gate", "unknown")["passed"], true);
}

#[test]
fn semantic_coverage_reads_the_configured_layer_and_can_fail() {
    let folder = Folder::new("coverage");
    let document = folder.report(Command::SemanticCoverage, 0, &["."]);
    assert_eq!(
        document["inputs"],
        json!(["models", "output_specs", "catalog"])
    );
    assert_eq!(document["counts"]["malloy_measures"], 2);
    assert_eq!(
        document["uncovered_measures"],
        json!(["orders.order_count"])
    );
    assert!(document["uncovered_tables"]
        .as_array()
        .unwrap()
        .contains(&json!("proj.core.by_status")));
    by(
        &document["catalog_findings"],
        "reference",
        "orders.no_such_measure",
    );

    let document = folder.report(
        Command::SemanticCoverage,
        3,
        &[
            ".",
            "--dashboards",
            "dashboards.json",
            "--profile",
            "profile.json",
            "--min-coverage",
            "sqlx_to_malloy=0.9",
            "--min-coverage",
            "malloy_measures_to_output_specs=0.5",
            "--fail-on",
            "catalog",
        ],
    );
    assert_eq!(document["counts"]["dashboards"], 1);
    assert_eq!(
        document["profile"]["table_counts"]["proj.core.clean_orders"],
        100
    );
    let gates = &document["gates"];
    assert_eq!(
        by(gates, "gate", "coverage:sqlx_to_malloy")["passed"],
        false
    );
    assert_eq!(
        by(gates, "gate", "coverage:malloy_measures_to_output_specs")["passed"],
        true
    );
    assert_eq!(by(gates, "gate", "catalog")["passed"], false);

    folder.refused(&["semantic-coverage", ".", "--min-coverage", "secret=0.5"]);
    folder.refused(&[
        "semantic-coverage",
        ".",
        "--min-coverage",
        "sqlx_to_malloy=7",
    ]);
    folder.refused(&["semantic-coverage", ".", "--catalog", "dashboards.json"]);
    folder.refused(&["--no-config", "fd-contracts", "."]);
}

const LEFT: &str =
    "SELECT o.id FROM shop.orders AS o LEFT JOIN shop.customers AS c ON o.customer_id = c.id";
const RIGHT: &str = "SELECT o.id FROM shop.orders AS o";

#[test]
fn contracts_withdraw_says_which_verdicts_need_a_contract() {
    let folder = Folder::new("withdraw");
    let pairs = json!([
        {"name": "join", "left": LEFT, "right": RIGHT},
        {"name": "same", "left": RIGHT, "right": "SELECT id FROM shop.orders"},
    ]);
    fs::write(folder.0.join("pairs.json"), pairs.to_string()).unwrap();
    let document = folder.report(
        Command::ContractsWithdraw,
        3,
        &[
            "manifest.json",
            "--contract",
            "secret_key",
            "--contract",
            "name_set",
            "--schema",
            "schema.sql",
            "--pairs",
            "pairs.json",
            "--fail-on",
            "changed",
        ],
    );
    let key = by(&document["withdrawn"], "label", "secret_key");
    assert_eq!(key["use"], "applied");
    let join = by(&key["pairs"], "name", "join");
    assert_eq!(join["effect"], "changed", "{document:#}");
    assert_eq!(join["with"]["status"], "proven");
    assert_ne!(join["without"]["status"], "proven");
    assert_eq!(by(&key["pairs"], "name", "same")["effect"], "unchanged");
    let other = by(&document["withdrawn"], "label", "name_set");
    assert_eq!(by(&other["pairs"], "name", "join")["effect"], "unchanged");

    let one = [
        "contracts-withdraw",
        "manifest.json",
        "--contract",
        "secret_key",
    ];
    folder.refused(&one);
    folder.refused(&[&one[..], &["--left", LEFT]].concat());
    folder.refused(
        &[
            &one[..],
            &["--left", "SELECT secret FROM", "--right", RIGHT],
        ]
        .concat(),
    );
    folder.refused(&[
        "contracts-withdraw",
        "manifest.json",
        "--contract",
        "secret_typo",
        "--left",
        LEFT,
        "--right",
        RIGHT,
    ]);
    let document = folder.report(
        Command::ContractsWithdraw,
        0,
        &[
            "manifest.json",
            "--contract",
            "secret_key",
            "--policy",
            "strict",
            "--left",
            LEFT,
            "--right",
            RIGHT,
        ],
    );
    assert_eq!(document["withdrawn"][0]["use"], "not_admitted");
    assert_eq!(document["withdrawn"][0]["pairs"][0]["effect"], "excluded");
}

#[test]
fn contracts_admit_lists_contracts_that_contradict_each_other() {
    let folder = Folder::new("conflicts");
    let args = ["manifest.json", "--policy", "contractual"];
    let document = folder.report(Command::ContractsAdmit, 0, &args);
    assert!(document.get("conflicts").is_none());
    assert_eq!(
        document["only_when_empty"][0]["labels"],
        json!(["name_set", "name_empty"]),
        "{document:#}"
    );
    let document = folder.report(
        Command::ContractsAdmit,
        3,
        &[
            &args[..],
            &["--nonempty", "shop.customers", "--fail-on", "conflicts"],
        ]
        .concat(),
    );
    assert_eq!(
        document["conflicts"][0]["labels"],
        json!(["name_set", "name_empty"])
    );
    assert_eq!(document["gates"][0]["passed"], false);
}
