//! `kumosql assertions` through the library: reason codes, documented keys and the round trip,
//! on the fixture project of the CLI tests. No schema validation here (the CLI tests do that).

use std::path::{Path, PathBuf};

use kumosql_api::{run, Request};
use serde_json::{json, Value};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-cli/tests/fixtures/assertions")
}

fn request(documented: &[&str], contracts: Option<PathBuf>) -> Request {
    Request::Assertions {
        compiled: None,
        project_dir: fixtures().join("project"),
        documented_keys: documented.iter().map(|d| fixtures().join(d)).collect(),
        contracts,
        schema: None,
    }
}

fn document(request: &Request) -> Value {
    let output = run(request, false);
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

#[test]
fn every_assertion_is_mined_or_has_a_reason_code() {
    let doc = document(&request(&[], None));
    assert_eq!(doc["schema"], "kumosql/assertions/v1");
    let entries = doc["assertions"].as_array().unwrap();
    assert_eq!(entries.len(), doc["summary"]["assertions"]);
    for e in entries {
        match e["status"].as_str().unwrap() {
            "mined" => assert!(!e["facts"].as_array().unwrap().is_empty(), "{e}"),
            _ => assert!(!e["reasons"].as_array().unwrap().is_empty(), "{e}"),
        }
    }
    let codes: Vec<&str> = entries
        .iter()
        .flat_map(|e| e["reasons"].as_array().into_iter().flatten())
        .map(|r| r["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"computed_row_condition"), "{codes:?}");
    assert!(codes.contains(&"unsupported_shape"), "{codes:?}");
    // the arithmetic condition is mined, not declined
    let arithmetic = entries
        .iter()
        .find(|e| e["kind"] == "row_condition" && e["status"] == "mined")
        .expect("`subtotal + tax = total` is mined");
    assert_eq!(arithmetic["model"], "demo.mart.orders");
    assert_eq!(doc["summary"]["unmined"], 2);
    // without documents: no documented keys, and no expectations to compare
    assert_eq!(doc["documented_keys"], json!([]));
    assert_eq!(doc["round_trip"]["counts"]["missing"], 0);
    assert_eq!(doc["docs"]["files"], 0);
}

#[test]
fn documented_keys_get_a_status_each() {
    let doc = document(&request(&["docs"], None));
    let status = |table: &str| {
        doc["documented_keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["table"] == table)
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status("mart.orders"), "declared");
    assert_eq!(status("mart.order_items"), "missing_non_null");
    assert_eq!(status("mart.customers"), "missing_unique");
    assert_eq!(status("mart.invoices"), "model_not_found");
    assert_eq!(doc["docs"]["files"], 1);
    assert_eq!(doc["docs"]["files_with_keys"], 1);
    // the document is named by a relative label, never an absolute path
    assert_eq!(doc["documented_keys"][0]["doc"], "docs/tables.md");
    let text = serde_json::to_string(&doc).unwrap();
    assert!(!text.contains(&fixtures().to_string_lossy().into_owned()));
    let counts = &doc["round_trip"]["counts"];
    assert_eq!(counts["matched"], 5);
    assert_eq!(counts["missing"], 2);
    // the output is deterministic
    assert_eq!(doc, document(&request(&["docs"], None)));
}

#[test]
fn a_file_and_a_folder_name_the_same_documents() {
    let by_file = document(&request(&["docs/tables.md"], None));
    let by_folder = document(&request(&["docs"], None));
    assert_eq!(by_file["documented_keys"].as_array().unwrap().len(), 4);
    assert_eq!(
        by_file["documented_keys"].as_array().unwrap().len(),
        by_folder["documented_keys"].as_array().unwrap().len()
    );
    assert_eq!(by_file["documented_keys"][0]["doc"], "tables.md");
}

#[test]
fn a_missing_documented_path_is_not_found() {
    let output = run(&request(&["no_such_docs"], None), false);
    assert_eq!(output.exit_code, 2);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["error"]["kind"], "not_found");
    assert!(!output
        .stdout
        .contains(&fixtures().to_string_lossy().into_owned()));
}

#[test]
fn contracts_add_expected_checks() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("assertions_contracts");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("contracts.yaml");
    let mut set = kumosql_contracts::ContractSet::named("expected");
    let key = |cols: &[&str]| {
        kumosql_facts::Fact::unique("demo.mart.customers")
            .columns(cols.iter().copied())
            .build()
            .unwrap()
    };
    // expected and absent; and a key on a superset of the declared columns
    set.add(kumosql_contracts::Contract::declared(key(&["customer_id"])))
        .unwrap();
    let wide = kumosql_facts::Fact::unique("demo.mart.order_items")
        .columns(["order_id"])
        .build()
        .unwrap();
    set.add(kumosql_contracts::Contract::declared(wide))
        .unwrap();
    // a disabled contract and one of a kind the comparison does not cover are counted, not compared
    set.add(kumosql_contracts::Contract::declared(key(&["email"])).disabled())
        .unwrap();
    let fd =
        kumosql_facts::Fact::functional_dependency("demo.mart.orders", ["order_id"], ["total"])
            .build()
            .unwrap();
    set.add(kumosql_contracts::Contract::declared(fd)).unwrap();
    std::fs::write(&manifest, set.to_json().unwrap()).unwrap();

    let doc = document(&request(&[], Some(manifest)));
    let counts = &doc["round_trip"]["counts"];
    assert_eq!(counts["missing"], 1, "{doc}");
    assert_eq!(counts["weaker"], 1, "{doc}");
    assert_eq!(doc["round_trip"]["contracts_not_compared"], 2);
    let items = doc["round_trip"]["items"].as_array().unwrap();
    let weaker = items.iter().find(|i| i["status"] == "weaker").unwrap();
    assert_eq!(weaker["relation"], "demo.mart.order_items");
    assert_eq!(weaker["expected_from"]["from"], "contract");
}

#[test]
fn scanned_documents_without_keys_blocks_give_one_deterministic_hint() {
    let doc = document(&request(&["docs_no_keys"], None));
    assert_eq!(doc["docs"]["files"], 3);
    assert_eq!(doc["docs"]["files_with_keys"], 0);
    let hints = doc["hints"].as_array().unwrap();
    assert_eq!(hints.len(), 1, "{doc}");
    assert_eq!(hints[0]["code"], "no_documented_keys");
    assert_eq!(hints[0]["files_scanned"], 3);
    assert!(hints[0]["example"].as_str().unwrap().contains("keys:"));
    // fixed text and a count only: no file name or content
    let text = hints[0].to_string();
    for private in ["overview", "notes", "empty", "Warehouse", "data-platform"] {
        assert!(!text.contains(private), "{text}");
    }
    assert_eq!(document(&request(&["docs_no_keys"], None)), doc);
}

#[test]
fn a_documented_keys_block_in_any_file_silences_the_hint() {
    let doc = document(&request(&["docs"], None));
    assert!(doc.get("hints").is_none(), "{doc}");
    let doc = document(&request(&["docs", "docs_no_keys"], None));
    assert_eq!(doc["docs"]["files_with_keys"], 1);
    assert!(doc.get("hints").is_none(), "{doc}");
}

#[test]
fn no_hint_without_documents_to_scan() {
    let doc = document(&request(&[], None));
    assert!(doc.get("hints").is_none(), "{doc}");
}
