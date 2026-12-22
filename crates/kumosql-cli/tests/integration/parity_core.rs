//! Integration tests for offline parity batch A commands:
//! strict draft 2020-12 JSON Schema validation, CLI/API parity, functional checks,
//! and non-leaking error redaction.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{run, Command, JsonInput, ParityCoreRequest, Request};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn cli(args: &[&str], stdin: &[u8]) -> (String, String, Option<i32>) {
    let mut child = Process::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

fn validate(command: Command, stdout: &str) -> Value {
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    jsonschema::meta::validate(&schema)
        .unwrap_or_else(|e| panic!("{} meta schema invalid: {e}", command.name()));
    let validator = jsonschema::validator_for(&schema)
        .unwrap_or_else(|e| panic!("{} schema failed to compile: {e}", command.name()));
    let doc: Value = serde_json::from_str(stdout)
        .unwrap_or_else(|e| panic!("{} output not JSON: {e}\n{stdout}", command.name()));
    if !validator.is_valid(&doc) {
        let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
        panic!(
            "{} output failed schema validation:\n{}\nDocument:\n{doc:#}",
            command.name(),
            errors.join("\n")
        );
    }
    assert_eq!(doc["schema"], command.schema_id());
    doc
}

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kumosql-parity-core-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn sql_complexity_validate_script_and_duckdb() {
    // 1. sql-complexity
    let q = "WITH recent AS (SELECT id, customer_id FROM orders WHERE amount > 10 AND status = 'paid') SELECT r.id, c.region FROM recent r JOIN customers c ON r.customer_id = c.id";
    let (out, _, code) = cli(&["sql-complexity", q, "--offline"], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlComplexity, &out);
    assert!(doc["score"].as_f64().unwrap() > 0.0);
    assert_eq!(doc["metrics"]["joins"], 1);
    assert_eq!(doc["metrics"]["ctes"], 1);
    assert_eq!(
        out,
        run(
            &Request::ParityCore(ParityCoreRequest::SqlComplexity { sql: q.into() }),
            false
        )
        .stdout
    );

    let (bad, err, code) = cli(&["sql-complexity", "SELECT 'private_cx_marker"], b"");
    assert_eq!(code, Some(2));
    assert!(!bad.contains("private_cx_marker") && !err.contains("private_cx_marker"));

    // 2. sql-validate
    let (out, _, code) = cli(&["sql-validate", "SELECT id FROM orders"], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlValidate, &out);
    assert_eq!(doc["valid"], true);
    assert_eq!(doc["reasons"], json!([]));

    let (out, _, code) = cli(
        &[
            "sql-validate",
            "DELETE FROM orders WHERE note = 'private_val_marker'",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlValidate, &out);
    assert_eq!(doc["valid"], false);
    assert!(!out.contains("private_val_marker"));
    assert!(!doc["reasons"].as_array().unwrap().is_empty());

    let (out, _, code) = cli(&["sql-validate", "SELECT 123456", "--max-chars", "5"], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlValidate, &out);
    assert_eq!(doc["valid"], false);
    assert_eq!(doc["max_chars"], 5);

    // 3. sql-script
    let script = "DECLARE cutoff INT64 DEFAULT 1;\nIF cutoff > 0 THEN\n  CREATE TEMP TABLE private_script_marker AS SELECT id FROM orders WHERE id > cutoff;\n  SELECT id FROM private_script_marker;\nEND IF;";
    let (out, _, code) = cli(&["sql-script", script], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlScript, &out);
    assert!(!out.contains("private_script_marker"), "{out}");
    assert!(doc["leaf_statements"].as_u64().unwrap() >= 3);
    assert!(doc["statements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["conditional"] == true));

    // 4. translate-duckdb
    let (out, _, code) = cli(&["translate-duckdb", "SELECT id, amount FROM orders"], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::TranslateDuckdb, &out);
    assert_eq!(doc["dialect"], "duckdb");
    assert_eq!(doc["supported"], true);
    assert!(doc["sql"].as_str().unwrap().contains("orders"));

    let sqlx = "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}";
    let bindings = r#"{"relations":{"orders":"main.orders"}}"#;
    let (out, _, code) = cli(
        &["translate-duckdb", sqlx, "--bindings-json", bindings],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::TranslateDuckdb, &out);
    assert_eq!(doc["supported"], true);
    assert!(doc["sql"].as_str().unwrap().contains("\"main\".\"orders\""));

    let (out, _, code) = cli(
        &["translate-duckdb", "SELECT * FROM private_tvf_marker()"],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::TranslateDuckdb, &out);
    assert_eq!(doc["supported"], false);
    assert!(!out.contains("private_tvf_marker"), "{out}");
}

#[test]
fn eval_command_evaluates_types_and_redacts_errors() {
    let tables = json!({
        "tables": {
            "shop.orders": {
                "columns": [
                    {"name": "id", "type": "INT64"},
                    {"name": "amount", "type": "FLOAT64"},
                    {"name": "price", "type": "NUMERIC"},
                    {"name": "paid", "type": "BOOL"},
                    {"name": "d", "type": "DATE"},
                    {"name": "raw", "type": "BYTES"},
                    {"name": "tags", "type": "ARRAY<STRING>"}
                ],
                "rows": [
                    [1, 2.5, "10.25", true, "2026-01-02", "aGk=", ["a", "b"]],
                    [2, null, "5.00", false, "2026-01-03", "", []]
                ]
            }
        },
        "params": {
            "min_id": {"type": "INT64", "value": 1}
        }
    });
    let sql = "SELECT id, amount, price, paid, d, raw, tags FROM shop.orders WHERE id >= @min_id ORDER BY id";
    let (out, _, code) = cli(&["eval", sql, "--tables-json", &tables.to_string()], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Eval, &out);
    assert_eq!(doc["ordered"], true);
    assert_eq!(doc["deterministic"], true);
    assert_eq!(doc["rows"].as_array().unwrap().len(), 2);
    assert_eq!(doc["rows"][0][0], 1);
    assert_eq!(doc["rows"][0][2], "10.25");
    assert_eq!(doc["rows"][0][5], "aGk=");
    assert_eq!(
        out,
        run(
            &Request::ParityCore(ParityCoreRequest::Eval {
                sql: sql.into(),
                tables: Some(JsonInput::Text(tables.to_string())),
                time_zone: None,
                now_micros: None,
                files: Default::default(),
            }),
            false
        )
        .stdout
    );

    // Runtime error (division by zero) and bad row value must not leak markers.
    let (bad, err, code) = cli(
        &[
            "eval",
            "SELECT 1/0 WHERE 'private_eval_marker' = 'private_eval_marker'",
        ],
        b"",
    );
    assert_eq!(code, Some(2));
    assert!(!bad.contains("private_eval_marker") && !err.contains("private_eval_marker"));

    let bad_tables = r#"{"tables":{"orders":{"columns":[{"name":"id","type":"INT64"}],"rows":[["private_row_marker"]]}}}"#;
    let (bad, err, code) = cli(
        &["eval", "SELECT id FROM orders", "--tables-json", bad_tables],
        b"",
    );
    assert_eq!(code, Some(2));
    assert!(!bad.contains("private_row_marker") && !err.contains("private_row_marker"));
}

#[test]
fn facts_propagate_contracts_admit_simplify_fd_and_ties() {
    let proofs = fixtures().join("proofs");
    let project = proofs.join("project");
    let fd_json = proofs.join("fd.json");
    let fd_yaml = proofs.join("fd.yaml");
    let schema = proofs.join("schema.json");

    // contracts-admit on JSON and YAML
    for path in [&fd_json, &fd_yaml] {
        for policy in ["strict", "analysis", "contractual", "exploratory"] {
            let (out, _, code) = cli(
                &[
                    "contracts-admit",
                    path.to_str().unwrap(),
                    "--policy",
                    policy,
                    "--now",
                    "1700000000",
                    "--max-age-seconds",
                    "3600",
                ],
                b"",
            );
            assert_eq!(code, Some(0), "{out}");
            let doc = validate(Command::ContractsAdmit, &out);
            assert_eq!(doc["policy"], policy);
            assert_eq!(doc["now"], 1700000000);
        }
    }

    // facts-propagate on JSON and YAML + exploratory exclusion
    let (out, _, code) = cli(
        &[
            "facts-propagate",
            project.to_str().unwrap(),
            "--contracts",
            fd_yaml.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::FactsPropagate, &out);
    assert_eq!(doc["policy"], "contractual");
    assert_eq!(doc["assumed_facts"].as_array().unwrap().len(), 1);

    let (out_exp, _, code) = cli(
        &[
            "facts-propagate",
            project.to_str().unwrap(),
            "--contracts",
            fd_json.to_str().unwrap(),
            "--policy",
            "exploratory",
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out_exp}");
    let doc_exp = validate(Command::FactsPropagate, &out_exp);
    assert_eq!(doc_exp["assumed_facts"], json!([]));
    assert!(!doc_exp["excluded_contracts"].as_array().unwrap().is_empty());

    // simplify-fd
    let grouped = std::fs::read_to_string(proofs.join("grouped.sql")).unwrap();
    let fds = r#"{"t":{"functional_dependencies":[{"determinant":["a"],"dependent":["b"]}]}}"#;
    let (out, _, code) = cli(
        &[
            "simplify-fd",
            grouped.trim(),
            "--fds-json",
            fds,
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SimplifyFd, &out);
    assert_eq!(doc["changed"], true);
    assert!(!doc["applied"].as_array().unwrap().is_empty());

    // simplify-fd expands a wildcard from the schema, and declines it with a typed reason
    // without one
    let (out, _, code) = cli(
        &[
            "simplify-fd",
            "SELECT DISTINCT * FROM t",
            "--fds-json",
            fds,
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SimplifyFd, &out);
    assert_eq!(doc["changed"], true, "{doc:#}");
    let sql = doc["sql"].as_str().unwrap();
    assert!(sql.contains("GROUP BY a") && !sql.contains('*'), "{sql}");
    assert!(doc["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("SELECT * over table t")));

    let (out, _, code) = cli(
        &["simplify-fd", "SELECT DISTINCT * FROM t", "--fds-json", fds],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SimplifyFd, &out);
    assert_eq!(doc["changed"], false, "{doc:#}");
    assert_eq!(doc["sql"], "SELECT DISTINCT * FROM t");
    assert_eq!(doc["declined"][0]["code"], "missing_schema", "{doc:#}");

    // ties
    let tied = "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS rn FROM orders";
    let (out, _, code) = cli(&["ties", tied], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Ties, &out);
    assert_eq!(doc["deterministic"], false);
    assert!(!doc["findings"].as_array().unwrap().is_empty());

    let facts = r#"{"orders":{"unique_keys":[["score"]]}}"#;
    let (out, _, code) = cli(&["ties", tied, "--facts-json", facts], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Ties, &out);
    assert_eq!(doc["deterministic"], true);
}

#[test]
fn pipeline_commands_and_warehouse_lineage_match_schemas() {
    let dataform = fixtures().join("dataform");
    let schema = fixtures().join("schema.json");
    let history = fixtures().join("lineage/history.json");

    // pipeline-graph
    let (out, _, code) = cli(
        &[
            "pipeline-graph",
            dataform.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::PipelineGraph, &out);
    assert!(!doc["nodes"].as_array().unwrap().is_empty());
    assert!(!doc["layers"].as_array().unwrap().is_empty());

    // impact
    let (out, _, code) = cli(
        &[
            "impact",
            dataform.to_str().unwrap(),
            "--table",
            "stg_orders",
            "--column",
            "amount",
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Impact, &out);
    assert_eq!(doc["safe_to_delete"], "unknown");
    assert_eq!(doc["target_known"], true);

    // project-checks
    let (out, _, code) = cli(
        &[
            "project-checks",
            dataform.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let _doc = validate(Command::ProjectChecks, &out);

    // coverage (plain + passing threshold + failing threshold)
    let (out, _, code) = cli(
        &[
            "coverage",
            dataform.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Coverage, &out);
    assert!(doc["gate"].is_null());

    let (out, _, code) = cli(
        &[
            "coverage",
            dataform.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
            "--thresholds-json",
            r#"{"min_assets_analyzed":1.0,"require_complete":true}"#,
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Coverage, &out);
    assert_eq!(doc["gate"]["passed"], false);

    // Synthetic Dataform project for schema-change and column-docs
    let tmp = make_temp_dir("project");
    let defs = tmp.join("definitions");
    std::fs::create_dir_all(&defs).unwrap();
    std::fs::write(
        tmp.join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: mart\n",
    )
    .unwrap();
    std::fs::write(
        defs.join("src.sqlx"),
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    )
    .unwrap();
    std::fs::write(
        defs.join("orders_mart.sqlx"),
        "config {\n  type: \"table\",\n  columns: { order_id: \"Order identifier\", amount: { description: \"Order total\", unit: \"USD\" } }\n}\nSELECT order_id, amount FROM ${ref(\"raw\", \"orders\")}\n",
    )
    .unwrap();
    let before = tmp.join("before.json");
    let after = tmp.join("after.json");
    std::fs::write(
        &before,
        r#"{"proj.raw.orders":{"fields":[{"name":"order_id","type":"INT64"},{"name":"amount","type":"FLOAT64"}]}}"#,
    )
    .unwrap();
    std::fs::write(
        &after,
        r#"{"proj.raw.orders":{"fields":[{"name":"order_id","type":"INT64"},{"name":"region","type":"STRING"}]}}"#,
    )
    .unwrap();

    // column-docs
    let (out, _, code) = cli(
        &[
            "column-docs",
            tmp.to_str().unwrap(),
            "--schema",
            before.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::ColumnDocs, &out);
    assert_eq!(doc["columns_documented"], 2);
    assert_eq!(doc["coverage_ratio"], 1.0);

    // schema-change
    let (out, _, code) = cli(
        &[
            "schema-change",
            tmp.to_str().unwrap(),
            "--before",
            before.to_str().unwrap(),
            "--after",
            after.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SchemaChange, &out);
    assert!(!doc["effects"].as_array().unwrap().is_empty());

    // warehouse-lineage (JSON history)
    let (out, _, code) = cli(
        &[
            "warehouse-lineage",
            "--jobs",
            history.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
            "--root",
            "proj.raw.*",
            "--rows",
            "both",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::WarehouseLineage, &out);
    assert_eq!(doc["inputs"]["job_sources"], json!(["history.json"]));
    assert!(!doc["tables"].as_array().unwrap().is_empty());

    // warehouse-lineage (CSV job history + INFORMATION_SCHEMA.COLUMNS CSV)
    let jobs_csv = tmp.join("jobs.csv");
    let cols_csv = tmp.join("columns.csv");
    std::fs::write(
        &jobs_csv,
        "job_id,statement_type,destination_table,query\njob_1,CREATE_TABLE_AS_SELECT,proj.mart.sales,\"SELECT o.order_id, o.amount FROM `proj.raw.orders` o\"\n",
    )
    .unwrap();
    std::fs::write(
        &cols_csv,
        "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\nproj,raw,orders,order_id,1,INT64\nproj,raw,orders,amount,2,FLOAT64\n",
    )
    .unwrap();
    let (out, _, code) = cli(
        &[
            "warehouse-lineage",
            "--jobs",
            jobs_csv.to_str().unwrap(),
            "--columns",
            cols_csv.to_str().unwrap(),
            "--root",
            "proj.raw.*",
            "--target",
            "proj.mart.sales",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::WarehouseLineage, &out);
    assert_eq!(doc["inputs"]["job_sources"], json!(["jobs.csv"]));
    assert_eq!(doc["inputs"]["snapshot_source"], "columns.csv");
    assert_eq!(doc["summary"]["column_rows"], 2);
    assert_eq!(doc["summary"]["complete_rows"], 2);

    // warehouse-lineage (2-hop job history populating chain_step expression and sources)
    let jobs_2hop = tmp.join("jobs_2hop.json");
    let schema_2hop = tmp.join("schema_2hop.json");
    std::fs::write(
        &jobs_2hop,
        r#"[
            {"job_id":"job_stage","statement_type":"SELECT","destination_table":"proj.stage.paid","query":"SELECT order_id, amount * 1.0 AS net_amount FROM `proj.raw.orders` WHERE status = 'paid'"},
            {"job_id":"job_mart","statement_type":"SELECT","destination_table":"proj.mart.totals","query":"SELECT order_id, net_amount FROM `proj.stage.paid`"}
        ]"#,
    )
    .unwrap();
    std::fs::write(
        &schema_2hop,
        r#"{
            "proj.raw.orders":{"fields":[{"name":"order_id","type":"INT64"},{"name":"amount","type":"FLOAT64"},{"name":"status","type":"STRING"}]},
            "proj.stage.paid":{"fields":[{"name":"order_id","type":"INT64"},{"name":"net_amount","type":"FLOAT64"}]}
        }"#,
    )
    .unwrap();
    let (out, _, code) = cli(
        &[
            "warehouse-lineage",
            "--jobs",
            jobs_2hop.to_str().unwrap(),
            "--schema",
            schema_2hop.to_str().unwrap(),
            "--root",
            "proj.raw.*",
            "--target",
            "proj.mart.totals",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::WarehouseLineage, &out);
    let cols = doc["columns"].as_array().unwrap();
    assert!(cols.iter().any(|c| {
        c["chain"].as_array().is_some_and(|chain| {
            chain.iter().any(|step| {
                step.get("expression").is_some()
                    && step["sources"]
                        .as_array()
                        .is_some_and(|srcs| !srcs.is_empty())
            })
        })
    }));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn project_checks_reports_join_key_types_from_a_csv_snapshot() {
    let tmp = make_temp_dir("join-types");
    let defs = tmp.join("definitions");
    std::fs::create_dir_all(&defs).unwrap();
    std::fs::write(
        tmp.join("workflow_settings.yaml"),
        "defaultProject: p\ndefaultDataset: d\n",
    )
    .unwrap();
    for name in ["orders", "locations"] {
        std::fs::write(
            defs.join(format!("decl_{name}.sqlx")),
            format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{name}\" }}"),
        )
        .unwrap();
    }
    std::fs::write(
        defs.join("report.sqlx"),
        "config { type: \"table\" }\nSELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nJOIN ${ref(\"shop\", \"locations\")} l\n  ON o.location_key = l.location_key\n",
    )
    .unwrap();
    let snapshot = tmp.join("columns.csv");
    std::fs::write(
        &snapshot,
        "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\n\
p,shop,orders,order_id,1,INT64\n\
p,shop,orders,location_key,2,STRING\n\
p,shop,locations,location_key,1,INT64\n",
    )
    .unwrap();
    let (out, _, code) = cli(
        &[
            "project-checks",
            tmp.to_str().unwrap(),
            "--check",
            "join_key_type_mismatch",
            "--schema",
            snapshot.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::ProjectChecks, &out);
    let finding = &doc["findings"][0]["join_key"];
    assert_eq!(finding["kind"], "type_mismatch");
    assert_eq!(finding["file"], "definitions/report.sqlx");
    assert_eq!(finding["line"], 5);
    assert_eq!(finding["left"]["type"], "STRING");
    assert_eq!(finding["left"]["type_source"], "schema_snapshot");
    assert_eq!(finding["right"]["type"], "INT64");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pipeline_graph_explains_cycles_and_matches_schema() {
    let dir = make_temp_dir("cycle-details");
    let write = |relative: &str, text: &str| {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\ndefaultLocation: US\n",
    );
    write(
        "definitions/raw_events.sqlx",
        "config {type: \"declaration\"}",
    );
    write(
        "definitions/orders.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"payments\")}\n",
    );
    write(
        "definitions/payments.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    write(
        "definitions/events.sqlx",
        "config {type: \"incremental\"}\nSELECT id FROM ${ref(\"raw_events\")}\n${when(incremental(), `WHERE id > (SELECT MAX(id) FROM ${self()})`)}\n",
    );
    let (out, _, code) = cli(&["pipeline-graph", dir.to_str().unwrap()], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::PipelineGraph, &out);
    let details = &doc["cycle_details"];
    let cycle = &details["cycles"][0];
    assert_eq!(cycle["class"], "true_cycle");
    assert_eq!(
        cycle["models"],
        json!(["shop.core.orders", "shop.core.payments"])
    );
    assert_eq!(cycle["edges"][0]["origins"][0]["kind"], "ref");
    assert_eq!(cycle["edges"][0]["origins"][0]["line"], 2);
    assert_eq!(
        cycle["edges"][0]["origins"][0]["file"],
        "definitions/orders.sqlx"
    );
    assert_eq!(details["benign"][0]["class"], "incremental_self_reference");
    assert_eq!(details["benign"][0]["edges"][0]["origins"][0]["line"], 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn untangle_reports_cycles_and_matches_schema() {
    let dir = make_temp_dir("untangle-cycles");
    let write = |relative: &str, text: &str| {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\ndefaultLocation: US\n",
    );
    write(
        "definitions/orders.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"payments\")}\n",
    );
    write(
        "definitions/payments.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    let (out, _, code) = cli(&["untangle", dir.to_str().unwrap()], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Untangle, &out);
    let cycle = &doc["cycles"]["true_cycles"][0];
    assert_eq!(cycle["class"], "true_cycle");
    assert_eq!(cycle["edges"][0]["origins"][0]["line"], 2);
    assert!(doc["cycles"]["benign"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn untangle_reports_no_cycle_for_a_view_over_a_same_named_declaration() {
    let dir = make_temp_dir("untangle-cross-schema");
    let write = |relative: &str, text: &str| {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\ndefaultLocation: US\n",
    );
    write(
        "definitions/raw_foo.sqlx",
        "config {type: \"declaration\", schema: \"RAW\", name: \"FOO\"}",
    );
    write(
        "definitions/src_foo.sqlx",
        "config {type: \"view\", schema: \"SRC\", name: \"FOO\"}\nSELECT id FROM ${ref(\"RAW\", \"FOO\")}\n",
    );
    write(
        "definitions/reader.sqlx",
        "config {type: \"table\", name: \"READER\"}\nSELECT id FROM ${ref(\"SRC\", \"FOO\")}\n",
    );
    let (out, _, code) = cli(&["untangle", dir.to_str().unwrap()], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::Untangle, &out);
    assert!(doc.get("cycles").is_none(), "{}", doc["cycles"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A history of chains that read one hub, each scheduled query run twice, and one table with
/// many writers.
fn scale_history() -> String {
    let mut rows = Vec::new();
    for run in 0..2 {
        for i in 0..8 {
            rows.push(json!({
                "job_id": format!("mart_{i}_run{run}"),
                "project_id": "proj",
                "start_time": format!("2026-11-1{run}T06:00:00Z"),
                "end_time": format!("2026-11-1{run}T06:10:00Z"),
                "statement_type": "CREATE_TABLE_AS_SELECT",
                "destination_table": format!("proj.mart.m{i}"),
                "query": format!("CREATE OR REPLACE TABLE proj.mart.m{i} AS SELECT id, v + {run} AS v FROM proj.raw.hub"),
            }));
        }
    }
    for i in 0..12 {
        rows.push(json!({
            "job_id": format!("big_{i:02}"),
            "project_id": "proj",
            "end_time": "2026-11-10T06:10:00Z",
            "statement_type": "INSERT",
            "destination_table": "proj.mart.big",
            "query": format!("INSERT INTO proj.mart.big (id) SELECT id FROM proj.raw.src{i}"),
        }));
    }
    rows.iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn warehouse_lineage_streams_records_and_shapes_its_output() {
    let tmp = make_temp_dir("warehouse-scale");
    let jobs = tmp.join("jobs.jsonl");
    std::fs::write(&jobs, scale_history()).unwrap();
    let jobs = jobs.to_str().unwrap();
    let base = ["warehouse-lineage", "--jobs", jobs, "--root", "proj.raw.*"];
    let with = |extra: &[&str]| {
        let mut args: Vec<&str> = base.to_vec();
        args.extend_from_slice(extra);
        cli(&args, b"")
    };

    // the default document: ten job ids at most in a detail, repeated runs folded
    let (out, _, code) = with(&["--target", "proj.mart.big"]);
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::WarehouseLineage, &out);
    let big = doc["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "proj.mart.big")
        .unwrap();
    assert!(big["detail"]
        .as_str()
        .unwrap()
        .contains("big_09 and 2 more)"));
    assert!(doc.get("chain_steps").is_none());
    let (out, _, _) = with(&["--target", "proj.mart.big", "--detail-job-ids", "0"]);
    assert!(out.contains("(12 jobs)"), "{out}");

    // a target's cone is the full document's rows for it
    let (full, _, _) = with(&[]);
    let full: Value = serde_json::from_str(&full).unwrap();
    let (one, _, _) = with(&["--target", "proj.mart.m3"]);
    let one: Value = serde_json::from_str(&one).unwrap();
    let rows_of = |doc: &Value| -> Vec<Value> {
        doc["columns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["table"] == "proj.mart.m3")
            .cloned()
            .collect()
    };
    assert_eq!(rows_of(&one), rows_of(&full));
    assert_eq!(
        one["columns"].as_array().unwrap().len(),
        rows_of(&one).len()
    );
    assert_eq!(rows_of(&one)[0]["writer_runs"], 2);

    // shared chains and compact output
    let (out, _, code) = with(&[
        "--target",
        "proj.mart.m3",
        "--chains",
        "shared",
        "--compact",
        "--detail-job-ids",
        "3",
    ]);
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::WarehouseLineage, &out);
    let hub = doc["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "proj.raw.hub")
        .unwrap();
    assert_eq!(hub["readers"].as_array().unwrap().len(), 3);
    assert_eq!(hub["readers_total"], 8);
}

#[test]
fn warehouse_lineage_jsonl_is_one_valid_record_per_line() {
    let tmp = make_temp_dir("warehouse-jsonl");
    let jobs = tmp.join("jobs.jsonl");
    std::fs::write(&jobs, scale_history()).unwrap();
    let args = [
        "warehouse-lineage",
        "--jobs",
        jobs.to_str().unwrap(),
        "--root",
        "proj.raw.*",
        "--target",
        "proj.mart.m1",
        "--format",
        "jsonl",
        "--chains",
        "shared",
    ];
    let (out, _, code) = cli(&args, b"");
    assert_eq!(code, Some(0), "{out}");
    let (again, _, _) = cli(&args, b"");
    assert_eq!(out, again, "the same inputs give the same bytes");

    let schema: Value =
        serde_json::from_str(kumosql_cli::WAREHOUSE_LINEAGE_RECORDS_SCHEMA).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let records: Vec<Value> = out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for record in &records {
        if !validator.is_valid(record) {
            let errors: Vec<String> = validator
                .iter_errors(record)
                .map(|e| e.to_string())
                .collect();
            panic!(
                "record failed schema validation:\n{}\n{record:#}",
                errors.join("\n")
            );
        }
    }
    let kinds: Vec<&str> = records
        .iter()
        .map(|r| r["record"].as_str().unwrap())
        .collect();
    assert_eq!(&kinds[..3], ["header", "inputs", "summary"]);
    assert!(kinds.contains(&"table") && kinds.contains(&"column"));
    assert_eq!(records[0]["schema"], "kumosql/warehouse-lineage-records/v1");

    // an unknown form is an argument error
    let bad = [&args[..8], &["--format", "xml"]].concat();
    let (_, _, code) = cli(&bad, b"");
    assert_ne!(code, Some(0));
}

#[test]
fn warehouse_lineage_preserves_sanitized_job_history_error_reason() {
    let tmp = make_temp_dir("warehouse-bad-jobs");
    let bad_jobs = tmp.join("bad.json");
    std::fs::write(&bad_jobs, "[{\"query\": \"SELECT secret_col FROM t\"},").unwrap();
    let (out, err, code) = cli(
        &[
            "warehouse-lineage",
            "--jobs",
            bad_jobs.to_str().unwrap(),
            "--root",
            "proj.raw.*",
            "--target",
            "proj.mart.orders",
        ],
        b"",
    );
    assert_ne!(code, Some(0));
    let combined = format!("{out}\n{err}");
    assert!(
        combined.contains("bad.json") && combined.contains("job-history export"),
        "expected sanitized structural error reason, got: {combined}"
    );
    assert!(!combined.contains("secret_col"), "leaked SQL: {combined}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn warehouse_lineage_rejects_empty_sql_job_wrapper_with_sanitized_diagnostic() {
    let tmp = make_temp_dir("warehouse-empty-sql-wrapper");
    let wrapper = tmp.join("jobs.json");
    std::fs::write(
        &wrapper,
        r#"{"jobs": [{"job_id": "j1", "tables": ["proj.ds.secret_table"]}]}"#,
    )
    .unwrap();
    let (out, err, code) = cli(
        &[
            "warehouse-lineage",
            "--jobs",
            wrapper.to_str().unwrap(),
            "--root",
            "proj.raw.*",
        ],
        b"",
    );
    assert_ne!(code, Some(0), "expected non-zero exit, stdout: {out}");
    let combined = format!("{out}\n{err}");
    assert!(
        combined.contains("jobs.json") && combined.contains("1 row(s)"),
        "expected sanitized diagnostic naming file and row count, got: {combined}"
    );
    assert!(
        !combined.contains("secret_table"),
        "must not leak row contents: {combined}"
    );

    // An explicit empty wrapper `{"jobs": []}` remains valid with `inputs.jobs: 0`.
    let empty = tmp.join("empty.json");
    std::fs::write(&empty, r#"{"jobs": []}"#).unwrap();
    let (out, _, code) = cli(
        &[
            "warehouse-lineage",
            "--jobs",
            empty.to_str().unwrap(),
            "--root",
            "proj.raw.*",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::WarehouseLineage, &out);
    assert_eq!(doc["inputs"]["jobs"], 0);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pipeline_graph_excludes_benign_operations_scc_and_matches_schema() {
    let dir = make_temp_dir("graph-benign-ops");
    let write = |relative: &str, text: &str| {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\ndefaultLocation: US\n",
    );
    write(
        "definitions/raw_events.sqlx",
        "config {type: \"declaration\"}",
    );
    write(
        "definitions/daily.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"raw_events\")}\npost_operations {\n  INSERT INTO ${ref(\"audit\")} SELECT id FROM ${ref(\"raw_events\")}\n}\n",
    );
    write(
        "definitions/audit.sqlx",
        "config {type: \"table\"}\nSELECT id FROM ${ref(\"daily\")}\n",
    );
    let (out, _, code) = cli(&["pipeline-graph", dir.to_str().unwrap()], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::PipelineGraph, &out);
    assert_eq!(doc["cycles"], json!([]));
    assert!(doc["cycle_details"]["cycles"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        doc["cycle_details"]["benign"][0]["class"],
        "operations_dependency"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sqlx_validate_script_format_duckdb_and_simplify_fd() {
    // 1. sql-validate accepts static SQLX view/table/assertion queries and rejects unsafe ones.
    for valid_sqlx in [
        "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}",
        "config { type: \"table\", schema: \"mart\" }\njs { const unused = 1; }\nSELECT id FROM ${resolve(\"raw\", \"orders\")}",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL",
        "\u{feff}config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}",
    ] {
        let (out, _, code) = cli(&["sql-validate", valid_sqlx], b"");
        assert_eq!(code, Some(0), "{valid_sqlx}: {out}");
        let doc = validate(Command::SqlValidate, &out);
        assert_eq!(doc["valid"], true, "{valid_sqlx}: {doc:#}");
        assert_eq!(doc["reasons"], json!([]));
    }
    for invalid_sqlx in [
        "config { type: \"operations\" }\nSELECT 1",
        "config { type: \"table\" }\npre_operations { DELETE FROM ${self()} WHERE id = 1 }\nSELECT id FROM ${ref(\"orders\")}",
        "config { type: \"table\" }\npost_operations { ALTER TABLE ${self()} SET OPTIONS (description = 'x') }\nSELECT id FROM ${ref(\"orders\")}",
        "config { type: \"incremental\" }\nSELECT id FROM ${ref(\"orders\")}\n${when(incremental(), \"WHERE id > 0\")}",
        "config { type: \"view\" }\nSELECT '${ref(\"orders\")}'",
    ] {
        let (out, _, code) = cli(&["sql-validate", invalid_sqlx], b"");
        assert_eq!(code, Some(0), "{invalid_sqlx}: {out}");
        let doc = validate(Command::SqlValidate, &out);
        assert_eq!(doc["valid"], false, "{invalid_sqlx}: {doc:#}");
        assert!(!doc["reasons"].as_array().unwrap().is_empty());
    }

    // 2. sql-script classifies SQLX statements instead of returning unknown/other.
    let view_sqlx = "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}";
    let (out, _, code) = cli(&["sql-script", view_sqlx], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlScript, &out);
    assert_eq!(doc["leaf_statements"], 1);
    assert_eq!(doc["unknown_count"], 0, "{doc:#}");
    assert_eq!(doc["statements"][0]["kind"], "select");
    assert_eq!(doc["statements"][0]["disposition"], "kept");
    assert!(doc["statements"][0]["line"].as_u64().unwrap() >= 1);

    let ops_sqlx = "config { type: \"table\" }\npre_operations {\n  DELETE FROM ${self()} WHERE id < 0\n}\nSELECT id FROM ${ref(\"orders\")}";
    let (out, _, code) = cli(&["sql-script", ops_sqlx], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SqlScript, &out);
    assert_eq!(doc["leaf_statements"], 2, "{doc:#}");
    assert_eq!(doc["unknown_count"], 0, "{doc:#}");
    assert_eq!(doc["writes_count"], 1, "{doc:#}");

    // 3. Inline/stdin format supports incremental SQLX, ${self()}, helpers, CRLF, and mixed endings.
    let inc_sqlx = "config { type: \"incremental\" }\r\nselect  id, name\r\nfrom ${ref(\"orders\")}\r\n${when(incremental(), `where id > (select max(id) from ${self()})`)}\r\n";
    let (out, _, code) = cli(&["format", "-"], inc_sqlx.as_bytes());
    assert_eq!(code, Some(0), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let formatted = doc["sql"].as_str().unwrap();
    assert!(
        formatted.contains("${when(incremental(), `where id > (select max(id) from ${self()})`)}"),
        "{formatted}"
    );
    assert!(formatted.contains("SELECT"), "{formatted}");
    assert_eq!(
        formatted.matches("\r\n").count(),
        formatted.matches('\n').count()
    );

    let mixed_sqlx = "config { type: \"view\" }\r\nselect  id\nfrom ${ref(\"orders\")}\r\n";
    let (out, _, code) = cli(&["format", "-"], mixed_sqlx.as_bytes());
    assert_eq!(code, Some(0), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let formatted = doc["sql"].as_str().unwrap();
    assert!(
        !formatted.contains('\r'),
        "mixed line endings should normalize to LF: {formatted:?}"
    );

    // 4. translate-duckdb translates new standard BigQuery functions and sanitizes SQLX errors.
    let (out, _, code) = cli(
        &[
            "translate-duckdb",
            "SELECT CURRENT_DATE(), CURRENT_DATETIME(), DATE(2026, 1, 15), DATE_SUB(d, INTERVAL 7 DAY), REGEXP_REPLACE(s, 'a+', 'b') FROM orders",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::TranslateDuckdb, &out);
    assert_eq!(doc["supported"], true, "{doc:#}");
    let duck = doc["sql"].as_str().unwrap();
    assert!(duck.contains("current_date"), "{duck}");
    assert!(duck.contains("make_date(2026, 1, 15)"), "{duck}");
    assert!(duck.contains("to_days(CAST(7 AS INTEGER))"), "{duck}");
    assert!(
        duck.contains("regexp_replace(\"s\", 'a+', 'b', 'g')"),
        "{duck}"
    );

    let (out, _, code) = cli(
        &[
            "translate-duckdb",
            "config { type: \"view\" }\nSELECT FORMAT_DATE('%Y', d) FROM ${ref(\"orders\")}",
            "--bindings-json",
            r#"{"relations":{"orders":"main.orders"}}"#,
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::TranslateDuckdb, &out);
    assert_eq!(doc["supported"], false, "{doc:#}");
    assert!(
        doc["unsupported_reason"]
            .as_str()
            .unwrap()
            .contains("FORMAT_DATE"),
        "{doc:#}"
    );

    let (out, _, code) = cli(
        &[
            "translate-duckdb",
            "config { type: \"view\" }\nSELECT private_custom_udf(d) FROM ${ref(\"orders\")}",
            "--bindings-json",
            r#"{"relations":{"orders":"main.orders"}}"#,
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::TranslateDuckdb, &out);
    assert_eq!(doc["supported"], false, "{doc:#}");
    assert!(!out.contains("private_custom_udf"), "{doc:#}");
    assert_eq!(doc["unsupported_reason"], "an unsupported function");

    // 5. simplify-fd restores SQLX table references in premises instead of leaking __sqlx_ tokens.
    let fd_sqlx = "SELECT DISTINCT col_1, col_2 FROM ${ref('orders')}";
    let fd_facts = r#"{"orders":{"unique_keys":[["col_1"]]}}"#;
    let (out, _, code) = cli(&["simplify-fd", fd_sqlx, "--fds-json", fd_facts], b"");
    assert_eq!(code, Some(0), "{out}");
    let doc = validate(Command::SimplifyFd, &out);
    assert_eq!(doc["changed"], true, "{doc:#}");
    assert!(
        !out.contains("__sqlx_"),
        "internal placeholder leaked: {doc:#}"
    );
    assert!(
        doc["applied"][0]["premises"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().contains("${ref('orders')}")),
        "{doc:#}"
    );
}

#[test]
fn reduce_keeps_models_that_read_each_other_as_written() {
    let dir = make_temp_dir("reduce-cycle");
    let write = |relative: &str, text: &str| {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\ndefaultLocation: US\n",
    );
    for (name, body) in [
        ("orders", "SELECT id FROM ${ref(\"payments\")}"),
        ("payments", "SELECT id FROM ${ref(\"orders\")}"),
        ("totals", "SELECT id FROM ${ref(\"orders\")}"),
    ] {
        write(
            &format!("definitions/{name}.sqlx"),
            &format!("config {{type: \"table\"}}\n{body}\n"),
        );
    }
    let (out, err, code) = cli(&["reduce", dir.to_str().unwrap(), "--keep", "totals"], b"");
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(Command::Reduce, &out);
    let pinned = doc["fixed"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["why"].as_str().is_some_and(|w| w.contains("cycle")))
        .count();
    assert_eq!(pinned, 2, "{doc:#}");
    let _ = std::fs::remove_dir_all(&dir);
}
