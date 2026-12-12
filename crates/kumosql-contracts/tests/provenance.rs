//! A manifest's statements about its own enforcement and verification are claims. They become
//! evidence only when the calling program authorizes them, and even then only when they are
//! precise. Failures always count.

use kumosql_contracts::{
    Authorization, AuthorizationError, ClaimKind, ClaimOutcome, Contract, ContractSet,
    ProverBridge, Support, Target,
};
use kumosql_facts::{AdmissionContext, Fact, FactId, SelectionPolicy, Status, Timestamp};
use kumosql_prover::{prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema};
use serde_json::{json, Value};

const NOW: i64 = 1_700_000_600;

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_unix_seconds(seconds)
}

fn ctx() -> AdmissionContext {
    AdmissionContext::new().at(at(NOW))
}

fn orders_key() -> Fact {
    Fact::unique("orders").columns(["id"]).build().unwrap()
}

/// Admits a loaded set the way a consumer does.
fn admit(set: &ContractSet, policy: SelectionPolicy) -> ProverBridge {
    ProverBridge::from_contracts(set, policy, &ctx())
}

/// A manifest with one contract carrying `extra` keys next to `fact`.
fn manifest(extra: Value) -> String {
    let mut c = json!({
        "id": "k",
        "fact": { "kind": "unique", "relation": "orders", "columns": ["id"] }
    });
    for (k, v) in extra.as_object().unwrap() {
        c[k.as_str()] = v.clone();
    }
    json!({ "contracts": [c] }).to_string()
}

fn load(extra: Value) -> ContractSet {
    ContractSet::from_json_named("m.json", &manifest(extra)).unwrap()
}

fn vouch_for_checks() -> Authorization {
    Authorization::none().trust_observations(Target::all(), at(NOW))
}

/// A passing check of exactly this contract's fact, over a non-empty population, as a manifest
/// spells it.
fn passing(id: &FactId, observed_at: i64) -> Value {
    json!({ "result": "passed", "observed_at": observed_at,
            "checked": id.as_str(), "population": "non_empty" })
}

fn strict_converts(set: &ContractSet) -> usize {
    admit(set, SelectionPolicy::strict()).converted().len()
}

// ---------------------------------------------------------------- claimed enforcement

#[test]
fn a_manifest_that_claims_enforcement_is_a_declaration_until_authorized() {
    let mut set = load(json!({ "origin": "warehouse", "enforcement": "enforced" }));
    // the claim is kept as written ...
    assert_eq!(
        set.contracts()[0].enforcement,
        kumosql_facts::Enforcement::Enforced
    );
    // ... but is no evidence: strict will not rest a proof on it
    assert_eq!(strict_converts(&set), 0);
    let strict = admit(&set, SelectionPolicy::strict());
    assert_eq!(strict.excluded().len(), 1);
    assert!(
        strict.excluded()[0].summary().contains("not_verified"),
        "{}",
        strict.excluded()[0].summary()
    );
    // contractual admits it as what it is: an unverified claim, with its assumption
    let contractual = admit(&set, SelectionPolicy::contractual());
    assert_eq!(contractual.converted().len(), 1);
    let c = &contractual.converted()[0];
    assert_eq!(c.support, Support::Contract);
    assert!(!c.unconditional(), "{:?}", c.conditions);
    // and says what happened to the claim
    assert_eq!(set.claims().len(), 1);
    assert_eq!(set.claims()[0].claim, ClaimKind::Enforcement);
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::NotAuthorized);
    let (_, applied) = contractual.to_schema();
    let notes = contractual.notes(&applied);
    assert!(
        notes
            .exclusions
            .iter()
            .any(|l| l.contains("claimed warehouse enforcement") && l.contains("did not authorize")),
        "{:?}",
        notes.exclusions
    );
    assert!(notes.assumptions.iter().any(|l| l.contains("assumed")));

    // the caller vouches for it: now the warehouse's enforcement is a premise
    set.authorize(Authorization::none().trust_enforcement(Target::label("k")))
        .unwrap();
    let strict = admit(&set, SelectionPolicy::strict());
    assert_eq!(strict.converted().len(), 1);
    assert_eq!(strict.converted()[0].support, Support::Enforced);
    assert!(strict.converted()[0].unconditional());
    // the proof still says whose word it rests on
    let (_, applied) = strict.to_schema();
    let notes = strict.notes(&applied);
    assert!(
        notes
            .assumptions
            .iter()
            .any(|l| l.contains("authorized by the caller")),
        "{:?}",
        notes.assumptions
    );
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::Authorized);
}

#[test]
fn authorization_can_name_a_label_a_fact_or_everything() {
    let a = Fact::not_null("orders", "a").build().unwrap();
    let b = Fact::not_null("orders", "b").build().unwrap();
    let mut set = ContractSet::named("s");
    set.add(Contract::warehouse_enforced(a.clone()).label("a"))
        .unwrap();
    set.add(Contract::warehouse_enforced(b.clone()).label("b"))
        .unwrap();
    assert_eq!(strict_converts(&set), 0);

    set.authorize(Authorization::none().trust_enforcement(Target::label("a")))
        .unwrap();
    assert_eq!(strict_converts(&set), 1);
    set.authorize(Authorization::none().trust_enforcement(Target::fact(b.id())))
        .unwrap();
    let only = admit(&set, SelectionPolicy::strict());
    assert_eq!(only.converted().len(), 1);
    assert_eq!(only.converted()[0].fact, b.id());
    set.authorize(Authorization::none().trust_enforcement(Target::all()))
        .unwrap();
    assert_eq!(strict_converts(&set), 2);
    // authorization is replaced, not accumulated, and "none" takes it all back
    set.authorize(Authorization::none()).unwrap();
    assert_eq!(strict_converts(&set), 0);

    // a mistyped target is an error, not a silent no-op, and leaves the set as it was
    set.authorize(Authorization::none().trust_enforcement(Target::label("a")))
        .unwrap();
    let before = set.clone();
    assert_eq!(
        set.authorize(Authorization::none().trust_enforcement(Target::label("typo"))),
        Err(AuthorizationError::UnknownLabel("typo".into()))
    );
    let unknown = Fact::not_null("orders", "zzz").build().unwrap();
    assert!(matches!(
        set.authorize(Authorization::none().trust_observations(Target::fact(unknown.id()), at(1))),
        Err(AuthorizationError::UnknownFact(_))
    ));
    assert_eq!(set, before);
    // a contract added later is vetted by the authorization in force
    set.add(
        Contract::warehouse_enforced(Fact::not_null("orders", "c").build().unwrap()).label("c"),
    )
    .unwrap();
    assert_eq!(strict_converts(&set), 1, "only `a` is authorized");
}

#[test]
fn a_manifest_cannot_grant_itself_trust() {
    for key in [
        "authorized",
        "trusted",
        "authorization",
        "verified",
        "trust",
    ] {
        let e = ContractSet::from_json(&manifest(json!({ key: true }))).unwrap_err();
        assert_eq!(e.path, format!("contracts[0].{key}"), "{e}");
        assert!(e.message.contains("unknown field"), "{e}");
    }
    let e = ContractSet::from_json(
        &json!({ "authorization": { "all": true }, "contracts": [] }).to_string(),
    )
    .unwrap_err();
    assert_eq!(e.path, "authorization");
}

// ---------------------------------------------------------------- claimed observations

#[test]
fn a_claimed_pass_does_not_verify_until_authorized() {
    let id = orders_key().id();
    let mut set = load(json!({ "observations": [passing(&id, NOW - 60)] }));
    assert_eq!(strict_converts(&set), 0, "a manifest's own pass is a claim");
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::NotAuthorized);
    assert_eq!(
        set.claims()[0].claim,
        ClaimKind::PassingObservation {
            index: 0,
            observed_at: at(NOW - 60)
        }
    );
    // the claim is still readable as written
    assert_eq!(set.contracts()[0].observations.len(), 1);
    // under contractual it is only an assumption
    let contractual = admit(&set, SelectionPolicy::contractual());
    assert_eq!(contractual.converted()[0].support, Support::Contract);

    // legitimate evidence: authorized, states the fact it checked, rows were in scope, not future
    set.authorize(vouch_for_checks()).unwrap();
    let strict = admit(&set, SelectionPolicy::strict());
    assert_eq!(strict.converted().len(), 1);
    assert_eq!(strict.converted()[0].support, Support::Verified);
    assert!(strict.converted()[0].unconditional());
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::Authorized);
}

#[test]
fn an_omitted_checked_identity_never_verifies_even_when_authorized() {
    let obs = json!({ "result": "passed", "observed_at": NOW - 60, "population": "non_empty" });
    let mut set = load(json!({ "observations": [obs] }));
    set.authorize(vouch_for_checks()).unwrap();
    assert_eq!(strict_converts(&set), 0);
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::CheckedNotStated);
    let b = admit(&set, SelectionPolicy::strict());
    let (_, applied) = b.to_schema();
    assert!(b
        .notes(&applied)
        .exclusions
        .iter()
        .any(|l| l.contains("does not say which fact the check covered")));

    // the omission does not read back as "this fact" through the writer either
    let again = ContractSet::from_json(&set.to_json().unwrap()).unwrap();
    assert_eq!(again.contracts(), set.contracts());
    assert!(!set.to_json().unwrap().contains("checked"));

    // the same pass naming its fact does verify
    let id = orders_key().id();
    let mut named = load(json!({ "observations": [passing(&id, NOW - 60)] }));
    named.authorize(vouch_for_checks()).unwrap();
    assert_eq!(strict_converts(&named), 1);
    // editing the fact leaves the old check pointing at the old fact: it no longer covers it
    let edited = manifest(json!({ "observations": [passing(&id, NOW - 60)] }))
        .replace("\"id\"]", "\"id\", \"tenant\"]");
    let mut edited = ContractSet::from_json(&edited).unwrap();
    edited.authorize(vouch_for_checks()).unwrap();
    let strict = admit(&edited, SelectionPolicy::strict());
    assert!(strict.converted().is_empty());
    assert!(
        strict.excluded()[0].summary().contains("mismatched_check"),
        "{}",
        strict.excluded()[0].summary()
    );
}

#[test]
fn a_check_of_another_fact_never_verifies_even_when_authorized() {
    let other = Fact::unique("orders").columns(["tenant"]).build().unwrap();
    let mut set = load(json!({ "observations": [passing(&other.id(), NOW - 60)] }));
    set.authorize(vouch_for_checks()).unwrap();
    let strict = admit(&set, SelectionPolicy::strict());
    assert!(strict.converted().is_empty());
    assert!(strict.excluded()[0].summary().contains("mismatched_check"));
}

#[test]
fn an_unknown_or_empty_population_never_verifies() {
    let id = orders_key().id();
    for (population, outcome) in [
        (None, ClaimOutcome::PopulationNotStated),
        (Some("unknown"), ClaimOutcome::PopulationNotStated),
        // accepted as a record, where admission itself calls a pass over no rows vacuous
        (Some("empty"), ClaimOutcome::Authorized),
    ] {
        let mut obs =
            json!({ "result": "passed", "observed_at": NOW - 60, "checked": id.as_str() });
        if let Some(p) = population {
            obs["population"] = json!(p);
        }
        let mut set = load(json!({ "observations": [obs] }));
        set.authorize(vouch_for_checks()).unwrap();
        assert_eq!(set.claims()[0].outcome, outcome, "{population:?}");
        assert_eq!(strict_converts(&set), 0, "{population:?}");
    }
    let mut ok = load(json!({ "observations": [passing(&id, NOW - 60)] }));
    ok.authorize(vouch_for_checks()).unwrap();
    assert_eq!(strict_converts(&ok), 1);
}

#[test]
fn a_future_dated_pass_never_verifies() {
    let id = orders_key().id();
    // no age limit anywhere: admission alone would take a pass dated next year as fresh
    for observed_at in [NOW + 1, NOW + 86_400 * 365] {
        let mut set = load(json!({ "observations": [passing(&id, observed_at)] }));
        set.authorize(vouch_for_checks()).unwrap();
        assert_eq!(
            set.claims()[0].outcome,
            ClaimOutcome::DatedAfterAuthorization
        );
        assert_eq!(strict_converts(&set), 0);
    }
    // up to the moment of authorization is fine, and the moment is the caller's to choose
    let mut set = load(json!({ "observations": [passing(&id, NOW)] }));
    set.authorize(vouch_for_checks()).unwrap();
    assert_eq!(strict_converts(&set), 1);
    set.authorize(Authorization::none().trust_observations(Target::all(), at(NOW - 1)))
        .unwrap();
    assert_eq!(strict_converts(&set), 0, "dated after this authorization");
}

#[test]
fn authorized_evidence_still_meets_the_policy_and_the_snapshot() {
    let id = orders_key().id();
    let obs = json!({ "result": "passed", "observed_at": NOW - 60, "checked": id.as_str(),
                      "population": "non_empty", "snapshot": "snap-1" });
    let mut set = load(json!({ "observations": [obs] }));
    set.authorize(vouch_for_checks()).unwrap();
    // verified on the context's snapshot
    let on = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("snap-1"),
    );
    assert_eq!(on.converted().len(), 1);
    // another snapshot
    let off = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("snap-2"),
    );
    assert!(off.converted().is_empty());
    // too old for the policy's age limit
    let stale = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::strict().with_max_observation_age(30),
        &ctx(),
    );
    assert!(stale.converted().is_empty());
    assert!(stale.excluded()[0].summary().contains("stale_observation"));
}

// ---------------------------------------------------------------- hard failures

#[test]
fn failures_always_count_and_need_no_authorization() {
    let id = orders_key().id();
    for observation in [
        // names the fact it failed
        json!({ "result": "failed", "observed_at": NOW - 60, "checked": id.as_str() }),
        // does not say what it checked: read as a failure of this contract's own fact
        json!({ "result": "failed", "observed_at": NOW - 60 }),
    ] {
        // a failure excludes the fact under contractual ...
        let set = load(json!({ "observations": [observation.clone()] }));
        let b = admit(&set, SelectionPolicy::contractual());
        assert!(b.converted().is_empty(), "{observation}");
        assert!(b.excluded()[0].summary().contains("failed_check"));
        // ... even when the manifest also says the warehouse enforces it, and the caller
        // vouches for the enforcement and for a passing check as well
        let mut both = load(json!({
            "origin": "warehouse", "enforcement": "enforced",
            "observations": [observation.clone(), passing(&id, NOW - 60)]
        }));
        both.authorize(
            Authorization::none()
                .trust_enforcement(Target::all())
                .trust_observations(Target::all(), at(NOW)),
        )
        .unwrap();
        for policy in [SelectionPolicy::strict(), SelectionPolicy::contractual()] {
            let b = admit(&both, policy);
            assert!(b.converted().is_empty(), "{observation} under {policy:?}");
            assert_eq!(b.excluded()[0].status, Status::Excluded);
            assert!(b.excluded()[0].summary().contains("failed_check"));
        }
    }
    // a failure of some other fact does not refute this one
    let other = Fact::unique("orders").columns(["tenant"]).build().unwrap();
    let set = load(json!({
        "observations": [{ "result": "failed", "observed_at": 1, "checked": other.id().as_str() }]
    }));
    assert_eq!(
        admit(&set, SelectionPolicy::contractual())
            .converted()
            .len(),
        1
    );
    // an unfinished check is kept and verifies nothing
    let set = load(json!({ "observations": [{ "result": "inconclusive", "observed_at": 1 }] }));
    assert_eq!(strict_converts(&set), 0);
    let b = admit(&set, SelectionPolicy::contractual());
    assert!(b.excluded().is_empty() && b.converted().len() == 1);
}

#[test]
fn authorization_does_not_make_a_hypothesis_or_an_expired_source_trusted() {
    let id = orders_key().id();
    let everything = Authorization::none()
        .trust_enforcement(Target::all())
        .trust_observations(Target::all(), at(NOW));
    let mut hypothesis =
        load(json!({ "origin": "hypothesis", "observations": [passing(&id, NOW - 60)] }));
    hypothesis.authorize(everything.clone()).unwrap();
    assert_eq!(strict_converts(&hypothesis), 0);
    assert_eq!(
        admit(&hypothesis, SelectionPolicy::contractual())
            .converted()
            .len(),
        0
    );
    // exploratory admits it, and nothing authorizes a proof
    let exploratory = admit(&hypothesis, SelectionPolicy::exploratory());
    assert_eq!(exploratory.converted().len(), 1);
    assert!(!exploratory.admission().authorizes(&id));

    let mut expired = load(json!({
        "origin": "warehouse", "enforcement": "enforced", "expires_at": NOW - 1,
        "observations": [passing(&id, NOW - 60)]
    }));
    expired.authorize(everything).unwrap();
    assert_eq!(strict_converts(&expired), 0);
    assert!(admit(&expired, SelectionPolicy::contractual())
        .converted()
        .is_empty());
}

// ---------------------------------------------------------------- the same through the prover

fn proven(schema: &ProverSchema, left: &str, right: &str) -> bool {
    let options = ProveOptions {
        schema: Some(schema.clone()),
        counterexamples: false,
        ..ProveOptions::default()
    };
    prove_equivalent(left, right, &options).status == EquivalenceStatus::Proven
}

#[test]
fn a_prover_fact_from_a_claimed_enforcement_is_conditional_end_to_end() {
    // customers.id is unique and every order has a customer: the join drops nothing and adds
    // nothing. The manifest says the warehouse enforces all of it.
    let facts = [
        Fact::unique("customers").columns(["id"]).build().unwrap(),
        Fact::not_null("orders", "customer_id").build().unwrap(),
        Fact::inclusion("orders", ["customer_id"])
            .references("customers", ["id"])
            .build()
            .unwrap(),
    ];
    let mut set = ContractSet::named("m.json");
    for (i, f) in facts.into_iter().enumerate() {
        set.add(Contract::warehouse_enforced(f).label(format!("c{i}")))
            .unwrap();
    }
    let join_removable = |set: &ContractSet, policy: SelectionPolicy| {
        let b = admit(set, policy);
        let (mut schema, applied) = b.to_schema();
        schema.add_table(
            "orders",
            kumosql_prover::TableSchema::new(["id", "customer_id"])
                .with_types([("customer_id", "INT64")]),
        );
        schema.add_table(
            "customers",
            kumosql_prover::TableSchema::new(["id", "name"]).with_types([("id", "INT64")]),
        );
        let removable = proven(
            &schema,
            "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
            "SELECT o.id FROM orders o",
        );
        (removable, b.notes(&applied))
    };
    // strict: the manifest's "enforced" is not a premise
    let (removable, _) = join_removable(&set, SelectionPolicy::strict());
    assert!(!removable);
    // contractual: usable, and every fact is listed as an assumption
    let (removable, notes) = join_removable(&set, SelectionPolicy::contractual());
    assert!(removable);
    assert_eq!(notes.assumptions.len(), 3, "{:?}", notes.assumptions);
    // the caller authorizes the warehouse's enforcement: strict now admits it, and the notes
    // still name the caller's word as the basis
    set.authorize(Authorization::none().trust_enforcement(Target::all()))
        .unwrap();
    let (removable, notes) = join_removable(&set, SelectionPolicy::strict());
    assert!(removable);
    assert_eq!(notes.assumptions.len(), 3, "{:?}", notes.assumptions);
    assert!(notes
        .assumptions
        .iter()
        .all(|l| l.contains("authorized by the caller")));
}
