//! Column agreement in the contract manifest.

use kumosql_contracts::ContractSet;
use kumosql_facts::{AgreementMode, Fact};

#[test]
fn manifest_reads_and_writes_column_agreement() {
    let text = r#"{
      "schema": "kumosql/contracts/v1",
      "contracts": [
        { "id": "orders_location",
          "fact": { "kind": "column_agreement",
                    "child":  { "relation": "ext_orders",   "columns": ["location_id"] },
                    "parent": { "relation": "dim_location", "columns": ["location_id"] },
                    "child_payload": ["subregion", "region"],
                    "mode": "matched_only" } }
      ]
    }"#;
    let set = ContractSet::from_json(text).unwrap();
    let expected = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region", "subregion"])
        .mode(AgreementMode::MatchedOnly)
        .build()
        .unwrap();
    assert_eq!(set.contracts()[0].fact, expected);
    let written = set.to_json().unwrap();
    assert!(written.contains("\"column_agreement\""), "{written}");
    assert!(!written.contains("parent_payload"), "{written}");
    assert_eq!(
        ContractSet::from_json(&written).unwrap().contracts()[0].fact,
        expected
    );
}

#[test]
fn manifest_rejects_mismatched_payload_and_unknown_mode() {
    let base = |extra: &str| {
        format!(
            r#"{{"contracts":[{{"fact":{{"kind":"column_agreement",
              "child":{{"relation":"a","columns":["k"]}},
              "parent":{{"relation":"b","columns":["k"]}},
              "child_payload":["x"]{extra}}}}}]}}"#
        )
    };
    assert!(ContractSet::from_json(&base("")).is_ok());
    assert!(ContractSet::from_json(&base(r#","parent_payload":["x","y"]"#)).is_err());
    let err = ContractSet::from_json(&base(r#","mode":"outer""#)).unwrap_err();
    assert!(err.to_string().contains("mode"), "{err}");
}
