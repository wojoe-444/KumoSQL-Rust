//! Integration tests for `kumosql semantic-parity` and `kumosql_api`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{extract_workbook_columns, run, Command, Request};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kumosql_semantic_parity_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct CliOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn cli(args: &[&str], stdin_bytes: &[u8]) -> CliOut {
    let mut child = Process::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kumosql");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    CliOut {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn assert_matches_schema(doc: &Value) {
    let schema: Value = serde_json::from_str(Command::SemanticParity.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator.iter_errors(doc).map(|e| e.to_string()).collect();
    assert!(
        errors.is_empty(),
        "schema errors: {errors:#?}\ndoc: {doc:#}"
    );
}

#[test]
fn inline_parity_matches_api_and_schema_is_strict() {
    let legacy = "SELECT order_id, amount AS net_sales FROM orders";
    let replacement = "SELECT order_id, amount AS gross_sales FROM orders";
    let out = cli(&["semantic-parity", legacy, replacement, "--offline"], b"");
    let api = run(
        &Request::SemanticParity {
            legacy_sql: legacy.into(),
            replacement_sql: Some(replacement.into()),
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema: None,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: Default::default(),
            models: None,
            now: None,
        },
        false,
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, api.stdout);
    assert!(out.stderr.is_empty());
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/semantic-parity/v1");
    assert_eq!(doc["status"], "equivalent");
    assert!(doc["derivation_sql"]
        .as_str()
        .unwrap()
        .contains("gross_sales AS net_sales"));
    assert_matches_schema(&doc);

    let schema_out = cli(&["schema", "semantic-parity"], b"");
    assert_eq!(schema_out.code, Some(0));
    let schema: Value = serde_json::from_str(&schema_out.stdout).unwrap();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"]["schema"]["const"],
        "kumosql/semantic-parity/v1"
    );
    for def_name in ["derivation_step", "parity_break", "assumption_check"] {
        assert_eq!(schema["$defs"][def_name]["additionalProperties"], false);
    }
}

#[test]
fn nested_queries_are_compared_through_their_ctes() {
    let parity = |legacy: &str, replacement: &str| -> Value {
        let out = cli(&["semantic-parity", legacy, replacement], b"");
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        let doc: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_matches_schema(&doc);
        doc
    };
    let legacy = "WITH paid AS (SELECT order_id, amount FROM orders WHERE status = 'paid') SELECT order_id, amount FROM paid";

    let same = parity(
        legacy,
        "SELECT order_id, amount FROM orders WHERE status = 'paid'",
    );
    assert_eq!(same["status"], "equivalent", "{same:#}");
    assert_eq!(same["breaks"], json!([]));
    assert!(same.get("counterexample").is_none());

    let different = parity(legacy, "SELECT order_id, amount FROM orders");
    assert_eq!(different["status"], "broken", "{different:#}");
    assert!(
        different["counterexample"]["tables"].is_object(),
        "{different:#}"
    );

    let suspected = parity(
        "SELECT order_id FROM orders WHERE REGEXP_CONTAINS(status, 'a|b')",
        "SELECT order_id FROM orders WHERE REGEXP_CONTAINS(status, 'b|a')",
    );
    assert_eq!(suspected["status"], "unproven", "{suspected:#}");
    assert!(!suspected["breaks"].as_array().unwrap().is_empty());
    assert!(suspected["reconciliation_sql"].is_string(), "{suspected:#}");
}

#[test]
fn column_mask_and_file_and_stdin_inputs() {
    let dir = TempDir::new("mask");
    let legacy_path = dir.path().join("legacy.sql");
    std::fs::write(
        &legacy_path,
        "SELECT order_id, net_sales, dead_legacy_col FROM orders",
    )
    .unwrap();
    let replacement = b"SELECT order_id, net_sales FROM orders";
    let out = cli(
        &[
            "semantic-parity",
            legacy_path.to_str().unwrap(),
            "-",
            "--columns",
            "order_id,net_sales",
            "--pretty",
        ],
        replacement,
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["status"], "equivalent");
    assert_eq!(doc["masked_columns"], json!(["order_id", "net_sales"]));
    assert_eq!(doc["ignored_columns"], json!(["dead_legacy_col"]));
    assert_matches_schema(&doc);
}

#[test]
fn star_spec_and_join_one_assumption_sql() {
    let dir = TempDir::new("star");
    let star_path = dir.path().join("star.json");
    let schema_path = dir.path().join("schema.json");
    std::fs::write(
        &star_path,
        serde_json::to_string_pretty(&json!({
            "fact_name": "orders",
            "fact_sql": "SELECT order_id, customer_id, net_sales FROM orders",
            "dimensions": [
                {
                    "name": "customers",
                    "sql": "SELECT customer_id, segment FROM customers",
                    "join_keys": [["customer_id", "customer_id"]],
                    "join_one": true
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &schema_path,
        serde_json::to_string_pretty(&json!({
            "orders": {
                "fields": [
                    {"name": "order_id", "type": "INT64"},
                    {"name": "customer_id", "type": "INT64"},
                    {"name": "net_sales", "type": "NUMERIC"}
                ]
            },
            "customers": {
                "fields": [
                    {"name": "customer_id", "type": "INT64"},
                    {"name": "segment", "type": "STRING"}
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let legacy = "SELECT f.order_id, f.net_sales, c.segment FROM orders AS f LEFT JOIN customers AS c ON f.customer_id = c.customer_id";
    let out = cli(
        &[
            "semantic-parity",
            legacy,
            "--star",
            star_path.to_str().unwrap(),
            "--schema",
            schema_path.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["status"], "parity_with_assumptions");
    let checks = doc["assumption_sql"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["validated_readonly"], true);
    assert!(doc["reconciliation_sql"].is_string());
    assert_matches_schema(&doc);
}

#[test]
fn workbook_twb_and_json_mask_and_contracts() {
    let dir = TempDir::new("workbook");
    let twb_path = dir.path().join("sales.twb");
    std::fs::write(
        &twb_path,
        r#"<?xml version='1.0' encoding='utf-8'?>
<workbook version='18.1'>
  <datasources>
    <datasource name='orders_ds' caption='Orders'>
      <column name='[order_id]' datatype='integer' role='dimension'/>
      <column name='[net_sales]' datatype='real' role='measure'/>
      <column name='[dead_col]' datatype='string' role='dimension'/>
    </datasource>
  </datasources>
  <worksheets>
    <worksheet name='Summary'>
      <table>
        <view>
          <datasources>
            <datasource caption='Orders' name='orders_ds'/>
          </datasources>
          <datasource-dependencies datasource='orders_ds'>
            <column name='[order_id]' datatype='integer' role='dimension'/>
            <column name='[net_sales]' datatype='real' role='measure'/>
            <column-instance column='[order_id]' derivation='None' name='[none:order_id:ok]' pivot='key' type='ordinal'/>
            <column-instance column='[net_sales]' derivation='Sum' name='[sum:net_sales:qk]' pivot='key' type='quantitative'/>
          </datasource-dependencies>
        </view>
        <panes/>
        <rows>[orders_ds].[none:order_id:ok]</rows>
        <cols>[orders_ds].[sum:net_sales:qk]</cols>
      </table>
    </worksheet>
  </worksheets>
</workbook>"#,
    )
    .unwrap();
    let extracted = extract_workbook_columns(&twb_path).unwrap();
    assert!(extracted.contains(&"order_id".to_string()), "{extracted:?}");
    assert!(
        extracted.contains(&"net_sales".to_string()),
        "{extracted:?}"
    );
    assert!(
        !extracted.contains(&"dead_col".to_string()),
        "{extracted:?}"
    );

    let out = cli(
        &[
            "semantic-parity",
            "SELECT order_id, net_sales, dead_col FROM orders",
            "SELECT order_id, net_sales FROM orders",
            "--workbook",
            twb_path.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["status"], "equivalent");
    assert_eq!(doc["ignored_columns"], json!(["dead_col"]));
    assert_matches_schema(&doc);

    // JSON workbook column list.
    let wb_json = dir.path().join("wb.json");
    std::fs::write(&wb_json, r#"{"columns":["order_id","net_sales"]}"#).unwrap();
    let out_json = cli(
        &[
            "semantic-parity",
            "SELECT order_id, net_sales, dead_col FROM orders",
            "SELECT order_id, net_sales FROM orders",
            "--workbook",
            wb_json.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(out_json.code, Some(0), "{}", out_json.stderr);
    let doc_json: Value = serde_json::from_str(&out_json.stdout).unwrap();
    assert_eq!(doc_json["status"], "equivalent");
    assert_matches_schema(&doc_json);

    // Contracts manifest via --contracts (shared loader).
    let contracts_path = dir.path().join("contracts.json");
    std::fs::write(
        &contracts_path,
        r#"{"schema":"kumosql/contracts/v1","contracts":[]}"#,
    )
    .unwrap();
    let out_c = cli(
        &[
            "semantic-parity",
            "SELECT order_id, net_sales FROM orders",
            "SELECT order_id, net_sales FROM orders",
            "--contracts",
            contracts_path.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(out_c.code, Some(0), "{}", out_c.stderr);
    let doc_c: Value = serde_json::from_str(&out_c.stdout).unwrap();
    assert_eq!(doc_c["schema"], "kumosql/semantic-parity/v1");
    assert_matches_schema(&doc_c);
}

#[test]
fn conflicting_and_missing_args_return_error_without_echoing_sql() {
    let secret = "SELECT secret_marker_col FROM private_table";
    let missing = cli(&["semantic-parity", secret], b"");
    assert_eq!(missing.code, Some(2));
    assert!(!missing.stdout.contains("secret_marker_col"));
    assert!(!missing.stderr.contains("secret_marker_col"));
    assert_eq!(
        serde_json::from_str::<Value>(&missing.stdout).unwrap()["schema"],
        Command::Error.schema_id()
    );

    let both_stdin = cli(&["semantic-parity", "-", "-"], b"SELECT 1");
    assert_eq!(both_stdin.code, Some(2));
}

#[test]
fn model_names_take_both_sides_from_the_project_and_match_the_schema() {
    let dir = TempDir::new("by_name");
    let write = |rel: &str, text: &str| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("workflow_settings.yaml", "defaultDataset: shop\n");
    write(
        "definitions/stg_orders.sqlx",
        "config { type: \"view\" }\nselect order_id, amount from shop_raw.orders\n",
    );
    write(
        "definitions/fct_old.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from ${ref(\"stg_orders\")}\n",
    );
    write(
        "definitions/fct_new.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from shop_raw.orders\n",
    );
    let project = dir.path().to_string_lossy().into_owned();
    let out = cli(
        &[
            "semantic-parity",
            "--project",
            &project,
            "--model",
            "fct_new",
            "--replaces",
            "fct_old",
            "--inline-left",
            "stg_orders",
        ],
        b"",
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["left"]["model"], "shop.fct_old");
    assert_eq!(doc["left"]["file"], "definitions/fct_old.sqlx");
    assert_eq!(doc["left"]["inlined"], json!(["shop.stg_orders"]));
    assert_eq!(doc["right"]["model"], "shop.fct_new");
    assert!(matches!(
        doc["status"].as_str(),
        Some("equivalent" | "parity_with_assumptions")
    ));
    assert_matches_schema(&doc);

    // SQL arguments and --model are different ways to name the sides
    let mixed = cli(
        &[
            "semantic-parity",
            "SELECT 1 AS a",
            "--project",
            &project,
            "--model",
            "fct_new",
            "--replaces",
            "fct_old",
        ],
        b"",
    );
    assert_eq!(mixed.code, Some(2), "{}", mixed.stderr);
    // neither SQL nor --model
    let none = cli(&["semantic-parity"], b"");
    assert_eq!(none.code, Some(2), "{}", none.stderr);
}
