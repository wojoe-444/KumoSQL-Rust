use super::{checked, compact, fixture, input_error, kumosql, ok};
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
    // a respelled volatile query is still a successful report, with a typed reason
    let respelled = volatile.replacen("SELECT", "SELECT ", 1);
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
