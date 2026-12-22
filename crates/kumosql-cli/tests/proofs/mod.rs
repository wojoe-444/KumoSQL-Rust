use super::{checked, compact, fixture, input_error, kumosql, ok, schema_of};
use serde_json::Value;

fn compare(extra: &[&str]) -> Value {
    let left = include_str!("../fixtures/proofs/grouped.sql");
    let right = include_str!("../fixtures/proofs/representative.sql");
    let mut args = vec!["prove", left, right, "--offline"];
    args.extend_from_slice(extra);
    let run = kumosql(&args);
    compact(&run);
    checked(&run, "prove")
}

#[test]
fn grouping_requires_an_admitted_dependency() {
    let fd = fixture("proofs/fd.json");
    let schema = fixture("proofs/schema.json");
    let proof = compare(&["--contracts", &fd, "--schema", &schema]);
    assert_eq!(proof["status"], "proven", "{proof}");
    assert!(proof["assumptions"].to_string().contains("(a) -> (b) in t"));
    assert_eq!(proof["contract_assumptions"].as_array().unwrap().len(), 1);
    assert_eq!(proof["applied_facts"].as_array().unwrap().len(), 1);
    assert_eq!(compare(&["--contracts", &fd])["status"], "proven");
    assert_eq!(compare(&["--schema", &schema])["status"], "not_equivalent");
    let excluded = compare(&["--contracts", &fixture("proofs/disabled.json")]);
    assert_ne!(excluded["status"], "proven");
    assert_eq!(excluded["applied_facts"], serde_json::json!([]));
    assert!(!excluded["excluded_contracts"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn inconclusive_is_a_successful_report() {
    let volatile = include_str!("../fixtures/proofs/volatile.sql");
    // identical text is the same query
    let run = kumosql(&["prove", volatile, volatile, "--pretty"]);
    ok(&run);
    let same = checked(&run, "prove");
    assert_eq!(same["status"], "proven", "{same}");
    assert!(same.get("unknown_reason").is_none());
    // a layout-only edit is the same query too
    let spaced = volatile.replacen("SELECT", "SELECT ", 1);
    let run = kumosql(&["prove", volatile, &spaced, "--pretty"]);
    ok(&run);
    assert_eq!(checked(&run, "prove")["status"], "proven");
    // a respelled volatile query is still a successful report, with a typed reason
    let respelled = volatile.replacen(" AS ", " ", 1);
    assert_ne!(respelled, volatile);
    let run = kumosql(&["prove", volatile, &respelled, "--pretty"]);
    ok(&run);
    let report = checked(&run, "prove");
    assert_eq!(report["status"], "unknown", "{report}");
    let reason = &report["unknown_reason"];
    assert_eq!(reason["code"], "nondeterministic", "{report}");
    assert!(!reason["location"]["scope"].as_str().unwrap().is_empty());
    assert!(!reason["resolution"]["detail"].as_str().unwrap().is_empty());
}

#[test]
fn mined_assertions_export_live_and_disabled_claims_and_decline_merge_keys() {
    let project = fixture("proofs/project");
    let run = kumosql(&["facts", &project, "--offline"]);
    compact(&run);
    assert_eq!(run.stdout, kumosql(&["facts", &project]).stdout);
    let doc = checked(&run, "facts");
    let contracts = doc["manifest"]["contracts"].as_array().unwrap();
    let mined = doc["mined"].as_array().unwrap();
    assert_eq!(mined.len(), 3, "{doc}");
    assert_eq!(contracts.len(), mined.len());
    assert!(mined
        .iter()
        .any(|f| f["origin"]["shape"] == "duplicate_key"));
    assert!(doc["unmined"]
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u["code"] == "merge_key"));
    assert_eq!(
        contracts.iter().filter(|c| c["disabled"] == true).count(),
        1
    );
    for (item, contract) in mined.iter().zip(contracts) {
        assert_eq!(item["fact"]["fact"], contract["fact"]["kind"]);
        assert_eq!(contract["disabled"] == true, item["status"] != "enabled");
    }
}

#[test]
fn generated_checks_cover_mixed_nulls_and_do_not_approximate_unsafe_refs() {
    let fd = fixture("proofs/fd.json");
    let run = kumosql(&["checks", &fd, "--offline"]);
    compact(&run);
    assert_eq!(run.stdout, kumosql(&["checks", &fd]).stdout);
    let doc = checked(&run, "checks");
    let check = &doc["checks"][0];
    assert_eq!(check["id"], "a_determines_b");
    for body in [
        &check["violation_sql"]["sql"],
        &check["dataform_assertion"]["source"],
    ] {
        let text = body.as_str().unwrap();
        assert!(text.contains("COUNT(DISTINCT") && text.contains("< COUNT(*)"));
    }
    let assertion = &check["dataform_assertion"];
    assert!(assertion["source"]
        .as_str()
        .unwrap()
        .contains(r#"${ref("t")}"#));
    assert!(assertion["file_name"].as_str().unwrap().ends_with(".sqlx"));
    assert_eq!(assertion["fact"], check["violation_sql"]["fact"]);
    let run = kumosql(&["checks", &fixture("proofs/unsafe.json")]);
    compact(&run);
    let doc = checked(&run, "checks");
    assert_eq!(doc["checks"][0]["violation_sql"]["status"], "generated");
    assert_eq!(
        doc["checks"][0]["dataform_assertion"]["status"],
        "unsupported"
    );
}

#[test]
fn invalid_contracts_do_not_echo_file_contents() {
    let run = kumosql(&["checks", &fixture("proofs/grouped.sql")]);
    input_error(&run, "bad_input");
    assert!(!run.stdout.contains("SELECT") && !run.stderr.contains("SELECT"));
}

#[test]
fn yaml_contracts_and_broadened_schemas_work_in_prove_and_checks() {
    let fd_yaml = fixture("proofs/fd.yaml");
    let fd_json = fixture("proofs/fd.json");
    let tables_schema = fixture("proofs/schema_tables.json");
    let bq_schema = fixture("proofs/schema_bq.yaml");

    let proof_tables = compare(&["--contracts", &fd_yaml, "--schema", &tables_schema]);
    assert_eq!(proof_tables["status"], "proven", "{proof_tables}");
    assert_eq!(proof_tables["applied_facts"].as_array().unwrap().len(), 1);

    let proof_bq = compare(&["--contracts", &fd_yaml, "--schema", &bq_schema]);
    assert_eq!(proof_bq["status"], "proven", "{proof_bq}");
    assert_eq!(proof_bq["applied_facts"].as_array().unwrap().len(), 1);

    // Without contracts, the broadened schema still detects non-equivalence.
    assert_eq!(
        compare(&["--schema", &tables_schema])["status"],
        "not_equivalent"
    );
    assert_eq!(
        compare(&["--schema", &bq_schema])["status"],
        "not_equivalent"
    );

    // `kumosql checks` produces identical output for YAML and JSON manifests.
    let checks_yaml = kumosql(&["checks", &fd_yaml, "--offline"]);
    let checks_json = kumosql(&["checks", &fd_json, "--offline"]);
    compact(&checks_yaml);
    compact(&checks_json);
    assert_eq!(
        checked(&checks_yaml, "checks")["checks"],
        checked(&checks_json, "checks")["checks"]
    );
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_proof_is_recorded_on_request_and_replays_offline() {
    let dir = scratch("record");
    let record = dir.join("record.json").to_string_lossy().into_owned();
    let fd = fixture("proofs/fd.json");
    let schema = fixture("proofs/schema.json");
    let left = include_str!("../fixtures/proofs/grouped.sql");
    let right = include_str!("../fixtures/proofs/representative.sql");

    // without --record the command writes nothing and the report still carries the evidence
    let plain = kumosql(&[
        "prove",
        left,
        right,
        "--offline",
        "--contracts",
        &fd,
        "--schema",
        &schema,
    ]);
    compact(&plain);
    let plain = checked(&plain, "prove");
    assert_eq!(plain["record"]["status"], "proven");
    assert!(plain["record"].get("inputs").is_none());
    assert_eq!(
        plain["record"]["rule_ids"][0],
        "fd/group-by-dependents-removed"
    );
    assert!(!dir.join("record.json").exists());

    let run = kumosql(&[
        "prove",
        left,
        right,
        "--offline",
        "--contracts",
        &fd,
        "--schema",
        &schema,
        "--record",
        &record,
    ]);
    compact(&run);
    let recorded = checked(&run, "prove");
    assert_eq!(recorded, plain);
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(file["inputs"]["left_sql"], left);
    // the record file validates against the record schema inside the prove schema
    let mut record_schema = schema_of("prove")["$defs"]["proofRecord"].clone();
    record_schema["$schema"] = "https://json-schema.org/draft/2020-12/schema".into();
    let validator = jsonschema::validator_for(&record_schema).expect("the record schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(&file)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");

    let replay = kumosql(&["replay", &record, "--offline"]);
    compact(&replay);
    let replay = checked(&replay, "replay");
    assert_eq!(replay["verdict"], "still_holds", "{replay}");

    // a declaration that changed invalidates the record; the exit status is still 0
    let emptied = dir.join("contracts.json");
    std::fs::write(
        &emptied,
        r#"{"schema":"kumosql/contracts/v1","contracts":[]}"#,
    )
    .unwrap();
    let replay = kumosql(&["replay", &record, "--contracts", &emptied.to_string_lossy()]);
    compact(&replay);
    let replay = checked(&replay, "replay");
    assert_eq!(replay["verdict"], "invalidated", "{replay}");
    assert_eq!(replay["reason_code"], "facts_not_declared");
    assert_eq!(replay["missing_facts"].as_array().unwrap().len(), 1);

    // bad inputs are input errors that do not echo the record
    let junk = dir.join("junk.json");
    std::fs::write(&junk, r#"{"private_marker_77": 1}"#).unwrap();
    let run = kumosql(&["replay", &junk.to_string_lossy()]);
    input_error(&run, "bad_input");
    assert!(!run.stdout.contains("private_marker_77") && !run.stderr.contains("private_marker_77"));
    input_error(
        &kumosql(&["replay", &dir.join("missing.json").to_string_lossy()]),
        "not_found",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assertions_report_reasons_documented_keys_and_the_round_trip() {
    let project = fixture("assertions/project");
    let docs = fixture("assertions/docs");
    let run = kumosql(&[
        "assertions",
        &project,
        "--documented-keys",
        &docs,
        "--offline",
    ]);
    compact(&run);
    assert_eq!(
        run.stdout,
        kumosql(&["assertions", &project, "--documented-keys", &docs]).stdout
    );
    let doc = checked(&run, "assertions");
    let summary = &doc["summary"];
    assert_eq!(summary["mined"], 7, "{doc}");
    assert_eq!(summary["unmined"], 2);
    assert_eq!(summary["reasons"]["computed_row_condition"], 1);
    assert_eq!(summary["reasons"]["unsupported_shape"], 1);
    assert_eq!(summary["documented_keys"]["declared"], 1);
    assert_eq!(summary["documented_keys"]["missing_unique"], 1);
    assert_eq!(summary["documented_keys"]["missing_non_null"], 1);
    assert_eq!(summary["documented_keys"]["model_not_found"], 1);
    let counts = &doc["round_trip"]["counts"];
    assert_eq!(
        (counts["matched"].as_u64(), counts["missing"].as_u64()),
        (Some(5), Some(2))
    );
    // every entry is mined or says why
    for entry in doc["assertions"].as_array().unwrap() {
        assert!(
            entry["status"] == "mined" || !entry["reasons"].as_array().unwrap().is_empty(),
            "{entry}"
        );
    }
    let pretty = kumosql(&["assertions", &project, "--pretty"]);
    ok(&pretty);
    checked(&pretty, "assertions");
}

#[test]
fn assertions_read_documented_keys_and_the_project_from_kumosql_yaml() {
    let config = fixture("assertions/kumosql.yaml");
    let run = kumosql(&["--config", &config, "assertions"]);
    ok(&run);
    let doc = checked(&run, "assertions");
    assert_eq!(doc["config"]["path"], "kumosql.yaml");
    assert_eq!(doc["summary"]["documented_keys"]["declared"], 1);
    // a flag replaces the file's list
    let other = fixture("assertions/project");
    let run = kumosql(&[
        "--config",
        &config,
        "assertions",
        "--documented-keys",
        &other,
    ]);
    ok(&run);
    let doc = checked(&run, "assertions");
    assert_eq!(doc["documented_keys"], serde_json::json!([]));
    // the project folder holds one YAML file, which documents no keys
    assert_eq!(doc["docs"]["files_with_keys"], 0);
}

#[test]
fn assertions_name_a_missing_documents_path_without_echoing_it() {
    let project = fixture("assertions/project");
    let run = kumosql(&["assertions", &project, "--documented-keys", "no_such_docs"]);
    let doc = input_error(&run, "not_found");
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no_such_docs"));
}

#[test]
fn assertions_hint_when_the_documents_hold_no_keys_blocks() {
    let project = fixture("assertions/project");
    let none = fixture("assertions/docs_no_keys");
    let run = kumosql(&["assertions", &project, "--documented-keys", &none]);
    ok(&run);
    let doc = checked(&run, "assertions");
    assert_eq!(doc["docs"]["files"], 3);
    assert_eq!(doc["hints"][0]["code"], "no_documented_keys");
    assert_eq!(doc["hints"][0]["files_scanned"], 3);
    assert!(doc["hints"][0]["example"]
        .as_str()
        .unwrap()
        .starts_with("---\nkeys:"));
    let again = kumosql(&["assertions", &project, "--documented-keys", &none]);
    assert_eq!(again.stdout, run.stdout);
    // one document with a block is enough to drop the hint
    let docs = fixture("assertions/docs");
    let run = kumosql(&[
        "assertions",
        &project,
        "--documented-keys",
        &none,
        "--documented-keys",
        &docs,
    ]);
    ok(&run);
    let doc = checked(&run, "assertions");
    assert!(doc.get("hints").is_none(), "{doc}");
}

#[test]
fn join_shortcuts_read_inside_arrays() {
    let dir = scratch("shortcut_array");
    let contracts = dir.join("contracts.json");
    std::fs::write(
        &contracts,
        r#"{"schema": "kumosql/contracts/v1", "contracts": [
  {"fact": {"kind": "column_agreement",
    "source": {"relation": "orders", "keys": ["customer_id"], "columns": ["sales_region"]},
    "reference": {"relation": "customers", "keys": ["customer_id"], "columns": ["region"]}}},
  {"fact": {"kind": "unique", "relation": "customers", "columns": ["customer_id"]}},
  {"fact": {"kind": "inclusion",
    "child": {"relation": "orders", "columns": ["customer_id"]},
    "parent": {"relation": "customers", "columns": ["customer_id"]}}},
  {"fact": {"kind": "not_null", "relation": "orders", "column": "customer_id"}}]}"#,
    )
    .unwrap();
    // the array used to overflow the stack
    let run = kumosql(&[
        "prove",
        "SELECT [c.region] AS r FROM orders o LEFT JOIN customers c ON o.customer_id = c.customer_id",
        "SELECT [o.sales_region] AS r FROM orders o",
        "--offline",
        "--contracts",
        contracts.to_str().unwrap(),
    ]);
    let proof = checked(&run, "prove");
    assert_eq!(proof["status"], "proven", "{proof}");
    std::fs::remove_dir_all(dir).unwrap();
}
