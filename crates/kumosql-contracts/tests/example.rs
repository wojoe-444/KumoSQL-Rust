//! The shipped example manifest loads, and the example's claims hold.

use kumosql_contracts::{CarryReason, ContractSet, ProverBridge};
use kumosql_facts::{AdmissionContext, SelectionPolicy};
use kumosql_prover::{prove_equivalent, EquivalenceStatus, ProveOptions};

const MANIFEST: &str = include_str!("../examples/kumosql.facts.json");

#[test]
fn the_example_manifest_loads_and_proves_what_the_docs_say() {
    let set = ContractSet::from_json_named("kumosql.facts.json", MANIFEST).unwrap();
    assert_eq!(set.contracts().len(), 6);
    // writing it back is the same set
    assert_eq!(
        ContractSet::from_json_named("kumosql.facts.json", &set.to_json().unwrap()).unwrap(),
        set
    );
    let b = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    // key, NOT NULL, the unfiltered inclusion and the dependency convert; the filtered inclusion
    // is carried; the hypothesis is excluded
    assert_eq!(b.converted().len(), 4);
    assert_eq!(b.carried().len(), 1);
    assert!(b.carried().iter().any(|c| c.reason == CarryReason::Scoped));
    assert_eq!(b.excluded().len(), 1);
    assert!(b.excluded()[0].summary().contains("hypothesis"));
    let (mut schema, _) = b.to_schema();
    // The caller supplies comparison types separately from the manifest.
    schema.add_table(
        "sales.orders",
        kumosql_prover::TableSchema::new(["order_id", "customer_id", "order_date"])
            .with_types([("customer_id", "INT64")]),
    );
    schema.add_table(
        "sales.customers",
        kumosql_prover::TableSchema::new(["customer_id", "is_active", "region"])
            .with_types([("customer_id", "INT64")]),
    );
    let options = ProveOptions {
        schema: Some(schema),
        counterexamples: false,
        ..ProveOptions::default()
    };
    let proof = prove_equivalent(
        "SELECT o.order_id FROM sales.orders o JOIN sales.customers c ON o.customer_id = c.customer_id",
        "SELECT order_id FROM sales.orders",
        &options,
    );
    assert_eq!(proof.status, EquivalenceStatus::Proven, "{}", proof.reason);
}

#[test]
fn the_example_manifest_reads_back_the_same_from_yaml() {
    let set = ContractSet::from_json_named("kumosql.facts.json", MANIFEST).unwrap();
    let yaml = set.to_yaml().unwrap();
    let back = ContractSet::from_yaml_named("kumosql.facts.json", &yaml).unwrap();
    assert_eq!(back, set, "{yaml}");
}
