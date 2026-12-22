//! `kumosql catalog import`, `check` and `export`: OpenMetadata entity files into a
//! `kumosql/catalog/v1` catalog, and catalogs checked and written as OpenMetadata.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{run, Command, Request};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn catalog_request_schema() -> Value {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../kumosql-api/schemas/v1/requests/catalog.schema.json"),
    )
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn cli(args: &[&str]) -> (Value, String, i32) {
    let out = Process::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the kumosql binary runs");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    let doc = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (doc, format!("{stdout}{stderr}"), out.status.code().unwrap())
}

fn assert_valid(schema: &Value, doc: &Value) {
    jsonschema::meta::validate(schema).unwrap();
    let validator = jsonschema::validator_for(schema).unwrap();
    let errors: Vec<String> = validator.iter_errors(doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc:#}");
}

#[test]
fn imports_a_folder_of_openmetadata_files() {
    let dir = fixtures().join("openmetadata");
    let (doc, output, code) = cli(&["catalog", "import", dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{output}");
    let schema: Value = serde_json::from_str(Command::CatalogImport.json_schema()).unwrap();
    assert_valid(&schema, &doc);
    assert_eq!(doc["schema"], "kumosql/catalog-import/v1");
    assert_eq!(doc["source"], "openmetadata");
    assert_eq!(doc["files"], 3);
    assert_eq!(
        doc["entities"],
        json!({"glossaryTerm": 1, "metric": 2, "table": 1})
    );
    assert_eq!(doc["findings"], json!([]));
    assert_eq!(
        doc["skipped"],
        json!([{
            "file": "glossary/terms.yaml",
            "entity_type": "user",
            "name": "analyst",
            "reason": "entity type is not imported into the catalog"
        }])
    );

    let catalog = &doc["catalog"];
    assert_valid(&catalog_request_schema(), catalog);
    let table = &catalog["tables"][0];
    assert_eq!(table["name"], "warehouse.shop.sales.orders");
    assert_eq!(table["certification"], "Certification.Gold");
    assert_eq!(table["glossary_terms"], json!(["Business.NetRevenue"]));
    assert_eq!(
        table["extensions"],
        json!({
            "tableType": "Regular",
            "columns": [
                {"name": "order_id", "dataType": "STRING"},
                {"name": "region", "dataType": "STRING"}
            ]
        })
    );
    assert_eq!(
        catalog["column_descriptions"],
        json!([
            {"table": "warehouse.shop.sales.orders", "column": "order_id", "description": "Order identifier."},
            {"table": "warehouse.shop.sales.orders", "column": "region", "description": "Sales region code."}
        ])
    );
    let revenue = &catalog["metrics"][1];
    assert_eq!(revenue["name"], "revenue");
    assert_eq!(
        revenue["expression"],
        json!({"code": "SUM(amount) - SUM(refund_amount)", "language": "SQL"})
    );
    assert!(revenue.get("source_ref").is_none());
    assert_eq!(
        catalog["domains"],
        json!([{"name": "commerce", "display_name": "Commerce"}])
    );

    // the library call prints the same document
    let output = run(
        &Request::CatalogImport {
            paths: vec![dir.clone()],
        },
        false,
    );
    assert_eq!(output.exit_code, 0);
    assert_eq!(serde_json::from_str::<Value>(&output.stdout).unwrap(), doc);
}

#[test]
fn input_errors_name_the_file_but_never_its_content() {
    let bad = fixtures().join("openmetadata_bad");
    let (doc, output, code) = cli(&[
        "catalog",
        "import",
        bad.join("broken.json").to_str().unwrap(),
    ]);
    assert_eq!(code, 2, "{output}");
    assert_eq!(doc["error"]["kind"], "bad_input");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("broken.json"), "{message}");
    assert!(!output.contains("secret_value_123"), "{output}");
    assert!(!message.contains(&fixtures().to_string_lossy().into_owned()));

    let (doc, _, code) = cli(&["catalog", "import", bad.join("notes.txt").to_str().unwrap()]);
    assert_eq!(code, 2);
    assert_eq!(doc["error"]["kind"], "bad_input");

    let (doc, _, code) = cli(&[
        "catalog",
        "import",
        bad.join("missing.json").to_str().unwrap(),
    ]);
    assert_eq!(code, 2);
    assert_eq!(doc["error"]["kind"], "not_found");

    // a folder skips files it does not read (notes.txt) but stops at one it cannot parse
    let (doc, output, code) = cli(&["catalog", "import", bad.to_str().unwrap()]);
    assert_eq!(code, 2);
    assert_eq!(doc["error"]["kind"], "bad_input");
    assert!(!output.contains("secret_value_123"), "{output}");

    let (_, _, code) = cli(&["catalog", "import"]);
    assert_eq!(code, 2);
}

#[test]
fn output_schema_embeds_the_catalog_request_schema() {
    let schema: Value = serde_json::from_str(Command::CatalogImport.json_schema()).unwrap();
    let mut expected = catalog_request_schema();
    let object = expected.as_object_mut().unwrap();
    object.remove("$schema");
    object.remove("$id");
    let text = expected
        .to_string()
        .replace("\"#/$defs/", "\"#/$defs/catalog/$defs/");
    assert_eq!(
        schema["$defs"]["catalog"],
        serde_json::from_str::<Value>(&text).unwrap()
    );
}

#[test]
fn catalog_request_schema_accepts_new_fields_and_existing_documents() {
    let schema = catalog_request_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    // a catalog valid before the optional fields existed
    assert!(validator.is_valid(&json!({
        "schema": "kumosql/catalog/v1",
        "domains": [{"name": "commerce", "owner": "analytics-team"}],
        "metrics": [{"name": "revenue", "source_ref": "orders.revenue", "tier": "certified"}],
        "tables": [{"name": "shop.orders", "glossary_terms": ["net_revenue"]}],
        "glossary": [{"name": "net_revenue", "description": "Net revenue."}],
        "dashboards": [{"name": "overview", "tables": ["shop.orders"], "metrics": ["revenue"]}]
    })));
    assert!(validator.is_valid(&json!({
        "schema": "kumosql/catalog/v1",
        "metrics": [{"name": "margin", "expression": {"code": "SUM(a) - SUM(b)", "language": "SQL"}}],
        "column_descriptions": [{"column": "region", "description": "Region code."}],
        "measure_descriptions": [{"source_ref": "orders.revenue", "description": "Net revenue."}],
        "metric_groups": [{"name": "finance", "metrics": ["margin"]}],
        "pipelines": [{"name": "nightly", "schedule": "daily", "produces": ["shop.orders"]}],
        "data_products": [{"name": "kpis", "owners": ["a", "b"], "output_specs": ["summary"]}],
        "extensions": {"anything": {"nested": [1, null, "x"]}}
    })));
    for bad in [
        json!({"schema": "kumosql/catalog/v1", "metrics": [{"name": "m"}]}),
        json!({"schema": "kumosql/catalog/v1", "metrics": [{"name": "m", "expression": {"language": "SQL"}}]}),
        json!({"schema": "kumosql/catalog/v1", "column_descriptions": [{"column": "c"}]}),
        json!({"schema": "kumosql/catalog/v1", "measure_descriptions": [{"source_ref": "nodot", "description": "x"}]}),
        json!({"schema": "kumosql/catalog/v1", "pipelines": [{"name": "p", "cron": "x"}]}),
        json!({"schema": "kumosql/catalog/v1", "extensions": []}),
    ] {
        assert!(!validator.is_valid(&bad), "{bad}");
    }
}

#[test]
fn a_catalog_is_checked_as_a_whole_then_exported() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-catalog-files")
        .join(std::process::id().to_string());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("parts")).unwrap();
    let file = |name: &str, text: &str| {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    // the domain is in one file and its reader in another
    let tables = file(
        "parts/tables.yaml",
        "schema: kumosql/catalog/v1\ntables:\n  - name: shop.orders\n    domain: Sales\n",
    );
    let domains = file(
        "domains.json",
        r#"{"schema": "kumosql/catalog/v1", "domains": [{"name": "Sales"}]}"#,
    );
    let parts = dir.join("parts").to_str().unwrap().to_string();

    let (whole, output, code) = cli(&["catalog", "check", &parts, &domains]);
    assert_eq!(code, 0, "{output}");
    let check: Value = serde_json::from_str(Command::CatalogCheck.json_schema()).unwrap();
    assert_valid(&check, &whole);
    assert_eq!(whole["valid"], true);
    assert_eq!(whole["counts"]["tables"], 1);
    assert_eq!(whole["counts"]["domains"], 1);

    let (part, output, code) = cli(&["catalog", "check", &tables, "--fail-on", "findings"]);
    assert_eq!(code, 3, "{output}");
    assert_valid(&check, &part);
    assert_eq!(part["valid"], false);
    assert_eq!(part["findings"][0]["kind"], "dangling_domain");
    assert_eq!(part["gates"][0]["passed"], false);

    let (exported, output, code) = cli(&["catalog", "export", &parts, &domains]);
    assert_eq!(code, 0, "{output}");
    let export: Value = serde_json::from_str(Command::CatalogExport.json_schema()).unwrap();
    assert_valid(&export, &exported);
    assert_eq!(exported["target"], "openmetadata");
    assert_eq!(exported["export"]["domains"].as_array().unwrap().len(), 1);
    assert_eq!(exported["export"]["tables"].as_array().unwrap().len(), 1);

    // an invalid catalog is not exported, and an error quotes no value of the file
    let (_, output, code) = cli(&["catalog", "export", &tables]);
    assert_eq!(code, 2, "{output}");
    let broken = file(
        "broken.yaml",
        "schema: kumosql/catalog/v1\ntables: {private_name: 1}\n",
    );
    let (_, output, code) = cli(&["catalog", "check", &broken]);
    assert_eq!(code, 2, "{output}");
    assert!(!output.contains("private_name"), "{output}");
    let _ = std::fs::remove_dir_all(&dir);
}
