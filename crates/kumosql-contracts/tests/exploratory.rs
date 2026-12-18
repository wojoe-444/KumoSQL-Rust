//! The exploratory policy never authorizes a proof, so the bridge never writes its facts into a
//! schema, whatever a caller does with the notes.
//!
//! Reproduction (audit #133 F-08): a hypothesis `UNIQUE(orders.id)` admitted under the
//! exploratory policy used to be written into the schema as an ordinary unique key, and the
//! prover then returned an unconditional `Proven` for `SELECT DISTINCT id FROM orders` ≡
//! `SELECT id FROM orders`. Only `notes()` said the key was a suggestion.

use kumosql_contracts::{
    Authorization, CarryReason, Contract, ContractSet, ProverBridge, ProverFact, Support, Target,
};
use kumosql_facts::{
    col, lit, AdmissionContext, Fact, Observation, Population, Predicate, SelectionPolicy,
    Timestamp,
};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};

const NOW: i64 = 1_700_000_600;

/// Equivalent only if `orders.id` has no duplicates.
const DISTINCT_KEY: &str = "SELECT DISTINCT id FROM orders";
const PLAIN: &str = "SELECT id FROM orders";

fn ctx() -> AdmissionContext {
    AdmissionContext::new().at(Timestamp::from_unix_seconds(NOW))
}

fn bridge(set: &ContractSet, policy: SelectionPolicy) -> ProverBridge {
    ProverBridge::build(set.graph(), set.evidence(), policy, &ctx())
}

fn unique_id() -> Fact {
    Fact::unique("orders").columns(["id"]).build().unwrap()
}

/// A proof also discloses that the key compares by exact value: the contracts declare no column
/// type, and `DISTINCT` merges 'A' and 'a' under a case-insensitive collation (F-01).
fn proven(schema: &ProverSchema) -> bool {
    let options = ProveOptions {
        schema: Some(schema.clone()),
        counterexamples: false,
        ..ProveOptions::default()
    };
    let result = prove_equivalent(DISTINCT_KEY, PLAIN, &options);
    let proven = result.status == EquivalenceStatus::Proven;
    if proven {
        let premise = format!("orders.id {}", kumosql_prover::EXACT_VALUE_PREMISE);
        assert!(
            result.assumptions.contains(&premise),
            "{:?}",
            result.assumptions
        );
    }
    proven
}

fn set_of(contract: Contract) -> ContractSet {
    let mut set = ContractSet::named("test");
    set.add(contract).unwrap();
    set
}

/// A manifest's own "enforced" and "passed" are claims. The caller vouches for the enforcement
/// of exactly the contract labelled `label`, and of nothing else in the set.
fn vouch_enforcement(mut set: ContractSet, label: &str) -> ContractSet {
    set.authorize(Authorization::none().trust_enforcement(Target::label(label)))
        .unwrap();
    set
}

/// As [`vouch_enforcement`], for the recorded check of the contract labelled `label`, produced
/// no later than `NOW`.
fn vouch_check(mut set: ContractSet, label: &str) -> ContractSet {
    set.authorize(
        Authorization::none()
            .trust_observations(Target::label(label), Timestamp::from_unix_seconds(NOW)),
    )
    .unwrap();
    set
}

/// A hypothesis, a declaration and an enforced claim about three different facts.
fn mixed_set() -> ContractSet {
    let mut set = ContractSet::named("mixed");
    set.add(Contract::hypothesis(unique_id()).label("guess"))
        .unwrap();
    set.add(
        Contract::declared(Fact::not_null("orders", "customer_id").build().unwrap())
            .label("declared"),
    )
    .unwrap();
    set.add(
        Contract::warehouse_enforced(Fact::not_null("orders", "region").build().unwrap())
            .label("enforced"),
    )
    .unwrap();
    set
}

#[test]
fn control_without_the_key_the_distinct_stays() {
    assert!(!proven(&ProverSchema::new()));
}

#[test]
fn a_hypothesis_key_never_reaches_an_exploratory_schema() {
    let set = set_of(Contract::hypothesis(unique_id()).label("guess"));
    let b = bridge(&set, SelectionPolicy::exploratory());

    // admitted for inspection, never authorized
    assert_eq!(b.converted().len(), 1);
    assert!(!b.admission().authorizes(&b.converted()[0].fact));
    assert!(!b.converted()[0].unconditional());

    // ... but written nowhere
    let (schema, report) = b.to_schema();
    assert!(schema.is_empty(), "{schema:?}");
    assert!(report.applied.is_empty());
    assert_eq!(report.unresolved.len(), 1);
    assert!(
        report.unresolved[0].reason.contains("exploratory"),
        "{:?}",
        report.unresolved[0]
    );
    assert!(!proven(&schema), "the DISTINCT must not be removed");
}

#[test]
fn an_existing_schema_is_left_exactly_as_it_was() {
    let b = bridge(&mixed_set(), SelectionPolicy::exploratory());
    let mut schema = ProverSchema::new();
    schema.add_table(
        "orders",
        TableSchema::default().with_not_null(["order_ref"]),
    );
    schema.add_table("customers", TableSchema::default().with_unique_key(["id"]));
    let before = schema.clone();
    let report = b.apply(&mut schema);
    assert_eq!(schema, before, "no fact, table or column was added");
    assert!(report.applied.is_empty());
    assert_eq!(report.unresolved.len(), 3);
    // applying again changes nothing either
    b.apply(&mut schema);
    assert_eq!(schema, before);
    assert!(!proven(&schema));
}

#[test]
fn an_enforced_fact_is_not_written_under_exploratory_either() {
    // the exploratory policy authorizes nothing, whatever the evidence behind a fact
    let claimed = set_of(
        Contract::warehouse_enforced(Fact::not_null("orders", "region").build().unwrap())
            .label("enforced"),
    );
    // the caller vouches for the enforcement: the evidence is as strong as it gets
    let set = vouch_enforcement(claimed.clone(), "enforced");
    let b = bridge(&set, SelectionPolicy::exploratory());
    assert_eq!(b.converted().len(), 1);
    assert_eq!(b.converted()[0].support, Support::Enforced);
    // nothing is left to assume, yet it is not unconditional: the policy never authorizes
    assert!(b.converted()[0]
        .conditions
        .iter()
        .any(|c| c.is_unconditional()));
    assert!(!b.converted()[0].unconditional());
    assert!(!b.admission().authorizes(&b.converted()[0].fact));
    assert!(b.to_schema().0.is_empty());
    // the same set under strict writes it
    let (schema, report) = bridge(&set, SelectionPolicy::strict()).to_schema();
    assert_eq!(report.applied.len(), 1);
    assert!(schema
        .table("orders")
        .unwrap()
        .not_null
        .contains(&"region".to_owned()));
    // the manifest's own claim, without the caller's vouching, is not enough even under strict
    let (schema, report) = bridge(&claimed, SelectionPolicy::strict()).to_schema();
    assert!(schema.is_empty(), "{schema:?}");
    assert!(report.applied.is_empty());
}

#[test]
fn inspection_survives_and_notes_say_why_nothing_was_applied() {
    let b = bridge(&mixed_set(), SelectionPolicy::exploratory());
    // the facts, their conditions and the decisions are all still there
    assert_eq!(b.converted().len(), 3);
    assert!(b.excluded().is_empty());
    let hypothesis = b
        .converted()
        .iter()
        .find(|c| matches!(c.target, ProverFact::UniqueKey { .. }))
        .unwrap();
    assert_eq!(hypothesis.conditions.len(), 1);
    assert!(!hypothesis.conditions[0].is_unconditional());
    assert!(b.admission().decision(&hypothesis.fact).is_some());
    // every note is about a fact that was not applied
    let applied = b.apply(&mut ProverSchema::new());
    let notes = b.notes(&applied);
    assert!(notes.assumptions.is_empty(), "{notes:?}");
    assert_eq!(notes.exclusions.len(), 3, "{notes:?}");
    assert!(notes
        .exclusions
        .iter()
        .all(|l| l.contains("exploratory") && l.contains("not applied")));
}

#[test]
fn carried_facts_are_not_authorized() {
    // a scoped non-null fact: the schema cannot state it, so it is carried
    let scoped = || {
        Fact::not_null("orders", "id")
            .filter(Predicate::eq(col("status"), lit("open")))
            .build()
            .unwrap()
    };
    let guess = bridge(
        &set_of(Contract::hypothesis(scoped()).label("scoped guess")),
        SelectionPolicy::exploratory(),
    );
    assert_eq!(guess.carried().len(), 1);
    assert_eq!(guess.carried()[0].reason, CarryReason::Scoped);
    assert!(!guess.carried()[0].authorized);
    // a live declaration under contractual is carried, and still assumes its claim
    let declared = bridge(
        &set_of(Contract::declared(scoped()).label("scoped")),
        SelectionPolicy::contractual(),
    );
    assert_eq!(declared.carried().len(), 1);
    assert!(!declared.carried()[0].authorized);
    // an enforced scoped fact under strict is authorized once the caller vouches for it ...
    let claimed = set_of(Contract::warehouse_enforced(scoped()).label("scoped pk"));
    let vouched = vouch_enforcement(claimed.clone(), "scoped pk");
    let enforced = bridge(&vouched, SelectionPolicy::strict());
    assert_eq!(enforced.carried().len(), 1);
    assert!(enforced.carried()[0].authorized);
    // ... not on the manifest's word alone
    let unvouched = bridge(&claimed, SelectionPolicy::strict());
    assert!(unvouched.carried().is_empty());
    assert_eq!(unvouched.excluded().len(), 1);
    // ... and not under exploratory, vouched for or not
    let enforced = bridge(&vouched, SelectionPolicy::exploratory());
    assert!(!enforced.carried()[0].authorized);
}

#[test]
fn strict_and_contractual_never_admit_a_hypothesis() {
    let set = set_of(Contract::hypothesis(unique_id()).label("guess"));
    for policy in [SelectionPolicy::strict(), SelectionPolicy::contractual()] {
        let b = bridge(&set, policy);
        assert!(b.converted().is_empty());
        assert_eq!(b.excluded().len(), 1);
        assert!(!proven(&b.to_schema().0));
    }
}

#[test]
fn no_export_turns_an_exploratory_bridge_into_a_schema_fact() {
    let b = bridge(&mixed_set(), SelectionPolicy::exploratory());
    let mut fresh = ProverSchema::new();
    assert!(b.apply(&mut fresh).applied.is_empty());
    assert!(fresh.is_empty());
    let (schema, report) = b.to_schema();
    assert!(schema.is_empty());
    assert!(report.applied.is_empty());
    assert_eq!(report.unresolved.len(), 3);
}

#[test]
fn contractual_keeps_its_conditional_assumption_notes() {
    // positive control: a live declared key still proves the DISTINCT, and says what it assumes
    let set = set_of(Contract::declared(unique_id()).label("declared key"));
    let b = bridge(&set, SelectionPolicy::contractual());
    assert!(!b.converted()[0].unconditional());
    assert!(!b.converted()[0].authorized);
    let (schema, report) = b.to_schema();
    assert_eq!(report.applied.len(), 1);
    assert!(proven(&schema));
    let notes = b.notes(&report);
    assert_eq!(notes.assumptions.len(), 1, "{notes:?}");
    assert!(notes.assumptions[0].contains("assumed, not established"));
    assert!(!notes.assumptions[0].contains("exploratory"));
}

#[test]
fn strict_verified_and_enforced_are_unconditional_positive_controls() {
    // verified by a fresh, applicable, non-vacuous check that the caller vouches for
    let claimed = set_of(
        Contract::declared(unique_id()).label("checked").observed(
            Observation::passed(unique_id().id(), Timestamp::from_unix_seconds(NOW - 60))
                .with_population(Population::NonEmpty),
        ),
    );
    // control: the manifest's own "passed" is a claim, so nothing is unconditional without it
    let unvouched = bridge(&claimed, SelectionPolicy::strict());
    assert!(unvouched.converted().is_empty() && !proven(&unvouched.to_schema().0));
    let verified = vouch_check(claimed, "checked");
    let b = bridge(&verified, SelectionPolicy::strict());
    assert!(b.converted()[0].unconditional());
    assert!(b.converted()[0].authorized);
    let (schema, report) = b.to_schema();
    assert!(proven(&schema));
    assert!(b.notes(&report).assumptions.is_empty());

    // enforced by the warehouse, as the caller vouches
    let claimed = set_of(Contract::warehouse_enforced(unique_id()).label("pk"));
    let unvouched = bridge(&claimed, SelectionPolicy::strict());
    assert!(unvouched.converted().is_empty() && !proven(&unvouched.to_schema().0));
    let enforced = vouch_enforcement(claimed, "pk");
    let b = bridge(&enforced, SelectionPolicy::strict());
    assert!(b.converted()[0].unconditional());
    let (schema, report) = b.to_schema();
    assert!(proven(&schema));
    assert!(b.notes(&report).assumptions.is_empty());
}

#[test]
fn the_snapshot_policy_still_applies_what_it_verified() {
    let verified = vouch_check(
        set_of(
            Contract::declared(unique_id()).label("checked").observed(
                Observation::passed(unique_id().id(), Timestamp::from_unix_seconds(NOW - 60))
                    .on_snapshot("s1")
                    .with_population(Population::NonEmpty),
            ),
        ),
        "checked",
    );
    let b = ProverBridge::build(
        verified.graph(),
        verified.evidence(),
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("s1"),
    );
    assert!(b.converted()[0].unconditional());
    assert!(proven(&b.to_schema().0));
}
