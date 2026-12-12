//! Load a manifest, admit it under a policy, prove a query pair with only what was admitted, and
//! show what was left out.
//!
//! ```text
//! cargo run -p kumosql-contracts --example standalone
//! ```

use kumosql_contracts::{ContractSet, ProverBridge};
use kumosql_facts::{AdmissionContext, SelectionPolicy};
use kumosql_prover::{prove_equivalent, ProveOptions};

const MANIFEST: &str = include_str!("kumosql.facts.json");

const JOINED: &str =
    "SELECT o.order_id FROM sales.orders o JOIN sales.customers c ON o.customer_id = c.customer_id";
const PLAIN: &str = "SELECT order_id FROM sales.orders";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. the contracts, in the shared fact representation with their evidence
    let contracts = ContractSet::from_json_named("kumosql.facts.json", MANIFEST)?;

    // 2. admission: the contractual policy believes live declarations and assertions as
    //    assumptions; a hypothesis is never believed outside the exploratory policy
    //    (nothing is authorized here: a manifest's own "enforced" or "passed" would stay a claim)
    let bridge = ProverBridge::from_contracts(
        &contracts,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );

    // 3. only admitted facts, and only those a schema states exactly, reach the prover
    let (mut schema, applied) = bridge.to_schema();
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
    let notes = bridge.notes(&applied);

    let options = ProveOptions {
        schema: Some(schema),
        counterexamples: false,
        ..ProveOptions::default()
    };
    let proof = prove_equivalent(JOINED, PLAIN, &options);
    println!("join removable: {:?}", proof.status);
    for a in &proof.assumptions {
        println!("  proof assumes: {a}");
    }
    for a in &notes.assumptions {
        println!("  contract assumption: {a}");
    }
    for e in &notes.exclusions {
        println!("  left out: {e}");
    }
    Ok(())
}
