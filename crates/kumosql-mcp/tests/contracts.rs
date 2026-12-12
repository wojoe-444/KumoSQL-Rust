//! Standalone contracts through both prover entry points: `compare_queries` and the pipeline
//! prover must give the prover the same premises, and a fact the policy does not admit, a
//! nonunique parent and a filtered inclusion of another scope must not buy a proof in either.

mod common;

use std::sync::Arc;

use indexmap::IndexMap;
use kumosql_contracts::{Contract, ContractSet, ProverBridge};
use kumosql_facts::{col, lit, AdmissionContext, Fact, Predicate, SelectionPolicy, Timestamp};
use kumosql_mcp::{Inputs, Project, Settings};
use kumosql_pipeline::{Pipeline, SourceSchema};
use kumosql_prover::ProverSchema;
use kumosql_refactor::pipeline_equivalence::{
    prove_models, prover_schema_with_contracts, ProveModelsOptions,
};
use serde_json::json;

const LEFT: &str =
    "SELECT o.id, c.name FROM p.d.orders o LEFT JOIN p.d.customers c ON o.customer_id = c.id";
const INNER: &str =
    "SELECT o.id, c.name FROM p.d.orders o JOIN p.d.customers c ON o.customer_id = c.id";
const DROPPED: &str = "SELECT o.id FROM p.d.orders o JOIN p.d.customers c ON o.customer_id = c.id";
const PLAIN: &str = "SELECT id FROM p.d.orders";

fn source_schema() -> SourceSchema {
    let mut s = SourceSchema::new();
    for (table, columns) in [
        ("p.d.orders", ["id", "customer_id", "amount"].as_slice()),
        ("p.d.customers", ["id", "name", "active"].as_slice()),
    ] {
        let mut m = IndexMap::new();
        for c in columns {
            m.insert((*c).to_string(), "INT64".to_string());
        }
        s.insert(table.to_string(), m);
    }
    s
}

fn pipeline(left: &str, right: &str) -> Pipeline {
    Pipeline::from_queries([("p.d.a", left), ("p.d.b", right)], Some(source_schema()))
}

fn bridge(facts: impl IntoIterator<Item = Fact>, policy: SelectionPolicy) -> Arc<ProverBridge> {
    let mut set = ContractSet::named("contracts.json");
    for f in facts {
        set.add(Contract::declared(f)).unwrap();
    }
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    Arc::new(ProverBridge::build(
        set.graph(),
        set.evidence(),
        policy,
        &ctx,
    ))
}

fn inclusion() -> Fact {
    Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap()
}

fn not_null() -> Fact {
    Fact::not_null("orders", "customer_id").build().unwrap()
}

fn customers_key() -> Fact {
    Fact::unique("customers").columns(["id"]).build().unwrap()
}

/// `proven`, plus the notes the pipeline prover gave, for one pair.
fn through_pipeline(
    left: &str,
    right: &str,
    b: &Arc<ProverBridge>,
) -> (bool, Vec<String>, Vec<String>) {
    let options = ProveModelsOptions {
        contracts: Some(b.clone()),
        ..ProveModelsOptions::default()
    };
    let r = prove_models(&pipeline(left, right), "p.d.a", "p.d.b", &options).unwrap();
    (r.proven(), r.assumptions, r.excluded_contracts)
}

fn project(left: &str, right: &str, b: &Arc<ProverBridge>) -> Project {
    let inputs = Inputs {
        contracts: Some(b.clone()),
        ..Inputs::default()
    };
    Project::new(pipeline(left, right), Arc::new(Settings::default())).with_inputs(Arc::new(inputs))
}

fn through_compare(left: &str, right: &str, b: &Arc<ProverBridge>) -> serde_json::Value {
    let p = project(left, right, b);
    common::ask(&p, "compare_queries", json!({"left": left, "right": right}))
}

fn verdict(body: &serde_json::Value) -> String {
    body["verdict"].as_str().unwrap_or_default().to_string()
}

/// What each entry point hands the prover on top of the project's own tables.
type Premises = Vec<(String, Vec<String>, Vec<Vec<String>>, Vec<String>)>;

fn premises(schema: &ProverSchema) -> Premises {
    let mut out: Premises = schema
        .tables
        .iter()
        .map(|(k, t)| {
            (
                k.clone(),
                t.not_null.clone(),
                t.unique_keys.clone(),
                t.foreign_keys
                    .iter()
                    .map(|f| format!("{:?}->{}{:?}", f.columns, f.parent, f.parent_columns))
                    .collect(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn both_entry_points_prove_the_same_pair_from_the_same_premises() {
    let b = bridge([inclusion(), not_null()], SelectionPolicy::contractual());
    let (proven, assumptions, excluded) = through_pipeline(LEFT, INNER, &b);
    assert!(proven, "pipeline prover");
    assert!(excluded.is_empty(), "{excluded:?}");
    // the proof rests on facts the policy left conditional, and says so
    assert!(
        assumptions
            .iter()
            .any(|a| a.contains("is assumed, not established")),
        "{assumptions:?}"
    );
    let body = through_compare(LEFT, INNER, &b);
    assert_eq!(verdict(&body), "equivalent", "{body}");
    let rests = body["rests_on"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"));
    let text = body["rests_on"].to_string();
    assert!(
        text.contains("references"),
        "the foreign key is a needed fact: {text}"
    );
    assert!(text.contains("standalone contract"), "{text}");
    assert!(rests.iter().all(|r| r["status"] == "not checked"), "{text}");

    // identical premises: the contract facts written into either schema are the same
    let project = project(LEFT, INNER, &b);
    let mcp_schema = kumosql_mcp::tools::compare::prover_schema(&project);
    let (refactor_schema, _) = prover_schema_with_contracts(&pipeline(LEFT, INNER), &b);
    assert_eq!(premises(&mcp_schema), premises(&refactor_schema));
    let orders = refactor_schema.table("p.d.orders").unwrap();
    assert_eq!(orders.foreign_keys.len(), 1);
    assert_eq!(orders.not_null, vec!["customer_id"]);
}

#[test]
fn without_the_contract_neither_entry_point_proves_it() {
    let none = bridge([], SelectionPolicy::contractual());
    assert!(!through_pipeline(LEFT, INNER, &none).0);
    assert_ne!(verdict(&through_compare(LEFT, INNER, &none)), "equivalent");
    // a foreign key without NOT NULL does not change a LEFT JOIN
    let fk_only = bridge([inclusion()], SelectionPolicy::contractual());
    assert!(!through_pipeline(LEFT, INNER, &fk_only).0);
    assert_ne!(
        verdict(&through_compare(LEFT, INNER, &fk_only)),
        "equivalent"
    );
}

#[test]
fn a_fact_the_policy_does_not_admit_is_reported_and_buys_no_proof() {
    // declared only: the strict policy admits neither fact
    let strict = bridge([inclusion(), not_null()], SelectionPolicy::strict());
    let (proven, _, excluded) = through_pipeline(LEFT, INNER, &strict);
    assert!(!proven);
    assert_eq!(excluded.len(), 2, "{excluded:?}");
    assert!(
        excluded.iter().all(|e| e.contains("was not used")),
        "{excluded:?}"
    );
    let body = through_compare(LEFT, INNER, &strict);
    assert_ne!(verdict(&body), "equivalent", "{body}");
    let listed = body["contract_facts_not_used"].to_string();
    assert!(
        listed.contains("not_verified") || listed.contains("not verified"),
        "{listed}"
    );
    assert_eq!(body["contract_facts_not_used"].as_array().unwrap().len(), 2);
}

#[test]
fn a_nonunique_parent_buys_no_join_elimination_in_either_entry_point() {
    let b = bridge([inclusion(), not_null()], SelectionPolicy::contractual());
    assert!(
        through_pipeline(LEFT, INNER, &b).0,
        "LEFT -> INNER needs only a match"
    );
    assert!(!through_pipeline(DROPPED, PLAIN, &b).0);
    assert_ne!(verdict(&through_compare(DROPPED, PLAIN, &b)), "equivalent");
    // with the parent's own admitted key the join is removable in both
    let keyed = bridge(
        [inclusion(), not_null(), customers_key()],
        SelectionPolicy::contractual(),
    );
    assert!(through_pipeline(DROPPED, PLAIN, &keyed).0);
    let body = through_compare(DROPPED, PLAIN, &keyed);
    assert_eq!(verdict(&body), "equivalent", "{body}");
    let text = body["rests_on"].to_string();
    assert!(
        text.contains("references") && text.contains("is unique"),
        "{text}"
    );
}

#[test]
fn a_filtered_inclusion_keeps_its_scope_in_either_entry_point() {
    const LEFT_ACTIVE: &str = "SELECT o.id, c.name FROM p.d.orders o LEFT JOIN p.d.customers c ON o.customer_id = c.id AND c.active = 1";
    const INNER_ACTIVE: &str = "SELECT o.id, c.name FROM p.d.orders o JOIN p.d.customers c ON o.customer_id = c.id AND c.active = 1";
    let scoped = |column: &str| {
        Fact::inclusion("orders", ["customer_id"])
            .references("customers", ["id"])
            .parent_filter(Predicate::eq(col(column), lit(1)))
            .build()
            .unwrap()
    };
    let b = bridge(
        [scoped("active"), not_null(), customers_key()],
        SelectionPolicy::contractual(),
    );
    // it is not a foreign key, but the schema carries it with its scope: inclusion into the
    // active customers is also inclusion into all customers, and into exactly the ones the
    // join asks for
    for (left, right) in [(LEFT, INNER), (LEFT_ACTIVE, INNER_ACTIVE)] {
        let (proven, assumptions, excluded) = through_pipeline(left, right, &b);
        assert!(proven, "{left}");
        assert!(excluded.is_empty(), "{excluded:?}");
        assert!(
            assumptions
                .iter()
                .any(|a| a.contains("is assumed, not established")),
            "{assumptions:?}"
        );
        let body = through_compare(left, right, &b);
        assert_eq!(verdict(&body), "equivalent", "{body}");
    }
    // a different scope does not cover the join's own condition
    let other = bridge(
        [scoped("name"), not_null(), customers_key()],
        SelectionPolicy::contractual(),
    );
    assert!(!through_pipeline(LEFT_ACTIVE, INNER_ACTIVE, &other).0);
    let body = through_compare(LEFT_ACTIVE, INNER_ACTIVE, &other);
    assert_ne!(verdict(&body), "equivalent", "{body}");
    // the admitted fact stays listed as carried for other rules
    assert_eq!(b.carried().len(), 1);
}

#[test]
fn contracts_apply_over_an_explicit_schema_and_the_pipelines_own_facts_stay() {
    let b = bridge([not_null()], SelectionPolicy::contractual());
    let p = pipeline(PLAIN, PLAIN);
    let (schema, report) = prover_schema_with_contracts(&p, &b);
    assert_eq!(report.applied.len(), 1);
    assert!(schema
        .table("p.d.orders")
        .unwrap()
        .is_not_null("customer_id"));
    // the base facts of the pipeline (its source columns) are untouched
    assert_eq!(
        schema.table("p.d.orders").unwrap().columns,
        vec!["id", "customer_id", "amount"]
    );
}
