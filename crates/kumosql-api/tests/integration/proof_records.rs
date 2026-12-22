//! Proof records: what a proof result carries, `--record`, and `replay`.

use std::path::{Path, PathBuf};

use kumosql_api::{run, Request};
use serde_json::{json, Value};

const LEFT: &str = "SELECT a, b FROM t GROUP BY a, b";
const RIGHT: &str = "SELECT a, MAX(b) AS b FROM t GROUP BY a";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../kumosql-cli/tests/fixtures/proofs")
        .join(name)
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("kumosql_records_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn document(request: &Request) -> Value {
    let output = run(request, false);
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn prove(contracts: Option<PathBuf>, schema: Option<PathBuf>, record: Option<PathBuf>) -> Value {
    document(&Request::ProveWithContracts {
        left: LEFT.into(),
        right: RIGHT.into(),
        same_tie_breaking: false,
        contracts,
        schema,
        record,
        admission: Default::default(),
        as_of: None,
        assume_assertions: false,
        search: Default::default(),
        terms: Default::default(),
    })
}

fn replay(record: &Path, contracts: Option<PathBuf>, schema: Option<PathBuf>) -> Value {
    document(&Request::Replay {
        record: record.to_path_buf(),
        contracts,
        schema,
    })
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

#[test]
fn a_proof_result_carries_what_produced_it() {
    let report = prove(Some(fixture("fd.json")), Some(fixture("schema.json")), None);
    assert_eq!(report["status"], "proven", "{report}");
    let record = &report["record"];
    assert_eq!(record["schema"], "kumosql/proof-record/v1");
    assert_eq!(record["kumosql_version"], env!("CARGO_PKG_VERSION"));
    assert!(record.get("kumosql_commit").is_some());
    assert_eq!(record["status"], "proven");
    assert_eq!(
        record["rule_ids"],
        json!(["fd/group-by-dependents-removed"])
    );
    // the facts it used, with their sources: a declaration and the schema
    let facts: Vec<(String, String)> = record["facts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["id"].as_str().unwrap().into(),
                f["source"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(facts.len(), 2, "{facts:?}");
    assert!(facts
        .iter()
        .any(|(id, s)| id.starts_with("fact1:") && s == "declaration"));
    assert!(facts.contains(&("schema:t".into(), "schema".into())));
    assert!(record["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("(a) -> (b) in t")));
    let left = record["left_fingerprint"].as_str().unwrap();
    assert_eq!(left.len(), 64);
    assert_eq!(record["left_fingerprint"], record["right_fingerprint"]);
    // the report's record never holds the queries
    assert!(record.get("inputs").is_none());
    assert!(!report.to_string().contains("MAX(b)"));
}

#[test]
fn canonicalizer_steps_are_named_by_stable_ids() {
    let report = document(&Request::Prove {
        left: "SELECT id FROM orders WHERE TRUE AND NOT (NOT (id > 1))".into(),
        right: "SELECT id FROM orders WHERE id > 1".into(),
        same_tie_breaking: false,
    });
    assert_eq!(report["status"], "proven", "{report}");
    let ids: Vec<&str> = report["record"]["rule_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&"canonical/double-negation-removed"),
        "{ids:?}"
    );
    assert!(ids.iter().all(|id| id.starts_with("canonical/")));
}

#[test]
fn a_not_proven_result_carries_a_record_too() {
    let report = prove(None, Some(fixture("schema.json")), None);
    assert_eq!(report["status"], "not_equivalent");
    assert_eq!(report["record"]["status"], "not_equivalent");
    assert_eq!(
        report["record"]["facts"],
        json!([{"id": "schema:t", "source": "schema"}])
    );
}

#[test]
fn nothing_is_written_unless_a_record_path_is_given() {
    let scratch = Scratch::new("optin");
    let before = std::fs::read_dir(&scratch.0).unwrap().count();
    let _ = prove(Some(fixture("fd.json")), Some(fixture("schema.json")), None);
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), before);
}

#[test]
fn a_written_record_can_be_replayed_offline() {
    let scratch = Scratch::new("replay");
    let path = scratch.path("record.json");
    let report = prove(
        Some(fixture("fd.json")),
        Some(fixture("schema.json")),
        Some(path.clone()),
    );
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    // the file holds the report's record and, in addition, what it takes to prove the pair again
    let mut without = written.clone();
    let inputs = without.as_object_mut().unwrap().remove("inputs").unwrap();
    assert_eq!(without, report["record"]);
    assert_eq!(inputs["left_sql"], LEFT);
    assert_eq!(inputs["right_sql"], RIGHT);
    assert_eq!(inputs["contracts"]["schema"], "kumosql/contracts/v1");

    let verdict = replay(&path, None, None);
    assert_eq!(verdict["schema"], "kumosql/replay/v1");
    assert_eq!(verdict["verdict"], "still_holds", "{verdict}");
    assert_eq!(verdict["reason_code"], "reproduced");
    assert_eq!(verdict["recorded_status"], "proven");
    assert_eq!(verdict["current_status"], "proven");
    assert_eq!(verdict["missing_facts"], json!([]));
    assert_eq!(verdict["rules_changed"], false);
    assert_eq!(verdict["version_changed"], false);
    assert!(!verdict.to_string().contains("MAX(b)"));

    // the same declarations in a file of their own still hold it
    assert_eq!(
        replay(
            &path,
            Some(fixture("fd.json")),
            Some(fixture("schema.json"))
        )["verdict"],
        "still_holds"
    );
}

#[test]
fn replay_detects_a_changed_declaration() {
    let scratch = Scratch::new("declaration");
    let path = scratch.path("record.json");
    prove(
        Some(fixture("fd.json")),
        Some(fixture("schema.json")),
        Some(path.clone()),
    );

    // the dependency is no longer declared
    let removed = scratch.path("contracts.json");
    write_json(
        &removed,
        &json!({"schema": "kumosql/contracts/v1", "contracts": []}),
    );
    let verdict = replay(&path, Some(removed), None);
    assert_eq!(verdict["verdict"], "invalidated", "{verdict}");
    assert_eq!(verdict["reason_code"], "facts_not_declared");
    assert_eq!(verdict["current_status"], "not_equivalent");
    assert_eq!(verdict["missing_facts"].as_array().unwrap().len(), 1);
    assert!(verdict["missing_facts"][0]
        .as_str()
        .unwrap()
        .starts_with("fact1:"));

    // the declaration changed: it now says something else about the table
    let changed = scratch.path("changed.json");
    write_json(
        &changed,
        &json!({"schema": "kumosql/contracts/v1", "contracts": [{
            "id": "b_determines_a",
            "fact": {"kind": "functional_dependency", "relation": "t", "determinant": ["b"], "dependent": ["a"]}
        }]}),
    );
    let verdict = replay(&path, Some(changed), None);
    assert_eq!(verdict["verdict"], "invalidated", "{verdict}");
    assert_eq!(verdict["reason_code"], "facts_not_declared");

    // a disabled declaration is not a declaration
    let disabled = replay(&path, Some(fixture("disabled.json")), None);
    assert_eq!(disabled["verdict"], "invalidated", "{disabled}");

    // the table left the schema
    let other = scratch.path("schema.json");
    write_json(
        &other,
        &json!({"tables": {"other": [{"name": "a", "type": "INT64"}]}}),
    );
    let verdict = replay(&path, None, Some(other));
    assert_eq!(verdict["verdict"], "invalidated", "{verdict}");
    assert!(verdict["missing_facts"].to_string().contains("schema:t"));
}

#[test]
fn replay_detects_a_record_that_no_longer_matches() {
    let scratch = Scratch::new("tamper");
    let path = scratch.path("record.json");
    prove(
        Some(fixture("fd.json")),
        Some(fixture("schema.json")),
        Some(path.clone()),
    );
    let original: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

    let mut other_status = original.clone();
    other_status["status"] = json!("unknown");
    let changed = scratch.path("status.json");
    write_json(&changed, &other_status);
    let verdict = replay(&changed, None, None);
    assert_eq!(verdict["verdict"], "invalidated");
    assert_eq!(verdict["reason_code"], "status_changed");

    let mut other_print = original.clone();
    other_print["left_fingerprint"] = json!("0".repeat(64));
    let changed = scratch.path("print.json");
    write_json(&changed, &other_print);
    let verdict = replay(&changed, None, None);
    assert_eq!(verdict["verdict"], "invalidated");
    assert_eq!(verdict["reason_code"], "fingerprints_changed");

    // emptying or removing facts while inputs still supply them invalidates the replay
    let mut emptied_facts = original.clone();
    emptied_facts["facts"] = json!([]);
    let changed = scratch.path("emptied_facts.json");
    write_json(&changed, &emptied_facts);
    let verdict = replay(&changed, None, None);
    assert_eq!(verdict["verdict"], "invalidated", "{verdict}");
    assert_eq!(verdict["reason_code"], "facts_not_declared", "{verdict}");
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap_or("")
            .contains("not listed in the record"),
        "{verdict}"
    );

    let mut dropped_contract = original.clone();
    dropped_contract["facts"] = json!(dropped_contract["facts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["source"] == "schema")
        .cloned()
        .collect::<Vec<_>>());
    let changed = scratch.path("dropped_contract.json");
    write_json(&changed, &dropped_contract);
    let verdict = replay(&changed, None, None);
    assert_eq!(verdict["verdict"], "invalidated", "{verdict}");
    assert_eq!(verdict["reason_code"], "facts_not_declared", "{verdict}");

    // a record from another build is re-proved by this one and says so
    let mut older = original.clone();
    older["kumosql_version"] = json!("0.0.1");
    let changed = scratch.path("older.json");
    write_json(&changed, &older);
    let verdict = replay(&changed, None, None);
    assert_eq!(verdict["verdict"], "still_holds");
    assert_eq!(verdict["version_changed"], true);
    assert_eq!(verdict["recorded_version"], "0.0.1");
}

#[test]
fn replay_refuses_what_it_cannot_replay() {
    let scratch = Scratch::new("refuse");
    let report = prove(Some(fixture("fd.json")), None, None);
    // the report's record has no inputs
    let bare = scratch.path("bare.json");
    write_json(&bare, &report["record"]);
    let output = run(
        &Request::Replay {
            record: bare,
            contracts: None,
            schema: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 2);
    assert!(output.stdout.contains("no inputs to replay"));

    let other = scratch.path("other.json");
    write_json(&other, &json!({"schema": "kumosql/prove/v1"}));
    let output = run(
        &Request::Replay {
            record: other,
            contracts: None,
            schema: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 2);
    assert!(!output.stdout.contains("kumosql/prove/v1\"}"));

    let missing = run(
        &Request::Replay {
            record: scratch.path("nope.json"),
            contracts: None,
            schema: None,
        },
        false,
    );
    assert_eq!(missing.exit_code, 2);
}

#[test]
fn a_record_is_never_written_through_a_missing_folder_or_over_a_folder() {
    let scratch = Scratch::new("target");
    for target in [
        scratch.path("no_such_folder/record.json"),
        scratch.0.clone(),
    ] {
        let output = run(
            &Request::ProveWithContracts {
                left: LEFT.into(),
                right: RIGHT.into(),
                same_tie_breaking: false,
                contracts: Some(fixture("fd.json")),
                schema: None,
                record: Some(target),
                admission: Default::default(),
                as_of: None,
                assume_assertions: false,
                search: Default::default(),
                terms: Default::default(),
            },
            false,
        );
        assert_eq!(output.exit_code, 2, "{}", output.stdout);
    }
    assert!(!scratch.path("no_such_folder").exists());
}

#[test]
fn records_are_deterministic() {
    let scratch = Scratch::new("determinism");
    let (a, b) = (scratch.path("a.json"), scratch.path("b.json"));
    prove(
        Some(fixture("fd.json")),
        Some(fixture("schema.json")),
        Some(a.clone()),
    );
    prove(
        Some(fixture("fd.json")),
        Some(fixture("schema.json")),
        Some(b.clone()),
    );
    assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
}
