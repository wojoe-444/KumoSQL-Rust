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

fn proven(schema: &ProverSchema) -> bool {
    let options = ProveOptions {
        schema: Some(schema.clone()),
        counterexamples: false,
        ..ProveOptions::default()
    };
    prove_equivalent(DISTINCT_KEY, PLAIN, &options).status == EquivalenceStatus::Proven
}

fn set_of(contract: Contract) -> ContractSet {
    let mut set = ContractSet::named("test");
    set.add(contract).unwrap();
    set
}

/// The set with the caller vouching for every manifest-style claim in it: the warehouse really
/// enforces what the contracts say it enforces, and every recorded passing check was produced by
/// the caller's own job no later than `NOW`. A manifest's own words never do this: without it
/// enforcement and passing checks stay claims, which the negative tests below keep pinned.
fn vouched(mut set: ContractSet) -> ContractSet {
    set.authorize(
        Authorization::none()
            .trust_enforcement(Target::all())
            .trust_observations(Target::all(), Timestamp::from_unix_seconds(NOW)),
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
    // the exploratory policy authorizes nothing, whatever the evidence behind a fact, even
    // enforcement the caller vouched for
    let set = vouched(set_of(
        Contract::warehouse_enforced(Fact::not_null("orders", "region").build().unwrap())
            .label("enforced"),
    ));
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
    let scoped = || {
        Fact::unique("orders")
            .columns(["id"])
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
    // an enforced scoped fact under strict is authorized
    // when the caller vouches for the enforcement
    let enforced = bridge(
        &vouched(set_of(
            Contract::warehouse_enforced(scoped()).label("scoped pk"),
        )),
        SelectionPolicy::strict(),
    );
    assert_eq!(enforced.carried().len(), 1);
    assert!(enforced.carried()[0].authorized);
    // ... but not under exploratory
    let enforced = bridge(
        &vouched(set_of(
            Contract::warehouse_enforced(scoped()).label("scoped pk"),
        )),
        SelectionPolicy::exploratory(),
    );
    assert!(!enforced.carried()[0].authorized);
    // ... and not when the manifest's own `enforced` is the only word for it
    let claimed = bridge(
        &set_of(Contract::warehouse_enforced(scoped()).label("scoped pk")),
        SelectionPolicy::strict(),
    );
    assert!(claimed.carried().iter().all(|c| !c.authorized));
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
    // verified by a fresh, applicable, non-vacuous check
    let verified = vouched(set_of(
        Contract::declared(unique_id()).label("checked").observed(
            Observation::passed(unique_id().id(), Timestamp::from_unix_seconds(NOW - 60))
                .with_population(Population::NonEmpty),
        ),
    ));
    let b = bridge(&verified, SelectionPolicy::strict());
    assert!(b.converted()[0].unconditional());
    assert!(b.converted()[0].authorized);
    let (schema, report) = b.to_schema();
    assert!(proven(&schema));
    assert!(b.notes(&report).assumptions.is_empty());

    // enforced by the warehouse, as the caller vouches
    let enforced = vouched(set_of(
        Contract::warehouse_enforced(unique_id()).label("pk"),
    ));
    let b = bridge(&enforced, SelectionPolicy::strict());
    assert!(b.converted()[0].unconditional());
    let (schema, report) = b.to_schema();
    assert!(proven(&schema));
    assert!(b.notes(&report).assumptions.is_empty());
}

#[test]
fn strict_never_trusts_a_manifests_own_enforcement_or_passing_check() {
    // negative control for the positive one above: the same contracts without the caller's
    // authorization are claims, so strict applies nothing unconditional and the DISTINCT stays
    let unvouched = [
        set_of(
            Contract::declared(unique_id()).label("checked").observed(
                Observation::passed(unique_id().id(), Timestamp::from_unix_seconds(NOW - 60))
                    .with_population(Population::NonEmpty),
            ),
        ),
        set_of(Contract::warehouse_enforced(unique_id()).label("pk")),
    ];
    for set in &unvouched {
        let b = bridge(set, SelectionPolicy::strict());
        assert!(
            b.converted().iter().all(|c| !c.unconditional()),
            "{:?}",
            b.converted()
        );
        assert!(
            !proven(&b.to_schema().0),
            "an unauthorized claim must not prove"
        );
    }
}

#[test]
fn the_snapshot_policy_still_applies_what_it_verified() {
    let verified = vouched(set_of(
        Contract::declared(unique_id()).label("checked").observed(
            Observation::passed(unique_id().id(), Timestamp::from_unix_seconds(NOW - 60))
                .on_snapshot("s1")
                .with_population(Population::NonEmpty),
        ),
    ));
    let b = ProverBridge::build(
        verified.graph(),
        verified.evidence(),
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("s1"),
    );
    assert!(b.converted()[0].unconditional());
    assert!(proven(&b.to_schema().0));
}
