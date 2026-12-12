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
    let b = ProverBridge::build(
        set.graph(),
        set.evidence(),
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    // key, NOT NULL and the unfiltered inclusion convert; the filtered inclusion and the
    // dependency are carried; the hypothesis is excluded
    assert_eq!(b.converted().len(), 3);
    assert_eq!(b.carried().len(), 2);
    assert!(b.carried().iter().any(|c| c.reason == CarryReason::Scoped));
    assert!(b
        .carried()
        .iter()
        .any(|c| c.reason == CarryReason::FunctionalDependency));
    assert_eq!(b.excluded().len(), 1);
    assert!(b.excluded()[0].summary().contains("hypothesis"));
    let (schema, _) = b.to_schema();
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
