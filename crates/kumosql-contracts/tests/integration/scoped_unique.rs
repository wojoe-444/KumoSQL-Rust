//! #401: a manifest's key unique among active customers, admitted and handed to the prover as a
//! scoped key (never a table key), removes a `LEFT JOIN` filtered to active customers, and the
//! proof's premise is traced back to the contract.

use kumosql_contracts::{CarryReason, Contract, ContractSet, ProverBridge, ProverFact};
use kumosql_facts::{col, lit, AdmissionContext, Fact, Matching, Predicate, SelectionPolicy};
use kumosql_prover::{
    prove_equivalent, AdmissionCode, AdmissionPolicy, EquivalenceStatus, ProveOptions,
    ProverSchema, TableSchema,
};

const CUSTOMERS: &str = "shop.customers";
const BASE: &str = "SELECT o.order_id, o.amount FROM shop.orders o";
const ACTIVE: &str = "SELECT o.order_id, o.amount FROM shop.orders o \
                      LEFT JOIN shop.customers c ON o.customer_id = c.customer_id AND c.status = 'active'";
const UNFILTERED: &str = "SELECT o.order_id, o.amount FROM shop.orders o \
                          LEFT JOIN shop.customers c ON o.customer_id = c.customer_id";
const PREMISE: &str = "(customer_id) is unique in shop.customers among the rows where `status` = 'active' (declared scoped key)";

fn active_key(matching: Matching) -> Fact {
    Fact::unique(CUSTOMERS)
        .columns(["customer_id"])
        .filter(Predicate::eq(col("status"), lit("active")))
        .matching(matching)
        .build()
        .unwrap()
}

/// The manifest as a caller would load it: written to JSON and read back.
fn manifest(contract: Contract) -> ContractSet {
    let mut set = ContractSet::named("shop contracts");
    set.add(contract).unwrap();
    ContractSet::from_json_named("kumosql.facts.json", &set.to_json().unwrap()).unwrap()
}

fn bridge(set: &ContractSet, policy: SelectionPolicy) -> ProverBridge {
    ProverBridge::from_contracts(set, policy, &AdmissionContext::new())
}

/// Types and columns are inputs a contract does not carry.
fn typed(mut schema: ProverSchema) -> ProveOptions {
    schema.add_table(
        "shop.orders",
        TableSchema::new(["order_id", "customer_id", "amount"]).with_types([
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
        ]),
    );
    schema.add_table(
        CUSTOMERS,
        TableSchema::new(["customer_id", "status"])
            .with_types([("customer_id", "INT64"), ("status", "STRING")]),
    );
    ProveOptions {
        counterexamples: false,
        ..Default::default()
    }
    .with_schema(schema)
}

fn authorized() -> AdmissionPolicy {
    AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: false,
        authorized_column_types: false,
    }
}

#[test]
fn active_key_removes_the_filtered_join_with_attribution() {
    let fact = active_key(Matching::NullSafe);
    let set = manifest(Contract::declared(fact.clone()).label("active_customers_key"));
    let bridge = bridge(&set, SelectionPolicy::contractual());
    assert!(bridge.carried().is_empty(), "{:?}", bridge.carried());
    assert_eq!(bridge.converted().len(), 1);
    assert_eq!(
        bridge.converted()[0].target,
        ProverFact::ScopedUniqueKey {
            table: CUSTOMERS.into(),
            columns: vec!["customer_id".into()],
            scope: vec!["`status` = 'active'".into()],
            null_safe: true,
        }
    );

    let (schema, applied) = bridge.to_schema();
    let customers = schema.table(CUSTOMERS).unwrap();
    assert!(customers.unique_keys.is_empty(), "never a table key");
    assert_eq!(customers.scoped_unique_keys.len(), 1);

    let opts = typed(schema);
    let proof = prove_equivalent(ACTIVE, BASE, &opts);
    assert_eq!(proof.status, EquivalenceStatus::Proven, "{proof:#?}");
    assert!(
        proof.assumptions.iter().any(|a| a == PREMISE),
        "{:?}",
        proof.assumptions
    );

    // attribution: the premise names exactly the contract fact that wrote it
    let sources = applied.sources_of(PREMISE);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].fact, fact.id());
    assert!(applied
        .sources_of("(customer_id) is unique in shop.customers (declared key)")
        .is_empty());
    // and the bridge says it is a declaration, not an established fact
    let notes = bridge.notes(&applied);
    assert!(
        notes
            .assumptions
            .iter()
            .any(|n| n.contains("is assumed, not established")),
        "{notes:?}"
    );

    // a declared fact: automatic use needs the caller's authorization
    let strict = proof.admission(ACTIVE, BASE, &opts, &AdmissionPolicy::default());
    assert!(!strict.permitted);
    assert!(strict
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::ExternalPremise && r.detail == PREMISE));
    let allowed = proof.admission(ACTIVE, BASE, &opts, &authorized());
    assert!(allowed.permitted, "{allowed:?}");

    // the same manifest never removes a join that may match inactive customers
    assert!(!prove_equivalent(UNFILTERED, BASE, &opts).proven());
    let mismatched = format!("{UNFILTERED} AND c.status = 'trial'");
    assert!(!prove_equivalent(&mismatched, BASE, &opts).proven());
}

#[test]
fn sql_matching_is_kept_and_named() {
    let set = manifest(Contract::declared(active_key(Matching::Sql)).label("k"));
    let bridge = bridge(&set, SelectionPolicy::contractual());
    assert!(matches!(
        bridge.converted()[0].target,
        ProverFact::ScopedUniqueKey {
            null_safe: false,
            ..
        }
    ));
    let (schema, applied) = bridge.to_schema();
    let proof = prove_equivalent(ACTIVE, BASE, &typed(schema));
    assert!(proof.proven(), "{proof:#?}");
    let premise = PREMISE.replace(
        "(declared scoped key)",
        "(declared scoped key, rows with a NULL key column exempt)",
    );
    assert!(
        proof.assumptions.contains(&premise),
        "{:?}",
        proof.assumptions
    );
    assert_eq!(applied.sources_of(&premise).len(), 1);
}

#[test]
fn disabled_exploratory_and_unwritable_keys_are_not_used() {
    // disabled: admission ignores the contract
    let mut set = manifest(Contract::declared(active_key(Matching::NullSafe)).label("k"));
    assert!(set.disable("k"));
    let disabled = bridge(&set, SelectionPolicy::contractual());
    assert!(disabled.converted().is_empty());
    assert_eq!(disabled.excluded().len(), 1);
    let (schema, _) = disabled.to_schema();
    assert!(!prove_equivalent(ACTIVE, BASE, &typed(schema)).proven());

    // exploratory: admitted for inspection, written nowhere
    let set = manifest(Contract::declared(active_key(Matching::NullSafe)).label("k"));
    let exploratory = bridge(&set, SelectionPolicy::exploratory());
    let (schema, applied) = exploratory.to_schema();
    assert!(applied.applied.is_empty());
    assert!(schema
        .table(CUSTOMERS)
        .is_none_or(|t| t.scoped_unique_keys.is_empty()));
    assert!(!prove_equivalent(ACTIVE, BASE, &typed(schema)).proven());

    // a scope with no exact SQL text stays carried, as before
    let control = Fact::unique(CUSTOMERS)
        .columns(["customer_id"])
        .filter(Predicate::eq(col("status"), lit("act\u{7}ive")))
        .build()
        .unwrap();
    let set = manifest(Contract::declared(control).label("k"));
    let carried = bridge(&set, SelectionPolicy::contractual());
    assert!(carried.converted().is_empty());
    assert_eq!(carried.carried().len(), 1);
    assert_eq!(carried.carried()[0].reason, CarryReason::Scoped);
}

#[test]
fn ambiguous_table_names_are_not_written() {
    // two schema tables end in `customers`: the contract's abbreviated name fits both
    let fact = Fact::unique("customers")
        .columns(["customer_id"])
        .filter(Predicate::eq(col("status"), lit("active")))
        .build()
        .unwrap();
    let set = manifest(Contract::declared(fact).label("k"));
    let bridge = bridge(&set, SelectionPolicy::contractual());
    let mut schema = ProverSchema::new();
    schema.add_table("crm.customers", TableSchema::new(["customer_id", "status"]));
    schema.add_table(
        "billing.customers",
        TableSchema::new(["customer_id", "status"]),
    );
    let report = bridge.apply(&mut schema);
    assert!(report.applied.is_empty());
    assert_eq!(report.unresolved.len(), 1);
    assert!(schema
        .tables
        .values()
        .all(|t| t.scoped_unique_keys.is_empty() && t.unique_keys.is_empty()));
}
